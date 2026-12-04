//! Persistent local browser cache (OPFS) for MAJI TV 720p editing proxies.
//!
//! Server originals remain authoritative in `files/` for AI search and final rendering,
//! while 720p editing proxies are mirrored silently into Origin Private File System (OPFS)
//! under `majitv-proxies/`. Once cached locally, `fs::upgrade_to_local_blob` swaps open
//! readers in place from HTTP Range to local OPFS disk with zero reload penalty.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};

use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::{fs, opfs};

const PROXY_DIR: &str = "majitv-proxies";
/// Maximum total disk space reserved for local OPFS 720p proxies (2 GiB).
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Largest single proxy eligible for automatic OPFS caching (1 GiB).
const MAX_SINGLE_PROXY_BYTES: u64 = 1024 * 1024 * 1024;
/// If OPFS storage fails (e.g. restricted private window), keep smaller proxies as in-memory Blobs.
const FALLBACK_MEM_BLOB_MAX: u64 = 128 * 1024 * 1024;

#[derive(Clone)]
struct PendingProxy {
    virtual_path: String,
    url: String,
    expected_bytes: u64,
    rel_path: String,
}

#[derive(Default)]
struct State {
    known: HashSet<String>,
    queue: VecDeque<PendingProxy>,
    worker_running: bool,
    in_flight: usize,
    cached_files: usize,
    cached_bytes: u64,
    hits: u64,
    downloads: u64,
    failures: u64,
}

thread_local! {
    static CACHE: RefCell<State> = RefCell::new(State::default());
}

fn cache_rel_path(virtual_path: &str) -> String {
    let trimmed = virtual_path.strip_prefix("/server-proxies/").unwrap_or(virtual_path);
    let safe: String = trimmed
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    format!("{PROXY_DIR}/{safe}")
}

/// Live counters for `filmcraft.info().proxyCache`.
pub fn stats() -> Value {
    CACHE.with(|c| {
        let c = c.borrow();
        json!({
            "available": opfs::available(),
            "cachedFiles": c.cached_files,
            "cachedBytes": c.cached_bytes,
            "inFlight": c.in_flight,
            "queued": c.queue.len(),
            "hits": c.hits,
            "downloads": c.downloads,
            "failures": c.failures,
        })
    })
}

/// Ensure a ready 720p proxy is backed by local OPFS disk cache:
/// - Immediately hits OPFS on reload if a matching-size copy already exists.
/// - Otherwise queues a serialized background download into OPFS and seamlessly upgrades
///   the registered virtual path in place once written.
pub fn ensure_cached(virtual_path: String, url: String, expected_bytes: u64) {
    if expected_bytes == 0 || expected_bytes > MAX_SINGLE_PROXY_BYTES || !opfs::available() {
        return;
    }
    let already_local = !fs::is_remote(&virtual_path) && fs::size_of(&virtual_path) == Some(expected_bytes);
    if already_local {
        return;
    }
    let should_start = CACHE.with(|c| c.borrow_mut().known.insert(virtual_path.clone()));
    if !should_start {
        return;
    }
    let rel_path = cache_rel_path(&virtual_path);
    spawn_local(async move {
        if let Some(file) = opfs::open_file(&rel_path).await {
            let size = file.size() as u64;
            if size == expected_bytes {
                fs::upgrade_to_local_blob(&virtual_path, file.into());
                CACHE.with(|c| {
                    let mut c = c.borrow_mut();
                    c.hits = c.hits.saturating_add(1);
                });
                refresh_inventory().await;
                crate::repaint();
                log::info!("OPFS proxy cache hit: {virtual_path} ({size} B)");
                return;
            }
            // Stale/partial entry of mismatched size: remove before re-downloading.
            opfs::remove(&rel_path).await;
        }
        enqueue_download(PendingProxy { virtual_path, url, expected_bytes, rel_path });
    });
}

