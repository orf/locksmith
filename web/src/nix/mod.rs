//! Pure-Rust Nix binary cache loader (`cache.nixos.org`) with:
//! - Curated pinned `aarch64-linux` PostgreSQL 13–18 builds
//! - Lazy 9p on-demand store path materialization (inspired by `trynix`)
//! - Pre-built `initdb` (`pgdata.tar.gz`) static assets per version + Browser Cache API

pub mod nar;

use crate::unkernel::{LazyFs, MemoryFs, gzip_compress, gzip_decompress};
use anyhow::{Context, Result, bail};
use futures_util::future::try_join_all;
use nar::{NarEntry, parse_nar};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::rc::Rc;

pub const CACHE_URL: &str = "https://cache.nixos.org";
pub const NIX_CACHE_NAME: &str = "locksmith-nix-cache-v1";
pub const PGDATA_CACHE_NAME: &str = "locksmith-pgdata-v2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostgresVersion {
    pub id: &'static str,
    pub label: &'static str,
    pub digest: &'static str,
    /// Relative path to the build-time pre-initialized Zstd tarball served from `public/pgdata/`.
    pub pgdata_path: &'static str,
}

/// Curated pinned `aarch64-linux` PostgreSQL builds from `cache.nixos.org`,
/// each paired with its build-time pre-initialized `pgdata` Zstd tarball (~1.2 MB).
pub const POSTGRES_VERSIONS: &[PostgresVersion] = &[
    PostgresVersion {
        id: "18",
        label: "PostgreSQL 18.7",
        digest: "cnggj4d48xrl91anpkz2zivgv1mfcsl1",
        pgdata_path: "pgdata/pg18.tar.zst",
    },
    PostgresVersion {
        id: "17",
        label: "PostgreSQL 17.12",
        digest: "h0sa5nfvmqh8s88g2ygx4cmmsgap7xwq",
        pgdata_path: "pgdata/pg17.tar.zst",
    },
    PostgresVersion {
        id: "16",
        label: "PostgreSQL 16.16",
        digest: "ssjqwxhydk4nib2mw7sz1mxbry0h1nrv",
        pgdata_path: "pgdata/pg16.tar.zst",
    },
    PostgresVersion {
        id: "15",
        label: "PostgreSQL 15.20",
        digest: "b56n1i4ry4qlfyd2h03zfkimyj30slm7",
        pgdata_path: "pgdata/pg15.tar.zst",
    },
    PostgresVersion {
        id: "14",
        label: "PostgreSQL 14.25",
        digest: "clxj3ybxas3zinlyy0kj3lj7k0i7mwqy",
        pgdata_path: "pgdata/pg14.tar.zst",
    },
    PostgresVersion {
        id: "13",
        label: "PostgreSQL 13.23",
        digest: "b61mn7qvg989niqvapl6i1qf1ayfba68",
        pgdata_path: "pgdata/pg13.tar.zst",
    },
];

pub const DEFAULT_POSTGRES_ID: &str = "18";

