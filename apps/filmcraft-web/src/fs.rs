//! Browser-backed host services: a virtual file table and the engine's [`Services`].
//!
//! - Media the user opens (`<input type=file>`, drag-and-drop, File System Access pickers, files
//!   kept in OPFS) are registered as `File`/`Blob` entries under a virtual path (`/files/<name>`).
//!   They are never copied whole: [`BlobReader`] serves the demuxers' range reads from a cache of
//!   1 MiB chunks (LRU, [`CACHE_BUDGET`]), fetched asynchronously with `Blob.slice().arrayBuffer()`.
//!   A read whose chunks are not cached yet starts the fetch (plus read-ahead) and fails with
//!   `WouldBlock`, marking [`filmcraft_media::pending`]: the frame server and imports retry once
//!   the bytes have arrived (the repaint hook wakes the UI).
//! - Files the app writes (saved projects, exports, captions) are kept in memory under their
//!   path and offered as a browser download; paths under `/opfs/` are written to the Origin
//!   Private File System instead (auto-save / crash recovery).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::rc::Rc;
use std::sync::Arc;

use filmcraft_engine::Services;
use filmcraft_media::reader::{ByteReader, MemReader, SharedReader};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

/// Chunk size of Blob range reads.
pub const CHUNK: u64 = 1 << 20;
/// Chunks fetched past the end of a read (sequential playback, demuxer scans).
const READ_AHEAD: u64 = 3;
/// Bytes of cached chunks kept (least recently used evicted).
pub const CACHE_BUDGET: usize = 384 << 20;
/// Largest Blob `read_file` will load whole (captions, interchange documents, projects).
const WHOLE_FILE_MAX: u64 = 256 << 20;
/// Cooldown before a previously failed chunk fetch is automatically retried (ms).
/// Prevents a single transient network blip or brief server restart from permanently
/// poisoning a media file into `MEDIA UNREADABLE`.
const FAILED_RETRY_COOLDOWN_MS: f64 = 3_000.0;
/// Backoff delays (ms) between automatic retries of transient remote Range chunk fetches.
const REMOTE_FETCH_RETRY_DELAYS_MS: [i32; 2] = [150, 450];

#[derive(Clone)]
enum Backing {
    Blob(web_sys::Blob),
    Remote { url: String, size: u64 },
}

enum Entry {
    Blob { id: u32, size: u64 },
    Mem(Arc<[u8]>),
}

#[derive(Default)]
struct Fs {
    entries: HashMap<String, Entry>,
    sources: HashMap<u32, Backing>,
    next_id: u32,
    chunks: HashMap<(u32, u64), (Arc<[u8]>, u64)>,
    bytes: usize,
    clock: u64,
    inflight: HashSet<(u32, u64)>,
    failed: HashMap<(u32, u64), (String, f64)>,
    /// Called when fetched bytes arrive (repaint the UI so pending frames are retried).
    on_data: Option<Rc<dyn Fn()>>,
    /// Called after a file was written (path, bytes): the app offers it as a download.
    on_write: Option<Rc<dyn Fn(&str, &[u8])>>,
}

thread_local! {
    static FS: RefCell<Fs> = RefCell::new(Fs::default());
    static DOWNLOADS: RefCell<crate::download_pacing::Pacer> = RefCell::new(crate::download_pacing::Pacer::default());
}

/// Wake-up hook for arriving data.
pub fn set_on_data(f: impl Fn() + 'static) {
    FS.with(|fs| fs.borrow_mut().on_data = Some(Rc::new(f)));
}

