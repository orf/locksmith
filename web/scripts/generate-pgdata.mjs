#!/usr/bin/env node
// Pre-generates initialized PostgreSQL data directories (`pgdata`) inside unkernel
// using the exact pinned aarch64-linux Nix store paths from cache.nixos.org.
//
// Outputs gzipped tarballs into `web/assets/pgdata/pg<major>.tar.gz` so the browser
// app skips the ~9s `initdb` step even on a brand-new cold visit.

import fs from "node:fs/promises";
import path from "node:path";
import crypto from "node:crypto";
import zlib from "node:zlib";
import { promisify } from "node:util";
import { createKernel, MemoryFs } from "unkernel";
import { decompress as zstdDecompress } from "fzstd";
import xzPkg from "xz-decompress";

const zstdCompress = promisify(zlib.zstdCompress);
const XzReadableStream = xzPkg.XzReadableStream ?? xzPkg.default?.XzReadableStream;

const CACHE_URL = "https://cache.nixos.org";
const SCRIPT_DIR = import.meta.dirname;
const OUT_DIR = path.resolve(SCRIPT_DIR, "../public/pgdata");
const NIX_CACHE_DIR = path.resolve(SCRIPT_DIR, ".cache/nix");
const INIT_SCRIPT = await fs.readFile(path.resolve(SCRIPT_DIR, "../src/init_postgres.sh"), "utf8");

// Keep in sync with web/src/nix/mod.rs POSTGRES_VERSIONS.
const VERSIONS = [
  { id: "18", version: "18.7", digest: "cnggj4d48xrl91anpkz2zivgv1mfcsl1" },
  { id: "17", version: "17.12", digest: "h0sa5nfvmqh8s88g2ygx4cmmsgap7xwq" },
  { id: "16", version: "16.16", digest: "ssjqwxhydk4nib2mw7sz1mxbry0h1nrv" },
  { id: "15", version: "15.20", digest: "b56n1i4ry4qlfyd2h03zfkimyj30slm7" },
  { id: "14", version: "14.25", digest: "clxj3ybxas3zinlyy0kj3lj7k0i7mwqy" },
  { id: "13", version: "13.23", digest: "b61mn7qvg989niqvapl6i1qf1ayfba68" },
];

await fs.mkdir(OUT_DIR, { recursive: true });
await fs.mkdir(NIX_CACHE_DIR, { recursive: true });

const keyOf = (url) => crypto.createHash("sha256").update(url).digest("hex");

async function fetchCachedText(url) {
  const file = path.join(NIX_CACHE_DIR, `${keyOf(url)}.txt`);
  try {
    return await fs.readFile(file, "utf8");
  } catch {}
  const res = await fetch(url);
  if (!res.ok) throw new Error(`GET ${url}: HTTP ${res.status}`);
  const text = await res.text();
  await fs.writeFile(file, text, "utf8");
  return text;
}

async function fetchCachedBytes(url) {
  const file = path.join(NIX_CACHE_DIR, `${keyOf(url)}.bin`);
  try {
    return new Uint8Array(await fs.readFile(file));
  } catch {}
  const res = await fetch(url);
  if (!res.ok) throw new Error(`GET ${url}: HTTP ${res.status}`);
  const bytes = new Uint8Array(await res.arrayBuffer());
  await fs.writeFile(file, bytes);
  return bytes;
}

function parseNarinfo(text) {
  const fields = {};
  for (const line of text.split("\n")) {
    const sep = line.indexOf(": ");
    if (sep === -1) continue;
    const k = line.slice(0, sep);
    const v = line.slice(sep + 2).trim();
    if (k !== "Sig") fields[k] = v;
  }
  return {
    storePath: fields.StorePath,
    basename: fields.StorePath.slice("/nix/store/".length),
    url: fields.URL,
    compression: fields.Compression || "bzip2",
    references: (fields.References ?? "").split(" ").filter(Boolean),
  };
}

