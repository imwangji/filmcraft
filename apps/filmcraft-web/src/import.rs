//! Getting files in and out: pickers (File System Access API where available, else
//! `<input type=file>`), drag-and-drop, imports, project open/save.
//!
//! An import registers each `File` in [`crate::fs`] (no copy), prefetches the container index
//! (an MP4's `moov`, a small Matroska file whole, the head and tail of a large one), then runs
//! the engine's `file.import`. A read that has to wait for the browser makes the import retry
//! once the bytes are there, so imports never block the UI thread.

use std::cell::RefCell;
use std::rc::Rc;

use filmcraft_engine::Services;
use filmcraft_ui_egui::{FilmcraftApp, RelinkHint};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::fs;

/// Run `f` on the UI thread (next frame) and wait for its result.
pub async fn on_ui<T: 'static>(f: impl FnOnce(&mut crate::WebApp, &egui::Context) -> T + 'static) -> T {
    let slot: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));
    let s = slot.clone();
    crate::post(move |w, c| *s.borrow_mut() = Some(f(w, c)));
    loop {
        if let Some(v) = slot.borrow_mut().take() {
            return v;
        }
        fs::sleep(5).await;
    }
}

fn be32(b: &[u8]) -> u64 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64
}

/// Load what opening the file will read first: the container index.
pub(crate) async fn prewarm(path: &str, size: u64) {
    let head_len = size.min(64 << 10);
    fs::prefetch(path, 0, head_len).await;
    let Ok(head) = fs::WebServices.read_range(path, 0, head_len as usize) else { return };
    if filmcraft_codecs::mp4::sniff(&head) {
        // walk the top-level boxes to the `moov`
        let mut off = 0u64;
        for _ in 0..256 {
            if off + 8 > size {
                break;
            }
            fs::prefetch(path, off, off + 16).await;
            let Ok(h) = fs::WebServices.read_range(path, off, 16) else { break };
            if h.len() < 8 {
                break;
            }
            let len = match be32(&h) {
                1 if h.len() >= 16 => (be32(&h[8..]) << 32) | be32(&h[12..]),
                0 => size - off,
                n => n,
            };
            if &h[4..8] == b"moov" {
                fs::prefetch(path, off, off + len).await;
                break;
            }
            if len < 8 {
                break;
            }
            off += len;
        }
    } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        // Matroska: opening scans every cluster header
        if size <= 192 << 20 {
            fs::prefetch(path, 0, size).await;
        } else {
            fs::prefetch(path, 0, 8 << 20).await;
            fs::prefetch(path, size.saturating_sub(8 << 20), size).await;
        }
    } else if size <= 256 << 20 {
        // stills, WAV, compressed audio, captions: decoded/parsed whole
        fs::prefetch(path, 0, size).await;
    }
}

/// `file.import` one path, retried while its bytes are loading.
async fn import_path(path: String, bin: u64) -> Result<Value, String> {
    for _ in 0..2000 {
        let p = path.clone();
        let (r, pending) = on_ui(move |w, _| {
            let _ = filmcraft_media::pending::take();
            let r = w.app.session.execute("file.import", json!({"paths": [p], "bin": bin})).map_err(|e| e.to_string());
            (r, filmcraft_media::pending::take())
        })
        .await;
        let failed = match &r {
            Ok(v) => v.get("errors").and_then(Value::as_array).is_some_and(|e| !e.is_empty()),
            Err(_) => true,
        };
        if failed && pending {
            fs::idle().await;
            continue;
        }
        return r;
    }
    Err(format!("{path}: timed out loading the file"))
}