/// Hook for written files (downloads).
pub fn set_on_write(f: impl Fn(&str, &[u8]) + 'static) {
    FS.with(|fs| fs.borrow_mut().on_write = Some(Rc::new(f)));
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Register a browser `File` (or named `Blob`) at an unused virtual path; collisions get numbered names.
/// Name + size do not identify content: replacing an occupied path changes every project item referencing it.
pub fn register_blob(name: &str, blob: web_sys::Blob) -> String {
    let size = blob.size() as u64;
    let clean: String = name.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
    FS.with(|fs| {
        let mut fs = fs.borrow_mut();
        let (stem, ext) = match clean.rfind('.') {
            Some(i) if i > 0 => (clean[..i].to_string(), clean[i..].to_string()),
            _ => (clean.clone(), String::new()),
        };
        let mut n = 1;
        let path = loop {
            let p = if n == 1 { format!("/files/{clean}") } else { format!("/files/{stem} ({n}){ext}") };
            if !fs.entries.contains_key(&p) {
                break p;
            }
            n += 1;
        };
        let id = fs.next_id;
        fs.next_id += 1;
        fs.sources.insert(id, Backing::Blob(blob));
        fs.entries.insert(path.clone(), Entry::Blob { id, size });
        fs.recount();
        path
    })
}

/// Register a browser `Blob` at an exact virtual path (e.g. a server media path uploaded in this session).
pub fn register_blob_at(path: &str, blob: web_sys::Blob) {
    let size = blob.size() as u64;
    FS.with(|fs| {
        let mut fs = fs.borrow_mut();
        if let Some(Entry::Blob { id: old_id, .. }) = fs.entries.remove(path) {
            fs.drop_source(old_id);
        }
        let id = fs.next_id;
        fs.next_id += 1;
        fs.sources.insert(id, Backing::Blob(blob));
        fs.entries.insert(path.to_owned(), Entry::Blob { id, size });
        fs.recount();
    });
}

/// Upgrade an already-registered remote path to a local `Blob` (such as an OPFS cached proxy)
/// **in place**: when `size` matches, keep the existing internal `id` and all cached RAM chunks
/// so already-open readers (`WcSource` / `Mp4Source`) transparently switch to local disk reads
/// with zero interruption. Falls back to [`register_blob_at`] when not yet registered.
pub fn upgrade_to_local_blob(path: &str, blob: web_sys::Blob) {
    let size = blob.size() as u64;
    let upgraded = FS.with(|fs| {
        let mut fs = fs.borrow_mut();
        if let Some(Entry::Blob { id, size: existing_size }) = fs.entries.get(path)
            && *existing_size == size
        {
            let id = *id;
            fs.sources.insert(id, Backing::Blob(blob.clone()));
            fs.failed.retain(|(entry_id, _), _| *entry_id != id);
            return true;
        }
        false
    });
    if !upgraded {
        register_blob_at(path, blob);
    }
}

/// Register a same-origin HTTP Range-backed file at an exact virtual path.
/// If a local `Blob` of the same size is already registered at `path`, keep the faster local `Blob`.
pub fn register_remote(path: &str, url: String, size: u64) {
    FS.with(|fs| {
        let mut fs = fs.borrow_mut();
        if let Some(Entry::Blob { id, size: existing_size }) = fs.entries.get(path)
            && *existing_size == size
        {
            let keep = match fs.sources.get(id) {
                Some(Backing::Blob(_)) => true,
                Some(Backing::Remote { url: existing_url, .. }) => existing_url == &url,
                None => false,
            };
            if keep {
                return;
            }
        }
        if let Some(Entry::Blob { id: old_id, .. }) = fs.entries.remove(path) {
            fs.drop_source(old_id);
        }
        let id = fs.next_id;
        fs.next_id += 1;
        fs.sources.insert(id, Backing::Remote { url, size });
        fs.entries.insert(path.to_owned(), Entry::Blob { id, size });
        fs.recount();
    });
}

/// Put bytes at a path (no download).
pub fn put(path: &str, data: Vec<u8>) {
    FS.with(|fs| fs.borrow_mut().entries.insert(path.to_string(), Entry::Mem(data.into())));
}

/// The in-memory bytes written at `path` (saved projects and exports are held here; host mode
/// hands them to the host at the next frame instead of downloading them). Blob entries — opened
/// media — are never written, only registered, so a written path is always in memory.
pub fn mem_bytes(path: &str) -> Option<Arc<[u8]>> {
    FS.with(|fs| match fs.borrow().entries.get(path) {
        Some(Entry::Mem(b)) => Some(b.clone()),
        _ => None,
    })
}

/// (path, size, kind) of every file.
pub fn list() -> Vec<(String, u64, &'static str)> {
    FS.with(|fs| {
        let fs = fs.borrow();
        let mut v: Vec<_> = fs
            .entries
            .iter()
            .map(|(p, e)| match e {
                Entry::Blob { size, .. } => (p.clone(), *size, "blob"),
                Entry::Mem(b) => (p.clone(), b.len() as u64, "memory"),
            })
            .collect();
        v.sort();
        v
    })
}

/// The browser `Blob` behind a path (in-memory files are wrapped in a new Blob).
pub fn blob(path: &str) -> Option<web_sys::Blob> {
    FS.with(|fs| {
        let fs = fs.borrow();
        match fs.entries.get(path)? {
            Entry::Blob { id, .. } => match fs.sources.get(id) {
                Some(Backing::Blob(blob)) => Some(blob.clone()),
                _ => None,
            },
            Entry::Mem(b) => bytes_to_blob(b, "application/octet-stream").ok(),
        }
    })
}

pub fn bytes_to_blob(b: &[u8], mime: &str) -> Result<web_sys::Blob, wasm_bindgen::JsValue> {
    let arr = js_sys::Array::new();
    arr.push(&js_sys::Uint8Array::from(b));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime);
    web_sys::Blob::new_with_u8_array_sequence_and_options(&arr, &opts)
}