fn enqueue_download(item: PendingProxy) {
    let start_worker = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.queue.push_back(item);
        !std::mem::replace(&mut c.worker_running, true)
    });
    if !start_worker {
        return;
    }
    spawn_local(async {
        loop {
            let next = CACHE.with(|c| {
                let mut c = c.borrow_mut();
                match c.queue.pop_front() {
                    Some(item) => {
                        c.in_flight = 1;
                        Some(item)
                    }
                    None => {
                        c.in_flight = 0;
                        c.worker_running = false;
                        None
                    }
                }
            });
            let Some(item) = next else { break };
            if let Err(err) = download_and_store(&item).await {
                log::warn!("OPFS proxy cache failed for {}: {err}", item.virtual_path);
                CACHE.with(|c| {
                    let mut c = c.borrow_mut();
                    c.failures = c.failures.saturating_add(1);
                    c.known.remove(&item.virtual_path);
                });
            }
        }
        refresh_inventory().await;
    });
}

async fn download_and_store(item: &PendingProxy) -> Result<(), String> {
    let window = web_sys::window().ok_or_else(|| "no window".to_owned())?;
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_mode(web_sys::RequestMode::SameOrigin);
    let request = web_sys::Request::new_with_str_and_init(&item.url, &init).map_err(|e| format!("{e:?}"))?;
    let response: web_sys::Response =
        JsFuture::from(window.fetch_with_request(&request)).await.map_err(|e| format!("{e:?}"))?.dyn_into().map_err(|e| format!("{e:?}"))?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    let blob: web_sys::Blob =
        JsFuture::from(response.blob().map_err(|e| format!("{e:?}"))?).await.map_err(|e| format!("{e:?}"))?.dyn_into().map_err(|e| format!("{e:?}"))?;
    let got_size = blob.size() as u64;
    if got_size != item.expected_bytes {
        return Err(format!("size mismatch (expected {}, got {got_size})", item.expected_bytes));
    }

    evict_if_needed(item.expected_bytes).await;
    match opfs::store_blob(&item.rel_path, &blob).await {
        Ok(()) => {
            if let Some(file) = opfs::open_file(&item.rel_path).await
                && file.size() as u64 == item.expected_bytes
            {
                fs::upgrade_to_local_blob(&item.virtual_path, file.into());
                CACHE.with(|c| {
                    let mut c = c.borrow_mut();
                    c.downloads = c.downloads.saturating_add(1);
                });
                crate::repaint();
                log::info!("OPFS proxy cached locally: {} ({got_size} B)", item.virtual_path);
                return Ok(());
            }
            opfs::remove(&item.rel_path).await;
            Err("OPFS verification readback mismatch".into())
        }
        Err(err) => {
            if got_size <= FALLBACK_MEM_BLOB_MAX {
                fs::upgrade_to_local_blob(&item.virtual_path, blob);
                crate::repaint();
            }
            Err(format!("OPFS write failed: {err:?}"))
        }
    }
}

async fn evict_if_needed(incoming_bytes: u64) {
    let mut entries: Vec<(String, u64, f64)> =
        opfs::files_in(PROXY_DIR).await.into_iter().map(|(name, file)| (name, file.size() as u64, file.last_modified())).collect();
    let mut total: u64 = entries.iter().map(|(_, s, _)| *s).sum();
    if total.saturating_add(incoming_bytes) <= MAX_CACHE_BYTES {
        return;
    }
    entries.sort_by(|a, b| a.2.total_cmp(&b.2));
    for (name, size, _) in entries {
        if total.saturating_add(incoming_bytes) <= MAX_CACHE_BYTES {
            break;
        }
        opfs::remove(&format!("{PROXY_DIR}/{name}")).await;
        total = total.saturating_sub(size);
    }
}

async fn refresh_inventory() {
    let files = opfs::files_in(PROXY_DIR).await;
    let count = files.len();
    let bytes: u64 = files.iter().map(|(_, f)| f.size() as u64).sum();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.cached_files = count;
        c.cached_bytes = bytes;
    });
}