/// Find or create nested bins matching `dirs` under `base_bin`, expanding each created/reused bin.
fn ensure_bin_path(app: &mut FilmcraftApp, base_bin: u64, dirs: &[String]) -> u64 {
    let mut current = filmcraft_engine::project::BinId(base_bin);
    for dir_name in dirs {
        let trimmed = dir_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let existing = app.session.project.root.find_bin(current).and_then(|bin| {
            bin.children.iter().find_map(|entry| match entry {
                filmcraft_engine::project::BinEntry::Bin(child) if child.name == trimmed => Some(child.id),
                _ => None,
            })
        });
        if let Some(found) = existing {
            if !app.ui.expanded_bins.contains(&found.0) {
                app.ui.expanded_bins.push(found.0);
            }
            current = found;
            continue;
        }
        let parent_param = (current != app.session.project.root.id).then_some(current.0);
        match app.session.execute("file.newBin", json!({"name": trimmed, "parent": parent_param})) {
            Ok(v) => {
                if let Some(id) = v.get("bin").and_then(Value::as_u64) {
                    if !app.ui.expanded_bins.contains(&id) {
                        app.ui.expanded_bins.push(id);
                    }
                    current = filmcraft_engine::project::BinId(id);
                }
            }
            Err(e) => {
                log::warn!("create bin {trimmed}: {e}");
                break;
            }
        }
    }
    current.0
}

/// Import browser files (no copies): returns `{items, errors, paths}`.
///
/// Delegates to [`import_entries`] so single files, multi-file picks, folder picks, and folder
/// drag-and-drop all share one identical blocking pipeline.
pub async fn import_files(files: Vec<web_sys::File>) -> Value {
    let entries = files.into_iter().map(|f| crate::folder_import::FolderEntry { dirs: Vec::new(), name: f.name(), payload: f }).collect();
    import_entries(entries).await
}

/// Register an already-staged server media file (and optional 720p proxy), import it into the
/// requested nested project bin (reusing an existing project item if already imported), and
/// trigger an immediate server project autosave.
pub async fn import_server_media_into_bin(req: filmcraft_ui_egui::ServerMediaImport) -> Result<u64, String> {
    if req.virtual_path.is_empty() || req.file_url.is_empty() || req.bytes == 0 {
        return Err("服务端媒体信息不完整，无法导入工程。".to_owned());
    }
    fs::register_remote(&req.virtual_path, req.file_url.clone(), req.bytes);

    let vpath_check = req.virtual_path.clone();
    let existing = on_ui(move |w, _| {
        w.app.session.project.items.values().find_map(|item| match &item.kind {
            filmcraft_engine::project::ItemKind::Media(clip) => match &clip.media {
                filmcraft_engine::project::MediaRef::File { path } if path == &vpath_check => Some(item.id.0),
                _ => None,
            },
            _ => None,
        })
    })
    .await;

    let item_id = if let Some(id) = existing {
        id
    } else {
        prewarm(&req.virtual_path, req.bytes).await;
        let bin_dirs = req.bin_path.clone();
        let target_bin = on_ui(move |w, _| {
            let root = w.app.session.project.root.id.0;
            ensure_bin_path(&mut w.app, root, &bin_dirs)
        })
        .await;
        let primary_res = import_path(req.virtual_path.clone(), target_bin).await;
        let primary_id =
            primary_res.as_ref().ok().and_then(|res| res.get("items").and_then(Value::as_array).and_then(|arr| arr.first()).and_then(Value::as_u64));
        if let Some(id) = primary_id {
            id
        } else if let (Some(p_path), Some(p_url)) = (req.proxy_path.clone().filter(|s| !s.is_empty()), req.proxy_url.clone().filter(|s| !s.is_empty()))
            && req.proxy_bytes > 0
        {
            // Fallback for legacy un-remuxed large MKV files: import the ready H.264+AAC 720p MP4 proxy cleanly
            fs::register_remote(&p_path, p_url.clone(), req.proxy_bytes);
            crate::proxy_cache::ensure_cached(p_path.clone(), p_url, req.proxy_bytes);
            prewarm(&p_path, req.proxy_bytes).await;
            let fallback_res = import_path(p_path, target_bin).await?;
            fallback_res.get("items").and_then(Value::as_array).and_then(|arr| arr.first()).and_then(Value::as_u64).ok_or_else(|| {
                fallback_res
                    .get("errors")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| "导入媒体到工程失败。".to_owned())
            })?
        } else {
            let res = primary_res?;
            res.get("items").and_then(Value::as_array).and_then(|arr| arr.first()).and_then(Value::as_u64).ok_or_else(|| {
                res.get("errors")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| "导入媒体到工程失败。".to_owned())
            })?
        }
    };

    if let (Some(p_path), Some(p_url)) = (req.proxy_path.filter(|s| !s.is_empty()), req.proxy_url.filter(|s| !s.is_empty()))
        && req.proxy_bytes > 0
    {
        fs::register_remote(&p_path, p_url.clone(), req.proxy_bytes);
        crate::proxy_cache::ensure_cached(p_path.clone(), p_url, req.proxy_bytes);
        prewarm(&p_path, req.proxy_bytes).await;
        let _ = crate::server_storage::attach_proxy_to_item(item_id, &p_path).await;
    }

    crate::server_storage::request_immediate_save();
    Ok(item_id)
}