/// Fetches still running.
pub fn inflight() -> usize {
    FS.with(|fs| fs.borrow().inflight.len())
}

/// Fetches still running specifically for HTTP Range-backed remote files.
pub fn remote_inflight() -> usize {
    FS.with(|fs| {
        let fs = fs.borrow();
        fs.inflight.iter().filter(|(id, _)| matches!(fs.sources.get(id), Some(Backing::Remote { .. }))).count()
    })
}

/// Whether `path` is backed by a remote HTTP Range source (not already a local `Blob`).
pub fn is_remote(path: &str) -> bool {
    FS.with(|fs| {
        let fs = fs.borrow();
        match fs.entries.get(path) {
            Some(Entry::Blob { id, .. }) => matches!(fs.sources.get(id), Some(Backing::Remote { .. })),
            _ => false,
        }
    })
}

/// Total byte size of a registered virtual file, if present.
pub fn size_of(path: &str) -> Option<u64> {
    FS.with(|fs| match fs.borrow().entries.get(path)? {
        Entry::Blob { size, .. } => Some(*size),
        Entry::Mem(b) => Some(b.len() as u64),
    })
}

/// Wait until no fetch is running.
pub async fn idle() {
    while inflight() > 0 {
        sleep(4).await;
    }
}

/// Resolve after `ms` milliseconds.
pub async fn sleep(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(w) = web_sys::window() {
            let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(p).await;
}

/// Load `[a, b)` of a registered Blob or Remote stream into the chunk cache (import prewarm: container index).
pub async fn prefetch(path: &str, a: u64, b: u64) {
    let _ = prefetch_with_progress(path, a, b, || false, |_, _| {}).await;
}

/// Load `[a, b)` into the chunk cache while reporting `(cached_bytes, target_bytes)` progress.
/// Returns `Ok(true)` when completed, `Ok(false)` if cancelled, or `Err` if a chunk failed.
pub async fn prefetch_with_progress(path: &str, a: u64, b: u64, cancelled: impl Fn() -> bool, mut on_progress: impl FnMut(u64, u64)) -> Result<bool, String> {
    let Some((id, size)) = FS.with(|fs| match fs.borrow().entries.get(path) {
        Some(Entry::Blob { id, size }) => Some((*id, *size)),
        _ => None,
    }) else {
        return Ok(false);
    };
    let end = b.min(size);
    if a >= end {
        return Ok(true);
    }
    let (c0, c1) = (a / CHUNK, end.div_ceil(CHUNK));
    let total_bytes = end - a;
    let count_cached = || -> (u64, Option<String>) {
        FS.with(|fs| {
            let fs = fs.borrow();
            let mut bytes = 0u64;
            for c in c0..c1 {
                if let Some((err, _)) = fs.failed.get(&(id, c)) {
                    return (bytes, Some(err.clone()));
                }
                if fs.chunks.contains_key(&(id, c)) {
                    let lo = (c * CHUNK).max(a);
                    let hi = ((c + 1) * CHUNK).min(end);
                    bytes += hi.saturating_sub(lo);
                }
            }
            (bytes, None)
        })
    };
    let (initial, _) = count_cached();
    on_progress(initial, total_bytes);
    for c in c0..c1 {
        if cancelled() {
            return Ok(false);
        }
        request(id, c);
        while inflight() >= 6 {
            if cancelled() {
                return Ok(false);
            }
            let (done, err) = count_cached();
            if let Some(err) = err {
                return Err(err);
            }
            on_progress(done, total_bytes);
            sleep(25).await;
        }
    }
    while inflight() > 0 {
        if cancelled() {
            return Ok(false);
        }
        let (done, err) = count_cached();
        if let Some(err) = err {
            return Err(err);
        }
        on_progress(done, total_bytes);
        sleep(25).await;
    }
    let (done, err) = count_cached();
    if let Some(err) = err {
        return Err(err);
    }
    on_progress(done.min(total_bytes), total_bytes);
    Ok(true)
}

impl Fs {
    fn drop_source(&mut self, id: u32) {
        self.sources.remove(&id);
        self.chunks.retain(|(entry_id, _), _| *entry_id != id);
        self.failed.retain(|(entry_id, _), _| *entry_id != id);
    }

    fn recount(&mut self) {
        self.bytes = self.chunks.values().map(|(d, _)| d.len()).sum();
    }

    fn evict(&mut self) {
        if self.bytes <= CACHE_BUDGET {
            return;
        }
        let mut all: Vec<((u32, u64), u64, usize)> = self.chunks.iter().map(|(k, (d, t))| (*k, *t, d.len())).collect();
        all.sort_unstable_by_key(|x| x.1);
        for (k, _, n) in all {
            if self.bytes <= CACHE_BUDGET * 9 / 10 {
                break;
            }
            self.chunks.remove(&k);
            self.bytes -= n;
        }
    }
}

fn monotonic_ms() -> f64 {
    DOWNLOAD_CLOCK.with(|clock| clock.elapsed().as_secs_f64() * 1000.0)
}

fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn active_failure_for(failed: &mut HashMap<(u32, u64), (String, f64)>, id: u32, missing: &[u64], now_ms: f64) -> Option<String> {
    let mut expired = Vec::new();
    let mut active = None;
    for &c in missing {
        if let Some((err, at)) = failed.get(&(id, c)) {
            if now_ms - *at >= FAILED_RETRY_COOLDOWN_MS {
                expired.push((id, c));
            } else if active.is_none() {
                active = Some(err.clone());
            }
        }
    }
    for key in expired {
        failed.remove(&key);
    }
    active
}

async fn fetch_remote_chunk_once(window: &web_sys::Window, url: &str, a: u64, b: u64) -> Result<Vec<u8>, (wasm_bindgen::JsValue, bool)> {
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_mode(web_sys::RequestMode::SameOrigin);
    let request = web_sys::Request::new_with_str_and_init(url, &init).map_err(|e| (e, false))?;
    request.headers().set("Range", &format!("bytes={a}-{}", b - 1)).map_err(|e| (e, false))?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_request(&request)).await.map_err(|e| (e, true))?.dyn_into().map_err(|e| (e, true))?;
    let status = response.status();
    if status != 206 && !(status == 200 && a == 0) {
        return Err((wasm_bindgen::JsValue::from_str(&format!("{url}: HTTP {status}")), is_retryable_http_status(status)));
    }
    let buf = JsFuture::from(response.array_buffer().map_err(|e| (e, true))?).await.map_err(|e| (e, true))?;
    let mut data = js_sys::Uint8Array::new(&buf).to_vec();
    let expected = (b - a) as usize;
    if status == 200 && data.len() > expected {
        data.truncate(expected);
    }
    Ok(data)
}