#[derive(Debug, Clone)]
pub struct NarInfo {
    pub store_path: String,
    pub basename: String,
    pub url: String,
    pub compression: String,
    pub file_size: u64,
    pub nar_size: u64,
    pub references: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ClosureIndex {
    pub root_store_path: String,
    pub by_basename: HashMap<String, NarInfo>,
    pub total_paths: usize,
    pub total_compressed_bytes: u64,
    pub total_uncompressed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LazyStoreStats {
    pub loaded_paths: usize,
    pub total_paths: usize,
    pub loaded_compressed_bytes: u64,
    pub total_compressed_bytes: u64,
    pub last_path: String,
}

pub fn parse_narinfo(text: &str) -> Result<NarInfo> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(": ")
            && k != "Sig"
        {
            fields.insert(k, v.trim());
        }
    }
    let store_path = fields
        .get("StorePath")
        .copied()
        .ok_or_else(|| anyhow::anyhow!("narinfo missing StorePath"))?
        .to_owned();
    let basename = store_path
        .strip_prefix("/nix/store/")
        .unwrap_or(&store_path)
        .to_owned();
    let url = fields
        .get("URL")
        .copied()
        .ok_or_else(|| anyhow::anyhow!("narinfo missing URL"))?
        .to_owned();
    let compression = fields
        .get("Compression")
        .copied()
        .filter(|s| !s.is_empty())
        .unwrap_or("bzip2")
        .to_owned();
    let file_size = fields
        .get("FileSize")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let nar_size = fields
        .get("NarSize")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let references = fields
        .get("References")
        .map(|s| {
            s.split_whitespace()
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    Ok(NarInfo {
        store_path,
        basename,
        url,
        compression,
        file_size,
        nar_size,
        references,
    })
}

pub fn decompress_nar(bytes: &[u8], compression: &str) -> Result<Vec<u8>> {
    match compression {
        "none" | "" => Ok(bytes.to_vec()),
        "xz" => {
            let mut reader = lzma_rust2::XzReader::new(Cursor::new(bytes), true);
            let mut out = Vec::new();
            reader
                .read_to_end(&mut out)
                .context("Decompressing XZ NAR")?;
            Ok(out)
        }
        "zstd" => {
            let mut decoder = ruzstd::decoding::StreamingDecoder::new(Cursor::new(bytes))
                .map_err(|e| anyhow::anyhow!("Initializing zstd decoder: {e}"))?;
            let mut out = Vec::new();
            decoder
                .read_to_end(&mut out)
                .context("Decompressing Zstd NAR")?;
            Ok(out)
        }
        other => bail!("Unsupported NAR compression format: {other}"),
    }
}

pub fn write_nar_to_memory_fs(
    mem_fs: &MemoryFs,
    basename: &str,
    entries: &[NarEntry<'_>],
) -> Result<()> {
    let root = format!("/{basename}");
    for entry in entries {
        match entry {
            NarEntry::Directory { path } => {
                let full = if path.is_empty() {
                    root.clone()
                } else {
                    format!("{root}/{path}")
                };
                mem_fs.mkdirp(&full, 0o755)?;
            }
            NarEntry::Regular {
                path,
                executable,
                data,
            } => {
                let full = if path.is_empty() {
                    root.clone()
                } else {
                    format!("{root}/{path}")
                };
                let mode = if *executable { 0o755 } else { 0o644 };
                mem_fs.write_file(&full, data, mode)?;
            }
            NarEntry::Symlink { path, target } => {
                let full = if path.is_empty() {
                    root.clone()
                } else {
                    format!("{root}/{path}")
                };
                mem_fs.write_link(&full, target)?;
            }
        }
    }
    Ok(())
}

/// Walk the runtime closure of `root_digest` by fetching only `.narinfo` metadata
/// (~200-300 ms, cached in Browser Cache API). No NAR binaries are downloaded here.
pub async fn walk_closure<F>(root_digest: &str, mut on_discovered: F) -> Result<ClosureIndex>
where
    F: FnMut(usize),
{
    let mut closure: HashMap<String, NarInfo> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::from([root_digest.to_owned()]);
    let mut frontier: Vec<String> = vec![root_digest.to_owned()];

    while !frontier.is_empty() {
        let mut next = Vec::new();
        for batch in frontier.chunks(10) {
            let futs = batch.iter().map(|digest| async move {
                let url = format!("{CACHE_URL}/{digest}.narinfo");
                let text = fetch_cached_text_in(&url, NIX_CACHE_NAME).await?;
                let info = parse_narinfo(&text)
                    .with_context(|| format!("Parsing narinfo for {digest}"))?;
                Ok::<_, anyhow::Error>((digest.clone(), info))
            });
            let results = try_join_all(futs).await?;
            for (digest, info) in results {
                for r in &info.references {
                    let ref_digest: String = r.chars().take(32).collect();
                    if seen.insert(ref_digest.clone()) {
                        next.push(ref_digest);
                    }
                }
                closure.insert(digest, info);
            }
            on_discovered(closure.len());
        }
        frontier = next;
    }

    let root = closure
        .get(root_digest)
        .ok_or_else(|| anyhow::anyhow!("Root digest missing from closure"))?;
    let root_store_path = root.store_path.clone();

    let total_paths = closure.len();
    let total_compressed_bytes: u64 = closure.values().map(|i| i.file_size).sum();
    let total_uncompressed_bytes: u64 = closure.values().map(|i| i.nar_size).sum();

    let by_basename: HashMap<String, NarInfo> = closure
        .into_values()
        .map(|info| (info.basename.clone(), info))
        .collect();

    Ok(ClosureIndex {
        root_store_path,
        by_basename,
        total_paths,
        total_compressed_bytes,
        total_uncompressed_bytes,
    })
}

/// Build an async lazy 9p filesystem for `/nix/store`: only the store paths
/// actually opened by PostgreSQL inside `unkernel` are fetched, decompressed,
/// and unpacked on demand.
pub async fn build_lazy_store_fs<F>(
    closure: Rc<ClosureIndex>,
    on_stats: F,
) -> Result<(LazyFs, Rc<RefCell<LazyStoreStats>>)>
where
    F: Fn(LazyStoreStats) + 'static,
{
    let backing = MemoryFs::new().await?;
    let basenames: Vec<String> = closure.by_basename.keys().cloned().collect();

    let stats = Rc::new(RefCell::new(LazyStoreStats {
        loaded_paths: 0,
        total_paths: closure.total_paths,
        loaded_compressed_bytes: 0,
        total_compressed_bytes: closure.total_compressed_bytes,
        last_path: String::new(),
    }));
    let on_stats = Rc::new(on_stats);

    let lazy_fs = LazyFs::new(&backing, &basenames, {
        let backing = backing.clone();
        let closure = closure.clone();
        let stats = stats.clone();
        let on_stats = on_stats.clone();
        move |basename: String| {
            let backing = backing.clone();
            let closure = closure.clone();
            let stats = stats.clone();
            let on_stats = on_stats.clone();
            async move {
                let info = closure
                    .by_basename
                    .get(&basename)
                    .ok_or_else(|| anyhow::anyhow!("Unknown store path: {basename}"))?
                    .clone();
                let url = format!("{CACHE_URL}/{}", info.url);
                let compressed = fetch_cached_bytes_in(&url, NIX_CACHE_NAME).await?;

                // Yield once before CPU-bound decompression so UI stays responsive.
                yield_to_browser().await;

                let raw_nar = decompress_nar(&compressed, &info.compression)
                    .with_context(|| format!("Decompressing {}", info.basename))?;
                let entries = parse_nar(&raw_nar)
                    .with_context(|| format!("Parsing NAR {}", info.basename))?;
                write_nar_to_memory_fs(&backing, &info.basename, &entries)
                    .with_context(|| format!("Materializing {} into MemoryFs", info.basename))?;

                let snapshot = {
                    let mut st = stats.borrow_mut();
                    st.loaded_paths += 1;
                    st.loaded_compressed_bytes += info.file_size;
                    st.last_path = info.basename.clone();
                    st.clone()
                };
                on_stats(snapshot);
                Ok(())
            }
        }
    })?;

    Ok((lazy_fs, stats))
}

fn pgdata_fallback_cache_url(digest: &str) -> String {
    format!("https://locksmith.local/pgdata/v1/{digest}.tar.gz")
}

/// Fetch the build-time pre-initialized `pgdata/pg<major>.tar.zst` static file
/// (cached in Browser Cache API), falling back to any runtime-cached snapshot if needed.
/// Returns `(tar_bytes, compressed_size)`.
pub async fn load_pgdata_snapshot(version: &PostgresVersion) -> Result<Option<(Vec<u8>, usize)>> {
    if let Ok(zst_bytes) = fetch_cached_bytes_in(version.pgdata_path, PGDATA_CACHE_NAME).await {
        // Guard against SPA fallbacks returning HTML instead of a Zstd frame (magic 0xFD2FB528).
        if zst_bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
            let compressed_len = zst_bytes.len();
            yield_to_browser().await;
            let tar_bytes = decompress_nar(&zst_bytes, "zstd")
                .context("Decompressing prebuilt pgdata.tar.zst")?;
            return Ok(Some((tar_bytes, compressed_len)));
        }
    }

    let fallback_url = pgdata_fallback_cache_url(version.digest);
    let Some(gz_bytes) = get_cached_bytes(&fallback_url, PGDATA_CACHE_NAME).await else {
        return Ok(None);
    };
    let gz_len = gz_bytes.len();
    let tar_bytes = gzip_decompress(&gz_bytes)
        .await
        .context("Decompressing cached pgdata.tar.gz")?;
    Ok(Some((tar_bytes, gz_len)))
}

/// Save a fallback runtime-generated `pgdata.tar` in Browser Cache API.
pub async fn save_fallback_pgdata(digest: &str, tar_bytes: &[u8]) -> Result<usize> {
    let gz_bytes = gzip_compress(tar_bytes)
        .await
        .context("Compressing pgdata.tar with gzip")?;
    let size = gz_bytes.len();
    let url = pgdata_fallback_cache_url(digest);
    put_cached_bytes(&url, PGDATA_CACHE_NAME, &gz_bytes).await;
    Ok(size)
}

/// Clear all Locksmith browser caches (Nix NARs and cached pgdata snapshots).
pub async fn clear_all_caches() -> Result<()> {
    delete_caches(&[NIX_CACHE_NAME, PGDATA_CACHE_NAME]).await
}

#[cfg(target_arch = "wasm32")]
async fn yield_to_browser() {
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::JsFuture;

    #[wasm_bindgen(inline_js = r#"
export function jsYieldFrame() {
    return new Promise((resolve) => setTimeout(resolve, 0));
}
"#)]
    extern "C" {
        fn jsYieldFrame() -> js_sys::Promise;
    }

    let _ = JsFuture::from(jsYieldFrame()).await;
}

#[cfg(not(target_arch = "wasm32"))]
async fn yield_to_browser() {}

#[cfg(target_arch = "wasm32")]
async fn open_cache(name: &str) -> Option<web_sys::Cache> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window()?;
    let caches = window.caches().ok()?;
    let val = JsFuture::from(caches.open(name)).await.ok()?;
    val.dyn_into::<web_sys::Cache>().ok()
}

#[cfg(target_arch = "wasm32")]
async fn get_cached_bytes(url: &str, cache_name: &str) -> Option<Vec<u8>> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let cache = open_cache(cache_name).await?;
    let matched = JsFuture::from(cache.match_with_str(url)).await.ok()?;
    let resp = matched.dyn_into::<web_sys::Response>().ok()?;
    let buf_promise = resp.array_buffer().ok()?;
    let buf = JsFuture::from(buf_promise).await.ok()?;
    Some(js_sys::Uint8Array::new(&buf).to_vec())
}