/// Import browser files with optional relative folder hierarchies (`dirs` -> nested project bins).
///
/// In MAJI TV server-storage mode, every entry point (double-clicking the Media Bin, Upload Media
/// page, File -> Import / Import Folder, or window drag-and-drop) runs through this exact blocking
/// sequence:
///   1. Queue all files up front so the full-screen blocking modal covers the entire batch.
///   2. Upload each file to the server with real-time byte progress.
///   3. Await 720p smooth-editing proxy optimization to finish BEFORE importing into the bin.
///   4. Create/reuse matching folder bins, import the item, bind its `ItemId` to the upload task
///      (for deletion sync), attach the 720p proxy, and flush the updated `.fcproj` back to server.
pub async fn import_entries(entries: Vec<crate::folder_import::FolderEntry<web_sys::File>>) -> Value {
    // Capture once per batch: navigation while prewarming must not redirect pending imports.
    let base_bin = on_ui(|w, _| w.app.import_bin().0).await;
    let mut items = Vec::new();
    let mut errors = Vec::new();
    let mut paths = Vec::new();
    let server_mode = crate::server_storage::enabled();
    let queued_ids: Vec<Option<u64>> = if server_mode {
        let meta: Vec<(String, u64)> = entries
            .iter()
            .map(|e| {
                let display = if e.dirs.is_empty() { e.name.clone() } else { format!("{}/{}", e.dirs.join("/"), e.name) };
                (display, e.payload.size().max(0.0) as u64)
            })
            .collect();
        crate::server_storage::queue_upload_tasks(&meta).await.into_iter().map(Some).collect()
    } else {
        vec![None; entries.len()]
    };

    for (entry, queued_id) in entries.into_iter().zip(queued_ids) {
        let f = entry.payload;
        let name = entry.name;
        let dirs = entry.dirs;
        let size = f.size().max(0.0) as u64;
        let (uploaded, path, ready_proxy_path) = if let Some(upload_id) = queued_id {
            match crate::server_storage::upload_media_file_for_task(upload_id, &f).await {
                Ok(info) => {
                    let server_path = info.path.clone();
                    let proxy_status = info.proxy.get("status").and_then(Value::as_str).unwrap_or("skipped");
                    let ready_proxy = if matches!(proxy_status, "queued" | "running" | "ready") {
                        crate::server_storage::wait_for_server_proxy(Some(upload_id), &info.file_id, &name, info.proxy.clone()).await
                    } else {
                        None
                    };
                    crate::server_storage::set_upload_stage(upload_id, filmcraft_ui_egui::server_projects::UploadStage::Importing);
                    (Some(info), server_path, ready_proxy)
                }
                Err(error) => {
                    errors.push(json!(error));
                    continue;
                }
            }
        } else {
            (None, fs::register_blob(&name, f.clone().into()), None)
        };
        prewarm(&path, size).await;
        let target_bin = if dirs.is_empty() { base_bin } else { on_ui(move |w, _| ensure_bin_path(&mut w.app, base_bin, &dirs)).await };
        match import_path(path.clone(), target_bin).await {
            Ok(v) => {
                let file_errors = v.get("errors").and_then(Value::as_array).cloned().unwrap_or_default();
                let imported_items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
                let first_item_id = imported_items.first().and_then(Value::as_u64);
                items.extend(imported_items);
                if let Some(info) = uploaded {
                    if file_errors.is_empty() {
                        crate::server_storage::bind_upload_item(info.upload_id, first_item_id, Some(info.path.clone()));
                        if let (Some(item_id), Some(proxy_path)) = (first_item_id, ready_proxy_path)
                            && let Err(err) = crate::server_storage::attach_proxy_to_item(item_id, &proxy_path).await
                        {
                            log::warn!("attach 720p proxy {proxy_path} to item {item_id}: {err}");
                        }
                        crate::server_storage::request_immediate_save();
                        crate::server_storage::finish_upload_task(info.upload_id, &name, Ok(()));
                    } else {
                        let msg = file_errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
                        crate::server_storage::finish_upload_task(info.upload_id, &name, Err(msg));
                    }
                }
                errors.extend(file_errors);
                crate::recovery::keep_media(&path, &f);
            }
            Err(e) => {
                if let Some(info) = uploaded {
                    crate::server_storage::finish_upload_task(info.upload_id, &name, Err(e.clone()));
                }
                errors.push(json!(e));
            }
        }
        paths.push(json!(path));
    }
    if !errors.is_empty() {
        let msg = errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
        crate::post(move |w, _| w.app.status(msg));
    }
    json!({"items": items, "errors": errors, "paths": paths})
}

