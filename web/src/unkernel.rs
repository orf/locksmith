//! Thin Rust `wasm-bindgen` bindings around the pinned `unkernel` web SDK
//! loaded dynamically from jsDelivr CDN (no local npm toolchain or 11 MB binary
//! blob in the repository).

pub const UNKERNEL_VERSION: &str = "0.2.0-261127-3b71fa5";
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub const UNKERNEL_SDK_URL: &str =
    "https://cdn.jsdelivr.net/npm/unkernel@0.2.0-261127-3b71fa5/dist/web.mjs";

#[derive(Debug, Clone)]
pub struct SupportReport {
    pub ok: bool,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[cfg(target_arch = "wasm32")]
mod wasm_impl {
    use super::{ExecResult, SupportReport, UNKERNEL_SDK_URL};
    use anyhow::{Context, Result, anyhow};
    use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::task::{Context as TaskContext, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::{JsFuture, future_to_promise};
    use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};

    #[wasm_bindgen(inline_js = r#"
let cachedModulePromise = null;

function loadSdk(url) {
    if (!cachedModulePromise) {
        cachedModulePromise = import(/* @vite-ignore */ url);
    }
    return cachedModulePromise;
}

export async function jsCheckSupport(url) {
    const mod = await loadSdk(url);
    return await mod.checkSupport();
}

export async function jsCreateMemoryFs(url) {
    const mod = await loadSdk(url);
    return new mod.MemoryFs();
}

export function jsMemFsMkdirp(fs, path, mode) {
    fs.mkdirp(path, { mode });
}

export function jsMemFsWriteFile(fs, path, bytes, mode) {
    fs.writeFile(path, bytes, { mode });
}

export function jsMemFsWriteLink(fs, path, target) {
    fs.writeLink(path, target);
}

export function jsMemFsReadFile(fs, path) {
    return fs.readFile(path);
}

export function jsMemFsExists(fs, path) {
    return !!fs.exists(path);
}

export function jsMemFsRmForce(fs, path) {
    fs.rm(path, { recursive: true, force: true });
}

export function jsCreateLazyFs(memFs, knownBasenames, loadPathFn) {
    const known = new Set(knownBasenames);
    const loaded = new Set();
    const inflight = new Map();

    function rootSeg(p) {
        if (!p || p === "/") return null;
        const trimmed = p.startsWith("/") ? p.slice(1) : p;
        const slash = trimmed.indexOf("/");
        return slash === -1 ? trimmed : trimmed.slice(0, slash);
    }

    function ensure(p) {
        const seg = rootSeg(p);
        if (!seg || !known.has(seg) || loaded.has(seg)) return null;
        let prom = inflight.get(seg);
        if (!prom) {
            prom = Promise.resolve(loadPathFn(seg)).then(
                () => {
                    loaded.add(seg);
                    inflight.delete(seg);
                },
                (err) => {
                    inflight.delete(seg);
                    throw err;
                }
            );
            inflight.set(seg, prom);
        }
        return prom;
    }

    const rootEntries = knownBasenames.map((name) => ({ name, type: "dir" }));

    return {
        getattr(p) {
            if (p === "/" || p === "") return memFs.getattr("/");
            const w = ensure(p);
            return w ? w.then(() => memFs.getattr(p)) : memFs.getattr(p);
        },
        readdir(p) {
            if (p === "/" || p === "") return rootEntries;
            const w = ensure(p);
            return w ? w.then(() => memFs.readdir(p)) : memFs.readdir(p);
        },
        open(p, flags) {
            const w = ensure(p);
            return w ? w.then(() => memFs.open(p, flags)) : memFs.open(p, flags);
        },
        readlink(p) {
            const w = ensure(p);
            return w ? w.then(() => memFs.readlink(p)) : memFs.readlink(p);
        },
        statfs() {
            return memFs.statfs();
        },
    };
}

export async function jsBootKernel(url, memoryMiB, worker, mounts) {
    const mod = await loadSdk(url);
    const mountObj = {};
    for (const m of mounts) {
        const spec = { fs: m.fs, readOnly: m.readOnly };
        if (m.requestTimeout !== undefined && m.requestTimeout !== null) {
            spec.requestTimeout = m.requestTimeout;
        }
        mountObj[m.path] = spec;
    }
    return await mod.createKernel({
        memoryMiB,
        worker,
        mounts: mountObj,
    });
}

export async function jsExec(vm, cmd, args, input) {
    const opts = input != null ? { input } : undefined;
    return await vm.exec(cmd, args, opts);
}

export async function jsConnect(vm, port) {
    return await vm.connect(port);
}

export function jsStop(vm) {
    try { vm.stop(); } catch (_) {}
}

export function jsCleanupSocket(sock, reader, writer) {
    try { reader.cancel().catch(() => {}); } catch (_) {}
    try { writer.abort().catch(() => {}); } catch (_) {}
    try { sock.close(); } catch (_) {}
}

export async function jsGzipCompress(bytes) {
    const cs = new CompressionStream("gzip");
    const writer = cs.writable.getWriter();
    writer.write(bytes);
    writer.close();
    const buf = await new Response(cs.readable).arrayBuffer();
    return new Uint8Array(buf);
}

export async function jsGzipDecompress(bytes) {
    const ds = new DecompressionStream("gzip");
    const writer = ds.writable.getWriter();
    writer.write(bytes);
    writer.close();
    const buf = await new Response(ds.readable).arrayBuffer();
    return new Uint8Array(buf);
}
"#)]
    extern "C" {
        #[wasm_bindgen(catch)]
        fn jsCheckSupport(url: &str) -> Result<Promise, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsCreateMemoryFs(url: &str) -> Result<Promise, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsMemFsMkdirp(fs: &JsValue, path: &str, mode: u32) -> Result<(), JsValue>;
        #[wasm_bindgen(catch)]
        fn jsMemFsWriteFile(
            fs: &JsValue,
            path: &str,
            bytes: &Uint8Array,
            mode: u32,
        ) -> Result<(), JsValue>;
        #[wasm_bindgen(catch)]
        fn jsMemFsWriteLink(fs: &JsValue, path: &str, target: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch)]
        fn jsMemFsReadFile(fs: &JsValue, path: &str) -> Result<Uint8Array, JsValue>;
        fn jsMemFsExists(fs: &JsValue, path: &str) -> bool;
        #[wasm_bindgen(catch)]
        fn jsMemFsRmForce(fs: &JsValue, path: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch)]
        fn jsCreateLazyFs(
            mem_fs: &JsValue,
            known_basenames: &Array,
            load_path_fn: &JsValue,
        ) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsBootKernel(
            url: &str,
            memory_mib: u32,
            worker: bool,
            mounts: &Array,
        ) -> Result<Promise, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsExec(
            vm: &JsValue,
            cmd: &str,
            args: &Array,
            input: Option<&str>,
        ) -> Result<Promise, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsConnect(vm: &JsValue, port: u16) -> Result<Promise, JsValue>;
        fn jsStop(vm: &JsValue);
        fn jsCleanupSocket(sock: &JsValue, reader: &JsValue, writer: &JsValue);
        #[wasm_bindgen(catch)]
        fn jsGzipCompress(bytes: &Uint8Array) -> Result<Promise, JsValue>;
        #[wasm_bindgen(catch)]
        fn jsGzipDecompress(bytes: &Uint8Array) -> Result<Promise, JsValue>;
    }

    fn js_err(err: JsValue) -> anyhow::Error {
        if let Some(s) = err.as_string() {
            return anyhow!("{s}");
        }
        if let Ok(msg) = Reflect::get(&err, &JsValue::from_str("message"))
            && let Some(s) = msg.as_string()
        {
            return anyhow!("{s}");
        }
        anyhow!("{err:?}")
    }

    fn js_err_io(err: JsValue) -> io::Error {
        io::Error::other(js_err(err).to_string())
    }

    /// Compress bytes using the browser's native `CompressionStream("gzip")`.
    pub async fn gzip_compress(bytes: &[u8]) -> Result<Vec<u8>> {
        let arr = Uint8Array::from(bytes);
        let promise = jsGzipCompress(&arr).map_err(js_err)?;
        let out = JsFuture::from(promise).await.map_err(js_err)?;
        Ok(Uint8Array::new(&out).to_vec())
    }

    /// Decompress bytes using the browser's native `DecompressionStream("gzip")`.
    pub async fn gzip_decompress(bytes: &[u8]) -> Result<Vec<u8>> {
        let arr = Uint8Array::from(bytes);
        let promise = jsGzipDecompress(&arr).map_err(js_err)?;
        let out = JsFuture::from(promise).await.map_err(js_err)?;
        Ok(Uint8Array::new(&out).to_vec())
    }

    /// Check browser support (JSPI, WebAssembly, etc.) using `unkernel`'s `checkSupport()`.
    pub async fn check_support() -> Result<SupportReport> {
        let promise = jsCheckSupport(UNKERNEL_SDK_URL).map_err(js_err)?;
        let val = JsFuture::from(promise).await.map_err(js_err)?;
        let ok = Reflect::get(&val, &JsValue::from_str("ok"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut problems = Vec::new();
        if let Ok(arr_val) = Reflect::get(&val, &JsValue::from_str("problems"))
            && let Ok(arr) = arr_val.dyn_into::<Array>()
        {
            for item in arr.iter() {
                if let Some(s) = item.as_string() {
                    problems.push(s);
                }
            }
        }
        Ok(SupportReport { ok, problems })
    }

    /// In-memory filesystem served to the guest over 9p-on-vsock.
    #[derive(Clone)]
    pub struct MemoryFs {
        inner: JsValue,
    }

    impl MemoryFs {
        pub async fn new() -> Result<Self> {
            let promise = jsCreateMemoryFs(UNKERNEL_SDK_URL).map_err(js_err)?;
            let inner = JsFuture::from(promise).await.map_err(js_err)?;
            Ok(Self { inner })
        }

        pub fn mkdirp(&self, path: &str, mode: u32) -> Result<()> {
            jsMemFsMkdirp(&self.inner, path, mode).map_err(js_err)
        }

        pub fn write_file(&self, path: &str, data: &[u8], mode: u32) -> Result<()> {
            let arr = Uint8Array::from(data);
            jsMemFsWriteFile(&self.inner, path, &arr, mode).map_err(js_err)
        }

        pub fn write_link(&self, path: &str, target: &str) -> Result<()> {
            jsMemFsWriteLink(&self.inner, path, target).map_err(js_err)
        }

        pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
            let arr = jsMemFsReadFile(&self.inner, path).map_err(js_err)?;
            Ok(arr.to_vec())
        }

        pub fn exists(&self, path: &str) -> bool {
            jsMemFsExists(&self.inner, path)
        }

        pub fn rm_force(&self, path: &str) -> Result<()> {
            jsMemFsRmForce(&self.inner, path).map_err(js_err)
        }
    }

    /// Async lazy 9p filesystem backed by a `MemoryFs` that materializes top-level
    /// store paths on first guest access.
    #[derive(Clone)]
    pub struct LazyFs {
        inner: JsValue,
        _keep_alive: Rc<Closure<dyn Fn(String) -> Promise>>,
    }

    impl LazyFs {
        pub fn new<F, Fut>(
            backing: &MemoryFs,
            known_basenames: &[String],
            loader: F,
        ) -> Result<Self>
        where
            F: Fn(String) -> Fut + 'static,
            Fut: Future<Output = Result<()>> + 'static,
        {
            let js_names = Array::new();
            for name in known_basenames {
                js_names.push(&JsValue::from_str(name));
            }
            let cb = Closure::<dyn Fn(String) -> Promise>::new(move |seg: String| {
                let fut = loader(seg);
                future_to_promise(async move {
                    fut.await
                        .map(|()| JsValue::UNDEFINED)
                        .map_err(|e| JsValue::from_str(&format!("{e:#}")))
                })
            });
            let inner = jsCreateLazyFs(&backing.inner, &js_names, cb.as_ref()).map_err(js_err)?;
            Ok(Self {
                inner,
                _keep_alive: Rc::new(cb),
            })
        }
    }

    struct MountEntry {
        path: String,
        fs: JsValue,
        read_only: bool,
        request_timeout: Option<u32>,
        _lazy: Option<LazyFs>,
    }

    pub struct KernelBuilder {
        sdk_url: String,
        memory_mib: u32,
        worker: bool,
        mounts: Vec<MountEntry>,
    }

    impl Default for KernelBuilder {
        fn default() -> Self {
            Self {
                sdk_url: UNKERNEL_SDK_URL.to_owned(),
                memory_mib: 512,
                worker: true,
                mounts: Vec::new(),
            }
        }
    }

    impl KernelBuilder {
        pub fn memory_mib(mut self, mib: u32) -> Self {
            self.memory_mib = mib;
            self
        }

        pub fn worker(mut self, enabled: bool) -> Self {
            self.worker = enabled;
            self
        }

        pub fn mount_memory_rw(mut self, guest_path: impl Into<String>, fs: MemoryFs) -> Self {
            self.mounts.push(MountEntry {
                path: guest_path.into(),
                fs: fs.inner,
                read_only: false,
                request_timeout: None,
                _lazy: None,
            });
            self
        }

        pub fn mount_lazy_ro(mut self, guest_path: impl Into<String>, lazy_fs: LazyFs) -> Self {
            let fs_val = lazy_fs.inner.clone();
            self.mounts.push(MountEntry {
                path: guest_path.into(),
                fs: fs_val,
                read_only: true,
                // 0 disables 9p per-request timeout so slow on-demand downloads never fail.
                request_timeout: Some(0),
                _lazy: Some(lazy_fs),
            });
            self
        }

        pub async fn boot(self) -> Result<Unkernel> {
            let mounts_arr = Array::new();
            let mut keep_lazy = Vec::new();
            for m in self.mounts {
                let obj = Object::new();
                Reflect::set(
                    &obj,
                    &JsValue::from_str("path"),
                    &JsValue::from_str(&m.path),
                )
                .map_err(js_err)?;
                Reflect::set(&obj, &JsValue::from_str("fs"), &m.fs).map_err(js_err)?;
                Reflect::set(
                    &obj,
                    &JsValue::from_str("readOnly"),
                    &JsValue::from_bool(m.read_only),
                )
                .map_err(js_err)?;
                if let Some(timeout) = m.request_timeout {
                    Reflect::set(
                        &obj,
                        &JsValue::from_str("requestTimeout"),
                        &JsValue::from_f64(f64::from(timeout)),
                    )
                    .map_err(js_err)?;
                }
                if let Some(lazy) = m._lazy {
                    keep_lazy.push(lazy);
                }
                mounts_arr.push(&obj);
            }
            let promise = jsBootKernel(&self.sdk_url, self.memory_mib, self.worker, &mounts_arr)
                .map_err(js_err)?;
            let inner = JsFuture::from(promise)
                .await
                .map_err(js_err)
                .context("Booting unkernel Linux VM")?;
            Ok(Unkernel {
                inner,
                _lazy_mounts: Rc::new(keep_lazy),
            })
        }
    }

    /// Handle to a running `unkernel` Linux guest VM.
    #[derive(Clone)]
    pub struct Unkernel {
        inner: JsValue,
        _lazy_mounts: Rc<Vec<LazyFs>>,
    }

    impl Unkernel {
        pub fn builder() -> KernelBuilder {
            KernelBuilder::default()
        }

        pub async fn exec(&self, cmd: &str, args: &[&str]) -> Result<ExecResult> {
            self.exec_with_input(cmd, args, None).await
        }

        pub async fn exec_with_input(
            &self,
            cmd: &str,
            args: &[&str],
            input: Option<&str>,
        ) -> Result<ExecResult> {
            let js_args = Array::new();
            for a in args {
                js_args.push(&JsValue::from_str(a));
            }
            let promise = jsExec(&self.inner, cmd, &js_args, input).map_err(js_err)?;
            let val = JsFuture::from(promise).await.map_err(js_err)?;
            let stdout = Reflect::get(&val, &JsValue::from_str("stdout"))
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            let stderr = Reflect::get(&val, &JsValue::from_str("stderr"))
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            let exit_code = Reflect::get(&val, &JsValue::from_str("exitCode"))
                .ok()
                .and_then(|v| v.as_f64())
                .map(|n| n as i32)
                .unwrap_or(-1);
            Ok(ExecResult {
                stdout,
                stderr,
                exit_code,
            })
        }

        /// Open a raw TCP connection to `127.0.0.1:<port>` inside the guest over vsock.
        pub async fn connect(&self, port: u16) -> Result<GuestTcpStream> {
            let promise = jsConnect(&self.inner, port).map_err(js_err)?;
            let sock = JsFuture::from(promise)
                .await
                .map_err(js_err)
                .with_context(|| format!("Connecting to guest 127.0.0.1:{port}"))?;
            GuestTcpStream::from_js(sock)
        }

        pub fn stop(&self) {
            jsStop(&self.inner);
        }
    }

    type JsBoxFuture = Pin<Box<dyn Future<Output = Result<JsValue, JsValue>>>>;

    /// Duplex TCP stream to a guest loopback port, bridging `unkernel`'s Web
    /// `ReadableStream` / `WritableStream` into `tokio::io::AsyncRead + AsyncWrite`.
    pub struct GuestTcpStream {
        socket: JsValue,
        reader: ReadableStreamDefaultReader,
        writer: WritableStreamDefaultWriter,
        read_buf: Vec<u8>,
        read_pos: usize,
        read_eof: bool,
        read_fut: Option<JsBoxFuture>,
        write_fut: Option<JsBoxFuture>,
        shutdown_fut: Option<JsBoxFuture>,
    }

    impl Unpin for GuestTcpStream {}

    impl GuestTcpStream {
        fn from_js(socket: JsValue) -> Result<Self> {
            let readable: web_sys::ReadableStream =
                Reflect::get(&socket, &JsValue::from_str("readable"))
                    .map_err(js_err)?
                    .dyn_into()
                    .map_err(|_| anyhow!("GuestSocket.readable is not a ReadableStream"))?;
            let writable: web_sys::WritableStream =
                Reflect::get(&socket, &JsValue::from_str("writable"))
                    .map_err(js_err)?
                    .dyn_into()
                    .map_err(|_| anyhow!("GuestSocket.writable is not a WritableStream"))?;

            let reader: ReadableStreamDefaultReader = readable
                .get_reader()
                .dyn_into()
                .map_err(|_| anyhow!("Expected ReadableStreamDefaultReader"))?;
            let writer = writable.get_writer().map_err(js_err)?;

            Ok(Self {
                socket,
                reader,
                writer,
                read_buf: Vec::new(),
                read_pos: 0,
                read_eof: false,
                read_fut: None,
                write_fut: None,
                shutdown_fut: None,
            })
        }

        fn poll_pending_write(&mut self, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            if let Some(fut) = self.write_fut.as_mut() {
                match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(_)) => {
                        self.write_fut = None;
                    }
                    Poll::Ready(Err(err)) => {
                        self.write_fut = None;
                        return Poll::Ready(Err(js_err_io(err)));
                    }
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    impl Drop for GuestTcpStream {
        fn drop(&mut self) {
            self.read_fut = None;
            self.write_fut = None;
            self.shutdown_fut = None;
            jsCleanupSocket(&self.socket, self.reader.as_ref(), self.writer.as_ref());
        }
    }

    impl AsyncRead for GuestTcpStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.read_pos < self.read_buf.len() {
                let avail = &self.read_buf[self.read_pos..];
                let n = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..n]);
                self.read_pos += n;
                if self.read_pos == self.read_buf.len() {
                    self.read_buf.clear();
                    self.read_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }

            if self.read_eof {
                return Poll::Ready(Ok(()));
            }

            if self.read_fut.is_none() {
                let promise = self.reader.read();
                self.read_fut = Some(Box::pin(JsFuture::from(promise)));
            }

            let fut = self.read_fut.as_mut().unwrap();
            match fut.as_mut().poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(err)) => {
                    self.read_fut = None;
                    Poll::Ready(Err(js_err_io(err)))
                }
                Poll::Ready(Ok(result)) => {
                    self.read_fut = None;
                    let done = Reflect::get(&result, &JsValue::from_str("done"))
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    if done {
                        self.read_eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    let val =
                        Reflect::get(&result, &JsValue::from_str("value")).map_err(js_err_io)?;
                    let chunk = Uint8Array::new(&val).to_vec();
                    if chunk.is_empty() {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    let n = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.read_buf = chunk;
                        self.read_pos = n;
                    }
                    Poll::Ready(Ok(()))
                }
            }
        }
    }

    impl AsyncWrite for GuestTcpStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.poll_pending_write(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            if data.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let arr = Uint8Array::from(data);
            let promise = self.writer.write_with_chunk(&arr);
            self.write_fut = Some(Box::pin(JsFuture::from(promise)));
            let _ = self.poll_pending_write(cx);
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            self.poll_pending_write(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<io::Result<()>> {
            match self.poll_pending_write(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            if self.shutdown_fut.is_none() {
                let promise = self.writer.close();
                self.shutdown_fut = Some(Box::pin(JsFuture::from(promise)));
            }
            let fut = self.shutdown_fut.as_mut().unwrap();
            match fut.as_mut().poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(_)) => {
                    self.shutdown_fut = None;
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(err)) => {
                    self.shutdown_fut = None;
                    Poll::Ready(Err(js_err_io(err)))
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod host_stub {
    use super::{ExecResult, SupportReport};
    use anyhow::{Result, bail};
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    pub async fn gzip_compress(_bytes: &[u8]) -> Result<Vec<u8>> {
        bail!("wasm32 only")
    }

    pub async fn gzip_decompress(_bytes: &[u8]) -> Result<Vec<u8>> {
        bail!("wasm32 only")
    }

    pub async fn check_support() -> Result<SupportReport> {
        Ok(SupportReport {
            ok: false,
            problems: vec!["unkernel web runtime requires wasm32 browser target".into()],
        })
    }

    #[derive(Clone)]
    pub struct MemoryFs;
    impl MemoryFs {
        pub async fn new() -> Result<Self> {
            bail!("MemoryFs requires wasm32 browser target")
        }
        pub fn mkdirp(&self, _path: &str, _mode: u32) -> Result<()> {
            bail!("wasm32 only")
        }
        pub fn write_file(&self, _path: &str, _data: &[u8], _mode: u32) -> Result<()> {
            bail!("wasm32 only")
        }
        pub fn write_link(&self, _path: &str, _target: &str) -> Result<()> {
            bail!("wasm32 only")
        }
        pub fn read_file(&self, _path: &str) -> Result<Vec<u8>> {
            bail!("wasm32 only")
        }
        pub fn exists(&self, _path: &str) -> bool {
            false
        }
        pub fn rm_force(&self, _path: &str) -> Result<()> {
            bail!("wasm32 only")
        }
    }

    #[derive(Clone)]
    pub struct LazyFs;
    impl LazyFs {
        pub fn new<F, Fut>(
            _backing: &MemoryFs,
            _known_basenames: &[String],
            _loader: F,
        ) -> Result<Self>
        where
            F: Fn(String) -> Fut + 'static,
            Fut: Future<Output = Result<()>> + 'static,
        {
            bail!("wasm32 only")
        }
    }

    #[derive(Default)]
    pub struct KernelBuilder;
    impl KernelBuilder {
        pub fn memory_mib(self, _mib: u32) -> Self {
            self
        }
        pub fn worker(self, _enabled: bool) -> Self {
            self
        }
        pub fn mount_memory_rw(self, _guest_path: impl Into<String>, _fs: MemoryFs) -> Self {
            self
        }
        pub fn mount_lazy_ro(self, _guest_path: impl Into<String>, _lazy_fs: LazyFs) -> Self {
            self
        }
        pub async fn boot(self) -> Result<Unkernel> {
            bail!("Unkernel requires wasm32 browser target")
        }
    }

    #[derive(Clone)]
    pub struct Unkernel;
    impl Unkernel {
        pub fn builder() -> KernelBuilder {
            KernelBuilder
        }
        pub async fn exec(&self, _cmd: &str, _args: &[&str]) -> Result<ExecResult> {
            bail!("wasm32 only")
        }
        pub async fn exec_with_input(
            &self,
            _cmd: &str,
            _args: &[&str],
            _input: Option<&str>,
        ) -> Result<ExecResult> {
            bail!("wasm32 only")
        }
        pub async fn connect(&self, _port: u16) -> Result<GuestTcpStream> {
            bail!("wasm32 only")
        }
        pub fn stop(&self) {}
    }

    pub struct GuestTcpStream;
    impl AsyncRead for GuestTcpStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("wasm32 only")))
        }
    }
    impl AsyncWrite for GuestTcpStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::other("wasm32 only")))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use host_stub::*;
#[cfg(target_arch = "wasm32")]
pub use wasm_impl::*;