#[cfg(target_arch = "wasm32")]
async fn put_cached_bytes(url: &str, cache_name: &str, bytes: &[u8]) {
    use wasm_bindgen_futures::JsFuture;

    let Some(cache) = open_cache(cache_name).await else {
        return;
    };
    let arr = js_sys::Uint8Array::from(bytes);
    let init = web_sys::ResponseInit::new();
    init.set_status(200);
    if let Ok(resp) = web_sys::Response::new_with_opt_buffer_source_and_init(Some(&arr), &init) {
        let _ = JsFuture::from(cache.put_with_str(url, &resp)).await;
    }
}

#[cfg(target_arch = "wasm32")]
async fn delete_caches(names: &[&str]) -> Result<()> {
    use wasm_bindgen_futures::JsFuture;

    let Some(window) = web_sys::window() else {
        return Ok(());
    };
    let Ok(caches) = window.caches() else {
        return Ok(());
    };
    for name in names {
        let _ = JsFuture::from(caches.delete(name)).await;
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
async fn fetch_cached_response_in(url: &str, cache_name: &str) -> Result<web_sys::Response> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let cache = open_cache(cache_name).await;
    if let Some(ref c) = cache
        && let Ok(matched) = JsFuture::from(c.match_with_str(url)).await
        && let Ok(resp) = matched.dyn_into::<web_sys::Response>()
    {
        return Ok(resp);
    }

    let window = web_sys::window().ok_or_else(|| anyhow::anyhow!("No browser window"))?;
    let resp_val = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|e| anyhow::anyhow!("fetch({url}) failed: {e:?}"))?;
    let resp: web_sys::Response = resp_val
        .dyn_into()
        .map_err(|_| anyhow::anyhow!("fetch({url}) did not return Response"))?;
    if !resp.ok() {
        bail!("GET {url}: HTTP {}", resp.status());
    }

    if let Some(ref c) = cache
        && let Ok(cloned) = resp.clone()
    {
        let _ = JsFuture::from(c.put_with_str(url, &cloned)).await;
    }
    Ok(resp)
}