/// Open a `.fcproj` file picked or dropped by the user.
pub async fn open_project_file(file: web_sys::File) -> Result<Value, String> {
    let buf = JsFuture::from(file.array_buffer()).await.map_err(|e| format!("{e:?}"))?;
    open_project_bytes(format!("/projects/{}", file.name()), js_sys::Uint8Array::new(&buf).to_vec()).await
}

/// Open a `.fcproj` handed over as bytes (a host's `filmcraft:open`) at a virtual `/projects/`
/// path, like a picked or dropped project: into the file table, then `file.open`.
pub async fn open_project_bytes(path: String, bytes: Vec<u8>) -> Result<Value, String> {
    fs::put(&path, bytes);
    on_ui(move |w, _| w.app.session.execute("file.open", json!({ "path": path })).map_err(|e| e.to_string())).await
}

/// Import a file handed over by a host (`filmcraft:open`): registered like a dropped file (a
/// `Blob` under `/files`, never copied whole), the container index prefetched, then
/// `file.import`. Media from the host is not kept for crash recovery: host sessions don't
/// recover.
pub async fn import_blob(name: String, blob: web_sys::Blob) {
    let bin = on_ui(|w, _| w.app.import_bin().0).await;
    let size = blob.size() as u64;
    let path = fs::register_blob(&name, blob);
    prewarm(&path, size).await;
    match import_path(path, bin).await {
        Ok(v) => {
            if let Some(errors) = v.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
                let msg = errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
                crate::post(move |w, _| w.app.status(msg));
            }
        }
        Err(e) => crate::post(move |w, _| w.app.status(e)),
    }
}

/// Handle files from a picker or a drop: projects open, everything else is imported.
pub fn take_files(files: Vec<web_sys::File>) {
    wasm_bindgen_futures::spawn_local(async move {
        let (projects, media): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.name().to_ascii_lowercase().ends_with(".fcproj"));
        for p in projects {
            let outcome = if crate::server_storage::enabled() {
                crate::server_storage::upload_project_file(p).await.map(|_| Value::Null)
            } else {
                open_project_file(p).await
            };
            if let Err(e) = outcome {
                crate::post(move |w, _| w.app.status(e));
            }
        }
        if !media.is_empty() && !on_ui(|w, _| w.app.awaiting_project() || w.app.server_projects.blocks_editing()).await {
            import_files(media).await;
        }
    });
}