async fn fetch_remote_chunk(url: &str, a: u64, b: u64) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    if a >= b {
        return Ok(Vec::new());
    }
    let window = web_sys::window().ok_or_else(|| wasm_bindgen::JsValue::from_str("no window"))?;
    for attempt in 0..=REMOTE_FETCH_RETRY_DELAYS_MS.len() {
        match fetch_remote_chunk_once(&window, url, a, b).await {
            Ok(data) => return Ok(data),
            Err((err, retryable)) => {
                if retryable && let Some(&delay_ms) = REMOTE_FETCH_RETRY_DELAYS_MS.get(attempt) {
                    sleep(delay_ms).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(wasm_bindgen::JsValue::from_str("remote chunk fetch exhausted retries"))
}

/// Start fetching chunk `c` of stream `id` unless it is cached or already on its way.
fn request(id: u32, c: u64) {
    let source = FS.with(|fs| {
        let mut fs = fs.borrow_mut();
        if fs.chunks.contains_key(&(id, c)) || fs.inflight.contains(&(id, c)) {
            return None;
        }
        let source = fs.sources.get(&id)?.clone();
        fs.failed.remove(&(id, c));
        fs.inflight.insert((id, c));
        Some(source)
    });
    let Some(source) = source else { return };
    wasm_bindgen_futures::spawn_local(async move {
        let r = match source {
            Backing::Blob(blob) => {
                let size = blob.size() as u64;
                let (a, b) = (c * CHUNK, ((c + 1) * CHUNK).min(size));
                match blob.slice_with_f64_and_f64(a as f64, b as f64) {
                    Ok(slice) => JsFuture::from(slice.array_buffer()).await.map(|buf| js_sys::Uint8Array::new(&buf).to_vec()),
                    Err(e) => Err(e),
                }
            }
            Backing::Remote { url, size } => {
                let (a, b) = (c * CHUNK, ((c + 1) * CHUNK).min(size));
                fetch_remote_chunk(&url, a, b).await
            }
        };
        let wake = FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            fs.inflight.remove(&(id, c));
            // a source replaced or dropped meanwhile: discard
            if fs.sources.contains_key(&id) {
                match r {
                    Ok(v) => {
                        fs.clock += 1;
                        let t = fs.clock;
                        fs.bytes += v.len();
                        fs.chunks.insert((id, c), (v.into(), t));
                        fs.evict();
                    }
                    Err(e) => {
                        fs.failed.insert((id, c), (format!("{e:?}"), monotonic_ms()));
                    }
                }
            }
            fs.on_data.clone()
        });
        if let Some(w) = wake {
            w();
        }
    });
}

/// Random-access reads of a registered Blob through the chunk cache.
pub struct BlobReader {
    id: u32,
    size: u64,
}

impl ByteReader for BlobReader {
    fn len(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|e| *e <= self.size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of file"))?;
        let (c0, c1) = (offset / CHUNK, (end - 1) / CHUNK);
        let last = (self.size.max(1) - 1) / CHUNK;
        let missing: Vec<u64> = FS.with(|fs| {
            let fs = fs.borrow();
            (c0..=c1).filter(|c| !fs.chunks.contains_key(&(self.id, *c))).collect()
        });
        let now_ms = monotonic_ms();
        if let Some(e) = FS.with(|fs| active_failure_for(&mut fs.borrow_mut().failed, self.id, &missing, now_ms)) {
            return Err(io::Error::other(format!("file read failed: {e}")));
        }
        if !missing.is_empty() {
            for c in missing.iter().copied().chain(c1 + 1..=(c1 + READ_AHEAD).min(last)) {
                request(self.id, c);
            }
            return Err(filmcraft_media::pending::would_block());
        }
        let complete = FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            fs.clock += 1;
            let t = fs.clock;
            let mut pos = 0usize;
            for c in c0..=c1 {
                // Present (checked above); evicted in between would be a bug, reported as an error.
                let Some((d, used)) = fs.chunks.get_mut(&(self.id, c)) else { return false };
                *used = t;
                let a = if c == c0 { (offset - c * CHUNK) as usize } else { 0 };
                let n = (d.len() - a).min(buf.len() - pos);
                buf[pos..pos + n].copy_from_slice(&d[a..a + n]);
                pos += n;
            }
            true
        });
        if !complete {
            return Err(filmcraft_media::pending::would_block());
        }
        // read-ahead for sequential access
        for c in c1 + 1..=(c1 + READ_AHEAD).min(last) {
            request(self.id, c);
        }
        Ok(())
    }
}