async function decompressNar(bytes, compression) {
  if (!compression || compression === "none") return bytes;
  if (compression === "zstd") return zstdDecompress(bytes);
  if (compression === "xz") {
    const input = new ReadableStream({
      start(c) {
        c.enqueue(bytes);
        c.close();
      },
    });
    const out = new XzReadableStream(input);
    const reader = out.getReader();
    const chunks = [];
    let total = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      chunks.push(value);
      total += value.byteLength;
    }
    const merged = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) {
      merged.set(c, offset);
      offset += c.byteLength;
    }
    return merged;
  }
  throw new Error(`Unsupported compression: ${compression}`);
}

function parseNar(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const decoder = new TextDecoder();
  let off = 0;
  const u64 = () => {
    const lo = view.getUint32(off, true);
    const hi = view.getUint32(off + 4, true);
    off += 8;
    return hi * 2 ** 32 + lo;
  };
  const blob = () => {
    const len = u64();
    const data = bytes.subarray(off, off + len);
    off += len + ((8 - (len % 8)) % 8);
    return data;
  };
  const str = () => decoder.decode(blob());
  const expect = (w) => {
    const g = str();
    if (g !== w) throw new Error(`NAR: expected "${w}", got "${g}"`);
  };
  expect("nix-archive-1");
  const entries = [];
  const node = (p) => {
    expect("(");
    expect("type");
    const t = str();
    if (t === "regular") {
      let tok = str();
      let executable = false;
      if (tok === "executable") {
        executable = true;
        expect("");
        tok = str();
      }
      if (tok !== "contents") throw new Error(`NAR: expected contents, got ${tok}`);
      entries.push({ path: p, type: "regular", executable, data: blob() });
      expect(")");
    } else if (t === "symlink") {
      expect("target");
      entries.push({ path: p, type: "symlink", target: str() });
      expect(")");
    } else if (t === "directory") {
      entries.push({ path: p, type: "directory" });
      while (true) {
        const tok = str();
        if (tok === ")") break;
        if (tok !== "entry") throw new Error(`NAR: expected entry, got ${tok}`);
        expect("(");
        expect("name");
        const name = str();
        expect("node");
        node(p ? `${p}/${name}` : name);
        expect(")");
      }
    } else {
      throw new Error(`NAR: unknown type ${t}`);
    }
  };
  node("");
  return entries;
}

async function walkClosure(rootDigest) {
  const closure = new Map();
  const seen = new Set([rootDigest]);
  let frontier = [rootDigest];
  while (frontier.length > 0) {
    const next = [];
    for (let i = 0; i < frontier.length; i += 10) {
      const batch = frontier.slice(i, i + 10);
      const infos = await Promise.all(
        batch.map(async (d) => parseNarinfo(await fetchCachedText(`${CACHE_URL}/${d}.narinfo`))),
      );
      for (let j = 0; j < batch.length; j++) {
        closure.set(batch[j], infos[j]);
        for (const ref of infos[j].references) {
          const rd = ref.slice(0, 32);
          if (!seen.has(rd)) {
            seen.add(rd);
            next.push(rd);
          }
        }
      }
    }
    frontier = next;
  }
  return closure;
}