/// Files a picker returned: imported, or with a relink hint, the first one is registered under
/// `/files/<name>` and the hint's command runs on it (#111).
fn picked(files: Vec<web_sys::File>, relink: Option<RelinkHint>) {
    let Some(hint) = relink else { return take_files(files) };
    let Some(f) = files.into_iter().next() else { return };
    wasm_bindgen_futures::spawn_local(async move {
        let path = if crate::server_storage::enabled() {
            match crate::server_storage::upload_media_file(&f).await {
                Ok(server_path) => server_path,
                Err(error) => {
                    crate::post(move |w, _| w.app.status(error));
                    return;
                }
            }
        } else {
            let p = fs::register_blob(&f.name(), f.clone().into());
            crate::recovery::keep_media(&p, &f);
            p
        };
        let mut params = hint.params;
        if !params.is_object() {
            params = json!({});
        }
        params["path"] = json!(path);
        let command = hint.command;
        let outcome = on_ui(move |w, _| w.app.session.execute(&command, params).map_err(|e| e.to_string())).await;
        crate::post(move |w, _| match outcome {
            Ok(v) => {
                if let Some(n) = v.get("relinked").and_then(Value::as_array).map(Vec::len) {
                    w.app.status(format!("Linked {n} clip(s)"));
                }
            }
            Err(e) => w.app.status(e),
        });
    });
}

fn has_fsa_picker() -> bool {
    web_sys::window().is_some_and(|w| js_sys::Reflect::has(&w, &"showOpenFilePicker".into()).unwrap_or(false))
}

/// Let the user pick files: `showOpenFilePicker` when available, else a file input.
pub fn pick(exts: &[&str], multiple: bool) {
    pick_then(exts, multiple, None);
}

/// [`pick`], handing the files to [`picked`]: a cancelled picker leaves nothing pending.
fn pick_then(exts: &[&str], multiple: bool, relink: Option<RelinkHint>) {
    let accept: Vec<String> = exts.iter().map(|e| format!(".{e}")).collect();
    if has_fsa_picker() {
        let opts = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&opts, &"multiple".into(), &multiple.into());
        wasm_bindgen_futures::spawn_local(async move {
            let Some(w) = web_sys::window() else { return };
            let Ok(f) = js_sys::Reflect::get(&w, &"showOpenFilePicker".into()).and_then(|f| f.dyn_into::<js_sys::Function>()) else { return };
            let Ok(p) = f.call1(&w, &opts).and_then(|p| p.dyn_into::<js_sys::Promise>()) else { return };
            // rejected when the user cancels
            let Ok(handles) = JsFuture::from(p).await else { return };
            let mut files = Vec::new();
            for h in js_sys::Array::from(&handles).iter() {
                if let Ok(h) = h.dyn_into::<web_sys::FileSystemFileHandle>()
                    && let Ok(f) = JsFuture::from(h.get_file()).await
                    && let Ok(f) = f.dyn_into::<web_sys::File>()
                {
                    files.push(f);
                }
            }
            picked(files, relink);
        });
        return;
    }
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
    let Ok(input) = doc.create_element("input").and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().map_err(Into::into)) else { return };
    input.set_type("file");
    input.set_multiple(multiple);
    input.set_accept(&accept.join(","));
    let inp = input.clone();
    let on_change = Closure::<dyn FnMut()>::new(move || {
        if let Some(list) = inp.files() {
            picked((0..list.length()).filter_map(|i| list.get(i)).collect(), relink.clone());
        }
    });
    input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
    on_change.forget();
    input.click();
}

fn has_fsa_dir_picker() -> bool {
    web_sys::window().is_some_and(|w| js_sys::Reflect::has(&w, &"showDirectoryPicker".into()).unwrap_or(false))
}