fn not_found(path: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{path}: not found (files from an earlier browser session must be imported again)"))
}

/// The engine's host services on the web.
pub struct WebServices;

impl WebServices {
    fn entry_reader(path: &str) -> io::Result<SharedReader> {
        FS.with(|fs| match fs.borrow().entries.get(path) {
            Some(Entry::Blob { id, size }) => Ok(Arc::new(BlobReader { id: *id, size: *size }) as SharedReader),
            Some(Entry::Mem(b)) => Ok(Arc::new(MemReader(b.clone())) as SharedReader),
            None => Err(not_found(path)),
        })
    }
}

impl Services for WebServices {
    fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
        let r = Self::entry_reader(path)?;
        if r.len() > WHOLE_FILE_MAX {
            return Err(io::Error::other(format!("{path}: too large to read whole in the browser")));
        }
        filmcraft_media::reader::read_range(&*r, 0, r.len() as usize)
    }

    fn read_file_bounded(&self, path: &str, max: u64) -> io::Result<Vec<u8>> {
        let r = Self::entry_reader(path)?;
        let len = r.len();
        if len > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{path}: {len} bytes is over the {max} byte limit")));
        }
        if len > WHOLE_FILE_MAX {
            return Err(io::Error::other(format!("{path}: too large to read whole in the browser")));
        }
        filmcraft_media::reader::read_range(&*r, 0, len as usize)
    }

    fn write_file(&self, path: &str, data: &[u8]) -> io::Result<()> {
        if let Some(rel) = path.strip_prefix("/opfs/") {
            crate::opfs::write(rel.to_string(), data.to_vec());
        }
        let hook = FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            fs.entries.insert(path.to_string(), Entry::Mem(Arc::from(data)));
            fs.on_write.clone()
        });
        if !path.starts_with("/opfs/")
            && let Some(h) = hook
        {
            h(path, data);
        }
        Ok(())
    }

    fn write_file_new(&self, path: &str, data: &[u8]) -> io::Result<()> {
        if path.starts_with("/opfs/") {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "exclusive OPFS writes are unavailable"));
        }
        let hook = FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            if fs.entries.contains_key(path) {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            fs.entries.insert(path.to_owned(), Entry::Mem(Arc::from(data)));
            Ok(fs.on_write.clone())
        })?;
        if let Some(h) = hook {
            h(path, data);
        }
        Ok(())
    }

    fn file_size(&self, path: &str) -> io::Result<u64> {
        Self::entry_reader(path).map(|r| r.len())
    }

    fn read_range(&self, path: &str, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        filmcraft_media::reader::read_range(&*Self::entry_reader(path)?, offset, len)
    }

    fn reader(&self, path: &str) -> Option<io::Result<SharedReader>> {
        Some(Self::entry_reader(path))
    }

    fn export_in_memory(&self) -> bool {
        true
    }

    /// The Media Browser lists the virtual file table: picked and dropped files under `/files`.
    fn list_entries(&self, dir: &str) -> Option<io::Result<Vec<filmcraft_engine::media_browser::DirEntry>>> {
        use filmcraft_engine::media_browser::DirEntry;
        let prefix = if dir.ends_with('/') { dir.to_string() } else { format!("{dir}/") };
        let out = FS.with(|fs| {
            let fs = fs.borrow();
            let mut dirs: Vec<String> = Vec::new();
            let mut files = Vec::new();
            for (path, e) in &fs.entries {
                let Some(rest) = path.strip_prefix(&prefix) else { continue };
                match rest.split_once('/') {
                    Some((d, _)) if !d.is_empty() => {
                        if !dirs.iter().any(|x| x == d) {
                            dirs.push(d.to_string());
                        }
                    }
                    Some(_) => {}
                    None => {
                        let size = match e {
                            Entry::Blob { size, .. } => *size,
                            Entry::Mem(b) => b.len() as u64,
                        };
                        files.push(DirEntry { name: rest.to_string(), is_dir: false, size: Some(size), modified: None });
                    }
                }
            }
            let mut v: Vec<DirEntry> = dirs.into_iter().map(|name| DirEntry { name, is_dir: true, ..Default::default() }).collect();
            v.extend(files);
            v
        });
        Some(Ok(out))
    }

    fn home_dir(&self) -> Option<String> {
        Some("/files".into())
    }
}