function createLazyFs(closure) {
  const byBase = new Map([...closure.values()].map((info) => [info.basename, info]));
  const mem = new MemoryFs();
  const loaded = new Set();
  const inflight = new Map();
  const rootEntries = [...byBase.keys()].map((name) => ({ name, type: "dir" }));

  const segOf = (p) => {
    if (!p || p === "/") return null;
    const t = p.startsWith("/") ? p.slice(1) : p;
    const i = t.indexOf("/");
    return i === -1 ? t : t.slice(0, i);
  };

  const ensure = (p) => {
    const seg = segOf(p);
    if (!seg || !byBase.has(seg) || loaded.has(seg)) return null;
    let prom = inflight.get(seg);
    if (!prom) {
      prom = (async () => {
        const info = byBase.get(seg);
        const compressed = await fetchCachedBytes(`${CACHE_URL}/${info.url}`);
        const raw = await decompressNar(compressed, info.compression);
        const entries = parseNar(raw);
        const root = `/${seg}`;
        for (const e of entries) {
          const full = e.path ? `${root}/${e.path}` : root;
          if (e.type === "directory") mem.mkdirp(full, { mode: 0o755 });
          else if (e.type === "regular") mem.writeFile(full, e.data, { mode: e.executable ? 0o755 : 0o644 });
          else if (e.type === "symlink") mem.writeLink(full, e.target);
        }
        loaded.add(seg);
        inflight.delete(seg);
      })().catch((err) => {
        inflight.delete(seg);
        throw err;
      });
      inflight.set(seg, prom);
    }
    return prom;
  };

  return {
    fs: {
      getattr: (p) => {
        if (p === "/" || p === "") return mem.getattr("/");
        const w = ensure(p);
        return w ? w.then(() => mem.getattr(p)) : mem.getattr(p);
      },
      readdir: (p) => {
        if (p === "/" || p === "") return rootEntries;
        const w = ensure(p);
        return w ? w.then(() => mem.readdir(p)) : mem.readdir(p);
      },
      open: (p, flags) => {
        const w = ensure(p);
        return w ? w.then(() => mem.open(p, flags)) : mem.open(p, flags);
      },
      readlink: (p) => {
        const w = ensure(p);
        return w ? w.then(() => mem.readlink(p)) : mem.readlink(p);
      },
      statfs: () => mem.statfs(),
    },
    loadedCount: () => loaded.size,
  };
}

const force = process.argv.includes("--force");
const filterIds = process.argv.slice(2).filter((a) => !a.startsWith("--"));
const targets = filterIds.length > 0 ? VERSIONS.filter((v) => filterIds.includes(v.id)) : VERSIONS;

for (const pg of targets) {
  const outFile = path.join(OUT_DIR, `pg${pg.id}.tar.zst`);
  if (!force) {
    try {
      const st = await fs.stat(outFile);
      if (st.size > 0) {
        console.log(`[pg${pg.id}] already exists (${(st.size / 1e6).toFixed(2)} MB), skipping (pass --force to rebuild)`);
        continue;
      }
    } catch {}
  }

  const t0 = performance.now();
  console.log(`\n[pg${pg.id}] Generating pre-initialized pgdata for PostgreSQL ${pg.version} (${pg.digest})…`);
  const closure = await walkClosure(pg.digest);
  const pgBin = `${closure.get(pg.digest).storePath}/bin`;
  const lazy = createLazyFs(closure);
  const pgcache = new MemoryFs();

  const vm = await createKernel({
    memoryMiB: 512,
    mounts: {
      "/nix/store": { fs: lazy.fs, readOnly: true, requestTimeout: 0 },
      "/mnt/pgcache": { fs: pgcache, readOnly: false },
    },
  });

  try {
    const script = INIT_SCRIPT.replaceAll("{{PG_BIN}}", pgBin);
    const res = await vm.exec("/bin/sh", ["-c", script]);
    if (res.exitCode !== 0) {
      throw new Error(`init_postgres.sh failed for PG ${pg.version}:\n${res.stdout}\n${res.stderr}`);
    }
    const tarBytes = pgcache.readFile("/pgdata.tar");
    const zstBytes = await zstdCompress(tarBytes, {
      params: {
        [zlib.constants.ZSTD_c_compressionLevel]: 19,
        [zlib.constants.ZSTD_c_windowLog]: 25,
      },
    });
    await fs.writeFile(outFile, zstBytes);
    const sec = ((performance.now() - t0) / 1000).toFixed(2);
    console.log(
      `[pg${pg.id}] Wrote ${path.relative(process.cwd(), outFile)} — ${(tarBytes.byteLength / 1e6).toFixed(1)} MB tar -> ${(zstBytes.byteLength / 1e6).toFixed(2)} MB zstd (${lazy.loadedCount()}/${closure.size} Nix paths loaded, ${sec}s)`,
    );
  } finally {
    vm.stop();
  }
}

process.exit(0);