fn take_folder_entries(raw: Vec<crate::folder_import::FolderEntry<web_sys::File>>) {
    wasm_bindgen_futures::spawn_local(async move {
        if on_ui(|w, _| w.app.awaiting_project() || w.app.server_projects.blocks_editing()).await {
            return;
        }
        let filtered = crate::folder_import::filter_and_sort_entries(raw);
        if filtered.is_empty() {
            let msg = filmcraft_ui_egui::i18n::current().tr("No importable media files were found in the selected folder.").to_owned();
            crate::post(move |w, _| w.app.status(msg));
            return;
        }
        import_entries(filtered).await;
    });
}

async fn walk_fsa_directory(root: web_sys::FileSystemDirectoryHandle) -> Vec<crate::folder_import::FolderEntry<web_sys::File>> {
    let mut collected = Vec::new();
    let root_name = root.name();
    let mut stack: Vec<(Vec<String>, web_sys::FileSystemDirectoryHandle)> = vec![(if root_name.is_empty() { Vec::new() } else { vec![root_name] }, root)];

    while let Some((dirs, dir)) = stack.pop() {
        if dirs.len() > 16 {
            continue;
        }
        let it = dir.values();
        while let Ok(next) = it.next() {
            let Ok(r) = JsFuture::from(next).await else { break };
            let r: js_sys::IteratorNext = r.unchecked_into();
            if r.done() {
                break;
            }
            let Ok(handle) = r.value().dyn_into::<web_sys::FileSystemHandle>() else { continue };
            let name = handle.name();
            if crate::folder_import::is_ignored_segment(&name) {
                continue;
            }
            match handle.kind() {
                web_sys::FileSystemHandleKind::Directory => {
                    if let Ok(sub) = handle.dyn_into::<web_sys::FileSystemDirectoryHandle>() {
                        let mut next_dirs = dirs.clone();
                        next_dirs.push(name);
                        stack.push((next_dirs, sub));
                    }
                }
                web_sys::FileSystemHandleKind::File => {
                    if !crate::folder_import::is_importable_folder_file(&name) {
                        continue;
                    }
                    if let Ok(fh) = handle.dyn_into::<web_sys::FileSystemFileHandle>()
                        && let Ok(f) = JsFuture::from(fh.get_file()).await
                        && let Ok(f) = f.dyn_into::<web_sys::File>()
                    {
                        collected.push(crate::folder_import::FolderEntry { dirs: dirs.clone(), name, payload: f });
                    }
                }
                _ => {}
            }
        }
    }
    collected
}

/// Let the user pick an entire folder: `showDirectoryPicker` when available, else `<input webkitdirectory>`.
pub fn pick_folder() {
    if has_fsa_dir_picker() {
        let opts = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&opts, &"mode".into(), &"read".into());
        wasm_bindgen_futures::spawn_local(async move {
            if on_ui(|w, _| w.app.awaiting_project() || w.app.server_projects.blocks_editing()).await {
                return;
            }
            let Some(w) = web_sys::window() else { return };
            let Ok(f) = js_sys::Reflect::get(&w, &"showDirectoryPicker".into()).and_then(|f| f.dyn_into::<js_sys::Function>()) else { return };
            let Ok(p) = f.call1(&w, &opts).and_then(|p| p.dyn_into::<js_sys::Promise>()) else { return };
            let Ok(handle) = JsFuture::from(p).await else { return };
            let Ok(dir) = handle.dyn_into::<web_sys::FileSystemDirectoryHandle>() else { return };
            let entries = walk_fsa_directory(dir).await;
            take_folder_entries(entries);
        });
        return;
    }
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
    let Ok(input) = doc.create_element("input").and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().map_err(Into::into)) else { return };
    input.set_type("file");
    input.set_multiple(true);
    let _ = input.set_attribute("webkitdirectory", "");
    let _ = input.set_attribute("directory", "");
    let inp = input.clone();
    let on_change = Closure::<dyn FnMut()>::new(move || {
        let Some(list) = inp.files() else { return };
        let mut entries = Vec::new();
        for i in 0..list.length() {
            let Some(f) = list.get(i) else { continue };
            let rel = js_sys::Reflect::get(&f, &"webkitRelativePath".into()).ok().and_then(|v| v.as_string()).unwrap_or_default();
            let dirs = crate::folder_import::parse_webkit_relative_dirs(&rel);
            let name = f.name();
            entries.push(crate::folder_import::FolderEntry { dirs, name, payload: f });
        }
        take_folder_entries(entries);
    });
    input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
    on_change.forget();
    input.click();
}