#[cfg(target_arch = "wasm32")]
async fn fetch_cached_text_in(url: &str, cache_name: &str) -> Result<String> {
    use wasm_bindgen_futures::JsFuture;

    let resp = fetch_cached_response_in(url, cache_name).await?;
    let text_promise = resp
        .text()
        .map_err(|e| anyhow::anyhow!("Response.text({url}) failed: {e:?}"))?;
    let text = JsFuture::from(text_promise)
        .await
        .map_err(|e| anyhow::anyhow!("Reading text({url}) failed: {e:?}"))?
        .as_string()
        .unwrap_or_default();
    Ok(text)
}

#[cfg(target_arch = "wasm32")]
async fn fetch_cached_bytes_in(url: &str, cache_name: &str) -> Result<Vec<u8>> {
    use wasm_bindgen_futures::JsFuture;

    let resp = fetch_cached_response_in(url, cache_name).await?;
    let buf_promise = resp
        .array_buffer()
        .map_err(|e| anyhow::anyhow!("Response.arrayBuffer({url}) failed: {e:?}"))?;
    let buf = JsFuture::from(buf_promise)
        .await
        .map_err(|e| anyhow::anyhow!("Reading bytes({url}) failed: {e:?}"))?;
    Ok(js_sys::Uint8Array::new(&buf).to_vec())
}

#[cfg(not(target_arch = "wasm32"))]
async fn get_cached_bytes(_url: &str, _cache_name: &str) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
async fn put_cached_bytes(_url: &str, _cache_name: &str, _bytes: &[u8]) {}

#[cfg(not(target_arch = "wasm32"))]
async fn delete_caches(_names: &[&str]) -> Result<()> {
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
async fn fetch_cached_text_in(_url: &str, _cache_name: &str) -> Result<String> {
    bail!("Browser fetch requires wasm32 target")
}

#[cfg(not(target_arch = "wasm32"))]
async fn fetch_cached_bytes_in(_url: &str, _cache_name: &str) -> Result<Vec<u8>> {
    bail!("Browser fetch requires wasm32 target")
}