thread_local! {
    static DOWNLOAD_CLOCK: web_time::Instant = web_time::Instant::now();
}

/// Offer bytes as a browser download named `name`. Downloads are clicked at least
/// [`crate::download_pacing::GAP_MS`] apart: Chrome drops a burst of them (#378).
pub fn download(name: &str, data: &[u8]) -> Result<(), wasm_bindgen::JsValue> {
    let doc = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
    let blob = bytes_to_blob(data, "application/octet-stream")?;
    let url = web_sys::Url::create_object_url_with_blob(&blob)?;
    let a: web_sys::HtmlAnchorElement = doc.create_element("a")?.dyn_into()?;
    a.set_href(&url);
    a.set_download(file_name(name));
    a.style().set_property("display", "none")?;
    let now_ms = DOWNLOAD_CLOCK.with(|clock| clock.elapsed().as_secs_f64() * 1000.0);
    let delay = DOWNLOADS.with(|d| d.borrow_mut().reserve(now_ms));
    let name = name.to_owned();
    wasm_bindgen_futures::spawn_local(async move {
        if delay > 0.0 {
            sleep(delay as i32).await;
        }
        let clicked = match doc.body() {
            Some(body) => body.append_child(&a).map(|_| a.click()),
            None => Err("no body".into()),
        };
        a.remove();
        if let Err(e) = clicked {
            log::warn!("download {name}: {e:?}");
        }
        sleep(60_000).await;
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    Ok(())
}

#[cfg(test)]
mod exclusive_write_tests {
    use super::*;

    #[test]
    fn virtual_file_creation_is_exclusive_and_opfs_fails_closed() {
        let host = WebServices;
        let existing = "/files/collision-test.wav";
        let fresh = "/files/new-extraction-test.wav";
        FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            fs.on_write = None;
            fs.entries.insert(existing.into(), Entry::Mem(Arc::from(&b"original"[..])));
            fs.entries.remove(fresh);
        });
        assert_eq!(host.write_file_new(existing, b"replacement").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(host.read_file(existing).unwrap(), b"original");
        host.write_file_new(fresh, b"new").unwrap();
        assert_eq!(host.read_file(fresh).unwrap(), b"new");
        assert_eq!(host.write_file_new(fresh, b"again").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(host.write_file_new("/opfs/media/new.wav", b"new").unwrap_err().kind(), io::ErrorKind::Unsupported);
        FS.with(|fs| {
            let mut fs = fs.borrow_mut();
            fs.entries.remove(existing);
            fs.entries.remove(fresh);
        });
    }

    #[test]
    fn failed_remote_chunks_expire_after_cooldown_and_retry() {
        let mut failed = HashMap::new();
        failed.insert((7, 10), ("Failed to fetch".to_owned(), 1_000.0));
        // Inside cooldown: failure is reported so callers don't spin tightly.
        assert_eq!(active_failure_for(&mut failed, 7, &[10], 2_500.0).as_deref(), Some("Failed to fetch"));
        assert!(failed.contains_key(&(7, 10)));
        // Past cooldown (3s): stale failure is evicted so BlobReader re-fetches and self-heals.
        assert_eq!(active_failure_for(&mut failed, 7, &[10], 4_001.0), None);
        assert!(!failed.contains_key(&(7, 10)));
        // Transient statuses retry while 404/416 fail fast.
        assert!(is_retryable_http_status(502));
        assert!(is_retryable_http_status(503));
        assert!(!is_retryable_http_status(404));
        assert!(!is_retryable_http_status(416));
    }
}