async fn entry_to_file(entry: &JsValue) -> Option<web_sys::File> {
    let file_fn: js_sys::Function = js_sys::Reflect::get(entry, &"file".into()).ok()?.dyn_into().ok()?;
    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let _ = file_fn.call2(entry, &resolve, &reject);
    });
    JsFuture::from(promise).await.ok()?.dyn_into::<web_sys::File>().ok()
}

async fn read_directory_entry_children(dir_entry: &JsValue) -> Vec<JsValue> {
    let Ok(create_reader) = js_sys::Reflect::get(dir_entry, &"createReader".into()).and_then(|f| f.dyn_into::<js_sys::Function>()) else {
        return Vec::new();
    };
    let Ok(reader) = create_reader.call0(dir_entry) else { return Vec::new() };
    let Ok(read_entries) = js_sys::Reflect::get(&reader, &"readEntries".into()).and_then(|f| f.dyn_into::<js_sys::Function>()) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    // Chrome returns at most 100 entries per `readEntries` call; loop until an empty batch.
    for _ in 0..1024 {
        let promise = js_sys::Promise::new(&mut |resolve, reject| {
            let _ = read_entries.call2(&reader, &resolve, &reject);
        });
        let Ok(batch) = JsFuture::from(promise).await else { break };
        let arr = js_sys::Array::from(&batch);
        if arr.length() == 0 {
            break;
        }
        for item in arr.iter() {
            all.push(item);
        }
    }
    all
}

async fn collect_dropped_entries(roots: Vec<JsValue>) -> (Vec<web_sys::File>, Vec<crate::folder_import::FolderEntry<web_sys::File>>, bool) {
    let mut project_files = Vec::new();
    let mut media_entries = Vec::new();
    let mut saw_directory = false;
    let mut stack: Vec<(Vec<String>, JsValue)> = roots.into_iter().map(|e| (Vec::new(), e)).collect();

    while let Some((dirs, entry)) = stack.pop() {
        if dirs.len() > 16 {
            continue;
        }
        let is_dir = js_sys::Reflect::get(&entry, &"isDirectory".into()).ok().and_then(|v| v.as_bool()).unwrap_or(false);
        let is_file = js_sys::Reflect::get(&entry, &"isFile".into()).ok().and_then(|v| v.as_bool()).unwrap_or(false);
        let name = js_sys::Reflect::get(&entry, &"name".into()).ok().and_then(|v| v.as_string()).unwrap_or_default();
        if crate::folder_import::is_ignored_segment(&name) {
            continue;
        }
        if is_dir {
            saw_directory = true;
            let mut next_dirs = dirs.clone();
            next_dirs.push(name);
            for child in read_directory_entry_children(&entry).await {
                stack.push((next_dirs.clone(), child));
            }
        } else if is_file && let Some(file) = entry_to_file(&entry).await {
            if dirs.is_empty() && file.name().to_ascii_lowercase().ends_with(".fcproj") {
                project_files.push(file);
            } else {
                let fname = file.name();
                media_entries.push(crate::folder_import::FolderEntry { dirs, name: fname, payload: file });
            }
        }
    }
    (project_files, media_entries, saw_directory)
}

/// Drop files or folders anywhere on the page to import them (or open a `.fcproj`).
pub fn install_drop_handlers() -> Result<(), JsValue> {
    let w = web_sys::window().ok_or("no window")?;
    let over = Closure::<dyn FnMut(web_sys::DragEvent)>::new(|e: web_sys::DragEvent| e.prevent_default());
    w.add_event_listener_with_callback_and_bool("dragover", over.as_ref().unchecked_ref(), true)?;
    over.forget();
    let drop = Closure::<dyn FnMut(web_sys::DragEvent)>::new(|e: web_sys::DragEvent| {
        e.prevent_default();
        e.stop_propagation();
        let Some(dt) = e.data_transfer() else { return };
        // Must read `DataTransferItem.webkitGetAsEntry()` synchronously inside the drop handler.
        let mut root_entries = Vec::new();
        if let Ok(items) = js_sys::Reflect::get(&dt, &"items".into())
            && !items.is_undefined()
            && !items.is_null()
        {
            let len = js_sys::Reflect::get(&items, &"length".into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as u32;
            for i in 0..len {
                if let Ok(item) = js_sys::Reflect::get(&items, &JsValue::from(i))
                    && let Ok(get_entry) = js_sys::Reflect::get(&item, &"webkitGetAsEntry".into()).and_then(|f| f.dyn_into::<js_sys::Function>())
                    && let Ok(entry) = get_entry.call0(&item)
                    && !entry.is_null()
                    && !entry.is_undefined()
                {
                    root_entries.push(entry);
                }
            }
        }
        if !root_entries.is_empty() {
            wasm_bindgen_futures::spawn_local(async move {
                let (projects, media, saw_directory) = collect_dropped_entries(root_entries).await;
                for p in projects {
                    let outcome = if crate::server_storage::enabled() {
                        crate::server_storage::upload_project_file(p).await.map(|_| Value::Null)
                    } else {
                        open_project_file(p).await
                    };
                    if let Err(err) = outcome {
                        crate::post(move |w, _| w.app.status(err));
                    }
                }
                if on_ui(|w, _| w.app.awaiting_project() || w.app.server_projects.blocks_editing()).await {
                    return;
                }
                if saw_directory {
                    let filtered = crate::folder_import::filter_and_sort_entries(media);
                    if filtered.is_empty() {
                        let msg = filmcraft_ui_egui::i18n::current().tr("No importable media files were found in the selected folder.").to_owned();
                        crate::post(move |w, _| w.app.status(msg));
                    } else {
                        import_entries(filtered).await;
                    }
                } else if !media.is_empty() {
                    import_entries(media).await;
                }
            });
            return;
        }
        if let Some(list) = dt.files() {
            take_files((0..list.length()).filter_map(|i| list.get(i)).collect());
        }
    });
    w.add_event_listener_with_callback_and_bool("drop", drop.as_ref().unchecked_ref(), true)?;
    drop.forget();
    Ok(())
}

/// Wire the UI's file dialogs to the browser.
pub fn install_hooks(app: &mut FilmcraftApp) {
    // Pickers are asynchronous: the dialog hook starts the picker and returns nothing; the files
    // are imported when the user has chosen them.
    app.hooks.pick_files = Some(Box::new(|exts: &[&str]| {
        pick(exts, true);
        Vec::new()
    }));
    app.hooks.pick_import_folder = Some(Box::new(pick_folder));
    app.hooks.pick_open_project = Some(Box::new(|| {
        pick(&["fcproj"], false);
        None
    }));
    // Saving writes the file in memory and offers it as a download (`fs::WebServices`).
    app.hooks.pick_save = Some(Box::new(|name: &str| Some(format!("/projects/{name}"))));
    app.hooks.pick_save_as = Some(Box::new(|_filter: &str, _exts: &[&str], name: &str| {
        let file = std::path::Path::new(name).file_name().map_or(name.into(), std::ffi::OsStr::to_string_lossy);
        Some(format!("/exports/{file}"))
    }));
    // Link Media ▸ Locate…, Attach Proxies, Reconnect Full Resolution: the picker is async, so the
    // hint's command runs once the user has chosen (#111).
    app.hooks.pick_file_for_relink = Some(Box::new(|exts: &[&str], hint: Option<RelinkHint>| {
        if hint.is_some() {
            pick_then(exts, false, hint);
        }
        None
    }));
}
