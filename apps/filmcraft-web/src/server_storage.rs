//! Same-origin HTTP transport for FilmCraft MAJI TV separated server storage.
//!
//! - Projects (`.fcproj`) are listed, created, opened, saved and deleted under `/api/v1/storage/projects`.
//! - Media files are uploaded to `/api/v1/storage/files` and streamed back on demand via HTTP `Range`
//!   requests through [`crate::fs::register_remote`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use filmcraft_ui_egui::i18n::{self, Language};
use filmcraft_ui_egui::server_projects::{ServerProject, UploadStage};
use filmcraft_ui_egui::{FilmcraftApp, ServerStorageDone, ServerStorageHooks};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::fs;
use crate::import::on_ui;

const PROJECTS_API: &str = "/api/v1/storage/projects";
const PROJECT_UPLOAD_API: &str = "/api/v1/storage/projects/upload";
const FILES_API: &str = "/api/v1/storage/files";
const PROXIES_API: &str = "/api/v1/storage/proxies";
const SERVER_PROJECT_PREFIX: &str = "/server-projects/";
const SERVER_FILE_PREFIX: &str = "/server-files/";
const ORIGINAL_FULL_CACHE_LIMIT: u64 = 48 << 20;
const ORIGINAL_WINDOW_BYTES: u64 = 24 << 20;
/// Chromium caps `fetch(..., { keepalive: true })` payloads at 64 KiB.
const KEEPALIVE_MAX_BYTES: usize = 60 * 1024;

struct KeepaliveSnapshot {
    url: String,
    path: String,
    revision: u64,
    bytes: Vec<u8>,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static ORIGINAL_CACHE_GEN: Cell<u64> = const { Cell::new(0) };
    static PENDING_FLUSH: Cell<bool> = const { Cell::new(false) };
    static UNLOAD_INSTALLED: Cell<bool> = const { Cell::new(false) };
    static KEEPALIVE: RefCell<Option<KeepaliveSnapshot>> = const { RefCell::new(None) };
}

pub fn enabled() -> bool {
    ENABLED.with(Cell::get)
}

/// Request an immediate background save of the active MAJI TV server project on the next logic tick.
pub fn request_immediate_save() {
    if enabled() {
        PENDING_FLUSH.with(|f| f.set(true));
        crate::repaint();
    }
}

/// Sync the server's media/proxy catalogue before opening a recovered project on startup.
pub async fn sync_server_files_for_startup() {
    let _ = sync_server_files_inner(i18n::current()).await;
}

fn project_put_url(project_id: &str, name: Option<&str>) -> String {
    match name {
        Some(name) if !name.is_empty() => format!("{PROJECTS_API}/{project_id}?name={}", encode_component(name)),
        _ => format!("{PROJECTS_API}/{project_id}"),
    }
}

fn send_keepalive_if_dirty() {
    let snapshot = KEEPALIVE.with(|k| k.borrow().as_ref().map(|s| (s.url.clone(), s.bytes.clone())));
    let Some((url, bytes)) = snapshot else { return };
    let Some(window) = web_sys::window() else { return };
    let init = web_sys::RequestInit::new();
    init.set_method("PUT");
    init.set_mode(web_sys::RequestMode::SameOrigin);
    if bytes.len() <= KEEPALIVE_MAX_BYTES {
        let _ = js_sys::Reflect::set(&init, &"keepalive".into(), &JsValue::TRUE);
    }
    if let Ok(blob) = fs::bytes_to_blob(&bytes, "application/json; charset=utf-8") {
        let body: JsValue = blob.into();
        init.set_body(&body);
        if let Ok(req) = web_sys::Request::new_with_str_and_init(&url, &init) {
            let _ = req.headers().set("Content-Type", "application/json; charset=utf-8");
            let _ = window.fetch_with_request(&req);
        }
    }
}

/// Install `pagehide` and `visibilitychange` hooks once so unsaved edits still flush to the server
/// when the user refreshes or closes the tab immediately after editing.
pub fn install_unload_flush() {
    if UNLOAD_INSTALLED.with(|u| u.replace(true)) {
        return;
    }
    let Some(window) = web_sys::window() else { return };
    let on_pagehide = Closure::<dyn FnMut(web_sys::Event)>::new(|_| send_keepalive_if_dirty());
    let _ = window.add_event_listener_with_callback("pagehide", on_pagehide.as_ref().unchecked_ref());
    on_pagehide.forget();

    if let Some(doc) = window.document() {
        let doc_check = doc.clone();
        let on_vis = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            if doc_check.hidden() {
                send_keepalive_if_dirty();
            }
        });
        let _ = doc.add_event_listener_with_callback("visibilitychange", on_vis.as_ref().unchecked_ref());
        on_vis.forget();
    }
}

struct AutosaveOutcome {
    path: String,
    revision: u64,
    bytes: Vec<u8>,
    ok: bool,
}

/// Per-frame automatic server project saver for MAJI TV mode: saves debounced edits (1.2 s) and
/// immediate post-import/proxy milestones back to `PUT /api/v1/storage/projects/<id>`.
pub struct ServerAutosave {
    policy: crate::server_autosave::ServerAutosavePolicy,
    outcomes: Rc<RefCell<Vec<AutosaveOutcome>>>,
    clock: web_time::Instant,
}

impl Default for ServerAutosave {
    fn default() -> Self {
        Self { policy: crate::server_autosave::ServerAutosavePolicy::default(), outcomes: Rc::default(), clock: web_time::Instant::now() }
    }
}

impl ServerAutosave {
    pub fn tick(&mut self, app: &mut FilmcraftApp, ctx: &egui::Context) {
        if !app.majitv || !enabled() {
            KEEPALIVE.with(|k| *k.borrow_mut() = None);
            return;
        }
        let now = self.clock.elapsed().as_secs_f64();
        for out in self.outcomes.borrow_mut().drain(..) {
            self.policy.finished(&out.path, out.revision, out.ok, now);
            if out.ok {
                fs::put(&out.path, out.bytes);
                if app.session.path.as_deref() == Some(out.path.as_str()) {
                    app.session.saved_revision = app.session.saved_revision.max(out.revision);
                }
            }
        }
        let server_path = app.session.path.as_deref().filter(|p| parse_server_project_path(p).is_some()).map(str::to_owned);
        if PENDING_FLUSH.with(|f| f.replace(false)) {
            self.policy.request_flush_now();
        }
        // Keep the lightweight pagehide/visibilitychange keepalive snapshot in sync whenever dirty.
        if let Some(ref path) = server_path
            && let Some((project_id, name)) = parse_server_project_path(path)
        {
            let rev = app.session.revision;
            if rev == app.session.saved_revision {
                KEEPALIVE.with(|k| *k.borrow_mut() = None);
            } else {
                let needs_encode = KEEPALIVE.with(|k| match k.borrow().as_ref() {
                    Some(s) => s.path != *path || s.revision != rev,
                    None => true,
                });
                if needs_encode {
                    let bytes = filmcraft_format::encode(&app.session.project, false);
                    let url = project_put_url(project_id, name);
                    KEEPALIVE.with(|k| {
                        *k.borrow_mut() = Some(KeepaliveSnapshot { url, path: path.clone(), revision: rev, bytes });
                    });
                }
            }
        } else {
            KEEPALIVE.with(|k| *k.borrow_mut() = None);
        }

        match self.policy.tick(now, server_path.as_deref(), app.session.revision, app.session.saved_revision) {
            crate::server_autosave::ServerSaveAction::Nothing => {}
            crate::server_autosave::ServerSaveAction::WakeAfter(secs) => {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(secs));
            }
            crate::server_autosave::ServerSaveAction::Save { revision } => {
                let Some(path) = server_path else { return };
                let Some((project_id, name)) = parse_server_project_path(&path) else { return };
                let project_id = project_id.to_owned();
                let name = name.map(str::to_owned);
                let bytes = filmcraft_format::encode(&app.session.project, false);
                let language = i18n::current();
                let outcomes = self.outcomes.clone();
                let ctx = ctx.clone();
                spawn_local(async move {
                    let ok = put_project_bytes(&project_id, &bytes, name.as_deref(), language).await.is_ok();
                    if !ok {
                        log::warn!("MAJI TV server auto-save failed for {project_id} (rev {revision}); will retry");
                    }
                    outcomes.borrow_mut().push(AutosaveOutcome { path, revision, bytes, ok });
                    ctx.request_repaint();
                });
            }
        }
    }
}

/// Extract `(project_id, display_name)` from `/server-projects/<id>/<name>.fcproj`.
pub fn parse_server_project_path(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix(SERVER_PROJECT_PREFIX)?;
    let (id, file) = rest.split_once('/')?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let name = file.strip_suffix(".fcproj").filter(|s| !s.is_empty());
    Some((id, name))
}

fn encode_component(value: &str) -> String {
    String::from(js_sys::encode_uri_component(value))
}

fn decode_component(value: &str) -> String {
    js_sys::decode_uri_component(value).ok().map(String::from).unwrap_or_else(|| value.to_owned())
}

fn browser_error(error: JsValue, language: Language, fallback: &str) -> String {
    error.as_string().unwrap_or_else(|| {
        log::warn!("server storage request failed: {error:?}");
        language.tr(fallback).to_owned()
    })
}

async fn parse_json_response(response: &web_sys::Response, language: Language) -> Result<Value, JsValue> {
    let status = response.status().to_string();
    let invalid = || JsValue::from_str(&i18n::fmt(language.tr("Invalid project server response (HTTP {status})."), &[("status", &status)]));
    let text = JsFuture::from(response.text()?).await?.as_string().ok_or_else(invalid)?;
    let value: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if !response.ok() {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| i18n::fmt(language.tr("The project server rejected the request (HTTP {status})."), &[("status", &status)]));
        return Err(JsValue::from_str(&message));
    }
    Ok(value)
}

async fn fetch_same_origin(
    method: &str,
    url: &str,
    content_type: Option<&str>,
    body: Option<&JsValue>,
    language: Language,
) -> Result<web_sys::Response, JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str(language.tr("Browser window unavailable")))?;
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    init.set_mode(web_sys::RequestMode::SameOrigin);
    if let Some(body) = body {
        init.set_body(body);
    }
    let request = web_sys::Request::new_with_str_and_init(url, &init)?;
    if let Some(ct) = content_type {
        request.headers().set("Content-Type", ct)?;
    }
    JsFuture::from(window.fetch_with_request(&request)).await?.dyn_into()
}

/// Check the server's configured limit before sending a request body. A rejection
/// while the body is still in flight can surface as a browser network error.
async fn check_upload_size(endpoint: &str, size: u64, language: Language) -> Result<(), JsValue> {
    if size == 0 {
        return Err(JsValue::from_str(language.tr("The file is empty.")));
    }
    let response = fetch_same_origin("HEAD", endpoint, None, None, language).await?;
    if !response.ok() {
        let status = response.status().to_string();
        let error = i18n::fmt(language.tr("The project server rejected the request (HTTP {status})."), &[("status", &status)]);
        return Err(JsValue::from_str(&error));
    }
    let limit = response
        .headers()
        .get("X-FilmCraft-Max-Upload-Bytes")?
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| JsValue::from_str(language.tr("Could not read the upload size limit. Reload the page and try again.")))?;
    if size > limit {
        let limit_mb = (limit / (1024 * 1024)).to_string();
        let error = i18n::fmt(language.tr("The file exceeds the {limit} MB upload limit."), &[("limit", &limit_mb)]);
        return Err(JsValue::from_str(&error));
    }
    Ok(())
}

pub async fn list_projects() -> Result<Vec<ServerProject>, String> {
    let language = i18n::current();
    list_projects_inner(language).await.map_err(|e| browser_error(e, language, "Could not reach the project server."))
}

async fn list_projects_inner(language: Language) -> Result<Vec<ServerProject>, JsValue> {
    let response = fetch_same_origin("GET", PROJECTS_API, None, None, language).await?;
    let payload = parse_json_response(&response, language).await?;
    let list = payload.get("projects").cloned().unwrap_or_else(|| json!([]));
    serde_json::from_value::<Vec<ServerProject>>(list).map_err(|e| JsValue::from_str(&format!("Invalid project list: {e}")))
}

/// Register all media files (and any ready 720p proxies) stored on the server as HTTP Range-backed
/// virtual files (zero upfront download).
async fn sync_server_files_inner(language: Language) -> Result<usize, JsValue> {
    let response = fetch_same_origin("GET", FILES_API, None, None, language).await?;
    let payload = parse_json_response(&response, language).await?;
    let Some(files) = payload.get("files").and_then(Value::as_array) else {
        return Ok(0);
    };
    let mut count = 0usize;
    for item in files {
        let Some(path) = item.get("path").and_then(Value::as_str) else { continue };
        let Some(url) = item.get("url").and_then(Value::as_str) else { continue };
        let Some(size) = item.get("bytes").and_then(Value::as_u64) else { continue };
        fs::register_remote(path, url.to_owned(), size);
        if let Some(proxy) = item.get("proxy")
            && proxy.get("status").and_then(Value::as_str) == Some("ready")
            && let (Some(p_path), Some(p_url), Some(p_bytes)) =
                (proxy.get("path").and_then(Value::as_str), proxy.get("url").and_then(Value::as_str), proxy.get("bytes").and_then(Value::as_u64))
        {
            fs::register_remote(p_path, p_url.to_owned(), p_bytes);
            crate::proxy_cache::ensure_cached(p_path.to_owned(), p_url.to_owned(), p_bytes);
        }
        count += 1;
    }
    Ok(count)
}

async fn put_project_bytes(project_id: &str, bytes: &[u8], name: Option<&str>, language: Language) -> Result<ServerProject, JsValue> {
    let url = project_put_url(project_id, name);
    let blob = fs::bytes_to_blob(bytes, "application/json; charset=utf-8")?;
    let body: JsValue = blob.into();
    let response = fetch_same_origin("PUT", &url, Some("application/json; charset=utf-8"), Some(&body), language).await?;
    let payload = parse_json_response(&response, language).await?;
    serde_json::from_value::<ServerProject>(payload["project"].clone()).map_err(|e| JsValue::from_str(&format!("Invalid project record: {e}")))
}

pub async fn create_project(name: String) -> Result<ServerProject, String> {
    let language = i18n::current();
    create_project_inner(name, language).await.map_err(|e| browser_error(e, language, "Could not reach the project server."))
}

async fn create_project_inner(name: String, language: Language) -> Result<ServerProject, JsValue> {
    let body = JsValue::from_str(&json!({"name": name}).to_string());
    let response = fetch_same_origin("POST", PROJECTS_API, Some("application/json"), Some(&body), language).await?;
    let payload = parse_json_response(&response, language).await?;
    let project =
        serde_json::from_value::<ServerProject>(payload["project"].clone()).map_err(|e| JsValue::from_str(&format!("Invalid project record: {e}")))?;

    let project_name = project.name.clone();
    let bytes = on_ui(move |w, _| -> Result<Vec<u8>, String> {
        w.app.session.execute("file.newProject", json!({"name": project_name})).map_err(|e| e.to_string())?;
        Ok(filmcraft_format::encode(&w.app.session.project, false))
    })
    .await
    .map_err(|e| JsValue::from_str(&e))?;

    let saved = put_project_bytes(&project.id, &bytes, Some(&project.name), language).await?;
    let virtual_path =
        if saved.virtual_path.is_empty() { format!("{SERVER_PROJECT_PREFIX}{}/{}.fcproj", saved.id, saved.name) } else { saved.virtual_path.clone() };
    fs::put(&virtual_path, bytes);
    on_ui(move |w, _| w.app.session.execute("file.open", json!({"path": virtual_path})).map_err(|e| e.to_string())).await.map_err(|e| JsValue::from_str(&e))?;
    Ok(saved)
}

pub async fn open_project(project_id: String) -> Result<String, String> {
    let language = i18n::current();
    open_project_inner(project_id, language).await.map_err(|e| browser_error(e, language, "Could not reach the project server."))
}

async fn open_project_inner(project_id: String, language: Language) -> Result<String, JsValue> {
    let _ = sync_server_files_inner(language).await;
    let url = format!("{PROJECTS_API}/{project_id}");
    let response = fetch_same_origin("GET", &url, None, None, language).await?;
    if !response.ok() {
        let _ = parse_json_response(&response, language).await?;
    }
    let headers = response.headers();
    let name = headers
        .get("X-Project-Name")
        .ok()
        .flatten()
        .map(|s| decode_component(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| language.tr("Untitled").to_owned());
    let virtual_path = headers
        .get("X-Project-Virtual-Path")
        .ok()
        .flatten()
        .map(|s| decode_component(&s))
        .filter(|s| s.starts_with(SERVER_PROJECT_PREFIX))
        .unwrap_or_else(|| format!("{SERVER_PROJECT_PREFIX}{project_id}/{name}.fcproj"));

    if response.status() == 204 {
        let project_name = name.clone();
        let bytes = on_ui(move |w, _| -> Result<Vec<u8>, String> {
            w.app.session.execute("file.newProject", json!({"name": project_name})).map_err(|e| e.to_string())?;
            Ok(filmcraft_format::encode(&w.app.session.project, false))
        })
        .await
        .map_err(|e| JsValue::from_str(&e))?;
        let _ = put_project_bytes(&project_id, &bytes, Some(&name), language).await?;
        fs::put(&virtual_path, bytes);
        on_ui(move |w, _| w.app.session.execute("file.open", json!({"path": virtual_path})).map_err(|e| e.to_string()))
            .await
            .map_err(|e| JsValue::from_str(&e))?;
        return Ok(name);
    }

    let buf = JsFuture::from(response.array_buffer()?).await?;
    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
    fs::put(&virtual_path, bytes);
    on_ui(move |w, _| w.app.session.execute("file.open", json!({"path": virtual_path})).map_err(|e| e.to_string())).await.map_err(|e| JsValue::from_str(&e))?;
    spawn_local(attach_missing_proxies_for_open_project());
    Ok(name)
}

pub async fn upload_project_file(file: web_sys::File) -> Result<String, String> {
    let language = i18n::current();
    upload_project_file_inner(file, language).await.map_err(|e| browser_error(e, language, "Could not reach the project server."))
}

async fn upload_project_file_inner(file: web_sys::File, language: Language) -> Result<String, JsValue> {
    check_upload_size(PROJECT_UPLOAD_API, file.size() as u64, language).await?;
    let buf = JsFuture::from(file.array_buffer()).await?;
    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
    let url = format!("{PROJECT_UPLOAD_API}?name={}", encode_component(&file.name()));
    let blob = fs::bytes_to_blob(&bytes, "application/json; charset=utf-8")?;
    let body: JsValue = blob.into();
    let response = fetch_same_origin("POST", &url, Some("application/json; charset=utf-8"), Some(&body), language).await?;
    let payload = parse_json_response(&response, language).await?;
    let project =
        serde_json::from_value::<ServerProject>(payload["project"].clone()).map_err(|e| JsValue::from_str(&format!("Invalid project record: {e}")))?;

    let _ = sync_server_files_inner(language).await;
    let virtual_path =
        if project.virtual_path.is_empty() { format!("{SERVER_PROJECT_PREFIX}{}/{}.fcproj", project.id, project.name) } else { project.virtual_path.clone() };
    fs::put(&virtual_path, bytes);
    on_ui(move |w, _| -> Result<(), String> {
        w.app.session.execute("file.open", json!({"path": virtual_path})).map_err(|e| e.to_string())?;
        w.app.server_projects.open = false;
        Ok(())
    })
    .await
    .map_err(|e| JsValue::from_str(&e))?;
    Ok(project.name)
}

pub async fn delete_project(project_id: String) -> Result<(), String> {
    let language = i18n::current();
    delete_project_inner(project_id, language).await.map_err(|e| browser_error(e, language, "Could not reach the project server."))
}

async fn delete_project_inner(project_id: String, language: Language) -> Result<(), JsValue> {
    let url = format!("{PROJECTS_API}/{project_id}");
    let response = fetch_same_origin("DELETE", &url, None, None, language).await?;
    let _ = parse_json_response(&response, language).await?;
    Ok(())
}

/// Save `.fcproj` bytes written to `/server-projects/<id>/<name>.fcproj` back to the server.
pub fn save_project_to_server(path: String, bytes: Vec<u8>) {
    let Some((project_id, name)) = parse_server_project_path(&path) else { return };
    let project_id = project_id.to_owned();
    let name = name.map(str::to_owned);
    let language = i18n::current();
    crate::post(move |w, _| w.app.status(language.tr("Saving project to server…").to_owned()));
    spawn_local(async move {
        match put_project_bytes(&project_id, &bytes, name.as_deref(), language).await {
            Ok(_) => {
                crate::post(move |w, _| w.app.status(language.tr("Saved project to server").to_owned()));
            }
            Err(error) => {
                let message = browser_error(error, language, "Could not reach the project server.");
                let status = i18n::fmt(language.tr("Failed to save project to server: {error}"), &[("error", &message)]);
                crate::post(move |w, _| {
                    // Do not claim the document is clean when the server save failed.
                    w.app.session.saved_revision = 0;
                    w.app.status(status);
                });
            }
        }
    });
}

/// Metadata returned after uploading a media file to the server.
pub struct UploadedMedia {
    pub upload_id: u64,
    pub file_id: String,
    pub path: String,
    pub proxy: Value,
}

/// Register a batch of files in `Queued` state up front so the blocking modal shows the entire
/// batch without flickering between consecutive files.
pub async fn queue_upload_tasks(files: &[(String, u64)]) -> Vec<u64> {
    let entries: Vec<(String, u64)> = files.to_vec();
    on_ui(move |w, _| {
        // Insert in reverse order because `begin_upload_in_stage` prepends at index 0.
        let mut ids = vec![0u64; entries.len()];
        for (idx, (name, total)) in entries.into_iter().enumerate().rev() {
            ids[idx] = w.app.server_projects.begin_upload_in_stage(name, total, UploadStage::Queued);
        }
        ids
    })
    .await
}

/// Bind an upload task to its imported project item id and server media path so deleting that
/// item from the Media Bin automatically prunes its completed row from the Upload page.
pub fn bind_upload_item(upload_id: u64, item_id: Option<u64>, media_path: Option<String>) {
    let item_id = item_id.map(filmcraft_engine::project::ItemId);
    crate::post(move |w, _| w.app.server_projects.bind_upload_item(upload_id, item_id, media_path));
}

/// Update an upload task's current stage.
pub fn set_upload_stage(upload_id: u64, stage: UploadStage) {
    crate::post(move |w, _| w.app.server_projects.set_upload_stage(upload_id, stage));
}

/// Upload a local browser `File` for an already-registered `upload_id` with real-time XHR progress.
pub async fn upload_media_file_for_task(upload_id: u64, file: &web_sys::File) -> Result<UploadedMedia, String> {
    let language = i18n::current();
    let display_name = file.name();
    let total = file.size().max(0.0) as u64;
    let uploading = i18n::fmt(language.tr("Uploading {name}…"), &[("name", &display_name)]);
    crate::post(move |w, _| {
        w.app.server_projects.set_upload_stage(upload_id, UploadStage::Uploading);
        w.app.status(uploading);
    });
    match upload_media_file_xhr(file, upload_id, &display_name, total, language).await {
        Ok((file_id, server_path, proxy)) => {
            fs::register_blob_at(&server_path, file.clone().into());
            bind_upload_item(upload_id, None, Some(server_path.clone()));
            Ok(UploadedMedia { upload_id, file_id, path: server_path, proxy })
        }
        Err(error) => {
            let reason = browser_error(error, language, "Could not reach the project server.");
            let fail_reason = reason.clone();
            crate::post(move |w, _| w.app.server_projects.set_upload_stage(upload_id, UploadStage::Failed(fail_reason)));
            let message = i18n::fmt(language.tr("Failed to upload {name}: {error}"), &[("name", &display_name), ("error", &reason)]);
            Err(message)
        }
    }
}

/// Upload a local browser `File` to the server's `files` directory with real-time XHR byte progress,
/// returning `(upload_id, file_id, server_virtual_path, initial_proxy_status)`.
pub async fn upload_media_file_tracked(file: &web_sys::File) -> Result<UploadedMedia, String> {
    let display_name = file.name();
    let total = file.size().max(0.0) as u64;
    let upload_id = on_ui(move |w, _| w.app.server_projects.begin_upload(display_name, total)).await;
    upload_media_file_for_task(upload_id, file).await
}

/// Finish an upload task after `file.import` (and optional proxy generation) completes or fails.
pub fn finish_upload_task(upload_id: u64, name: &str, result: Result<(), String>) {
    let language = i18n::current();
    let display_name = name.to_owned();
    crate::post(move |w, _| match result {
        Ok(()) => {
            w.app.server_projects.set_upload_stage(upload_id, UploadStage::Done);
            w.app.status(i18n::fmt(language.tr("Uploaded {name}"), &[("name", &display_name)]));
        }
        Err(error) => {
            w.app.server_projects.set_upload_stage(upload_id, UploadStage::Failed(error.clone()));
            w.app.status(error);
        }
    });
}

/// Upload a local browser `File` to the server's `files` directory and mark the upload complete.
pub async fn upload_media_file(file: &web_sys::File) -> Result<String, String> {
    let uploaded = upload_media_file_tracked(file).await?;
    finish_upload_task(uploaded.upload_id, &file.name(), Ok(()));
    Ok(uploaded.path)
}

/// Wait synchronously (blocking the upload batch) until the server finishes generating the 720p
/// editing proxy for `file_id`, updating live optimization progress along the way. Returns the
/// ready proxy virtual path once registered and prewarmed, or `None` if skipped/failed.
pub async fn wait_for_server_proxy(upload_id: Option<u64>, file_id: &str, name: &str, initial_proxy: Value) -> Option<String> {
    let language = i18n::current();
    let mut proxy = initial_proxy;
    for _ in 0..1800 {
        let status = proxy.get("status").and_then(Value::as_str).unwrap_or("skipped");
        match status {
            "ready" => {
                if let (Some(p_path), Some(p_url), Some(p_bytes)) =
                    (proxy.get("path").and_then(Value::as_str), proxy.get("url").and_then(Value::as_str), proxy.get("bytes").and_then(Value::as_u64))
                {
                    fs::register_remote(p_path, p_url.to_owned(), p_bytes);
                    crate::proxy_cache::ensure_cached(p_path.to_owned(), p_url.to_owned(), p_bytes);
                    crate::import::prewarm(p_path, p_bytes).await;
                    return Some(p_path.to_owned());
                }
                return None;
            }
            "queued" | "running" => {
                let progress = proxy.get("progress").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
                let pct = (progress * 100.0).round() as u32;
                let pct_str = pct.to_string();
                let status_line = if pct > 0 {
                    i18n::fmt(language.tr("Optimizing {name} ({pct}%)…"), &[("name", name), ("pct", &pct_str)])
                } else {
                    i18n::fmt(language.tr("Optimizing {name}…"), &[("name", name)])
                };
                crate::post(move |w, _| {
                    if let Some(uid) = upload_id {
                        w.app.server_projects.set_upload_stage(uid, UploadStage::Optimizing(progress));
                    }
                    w.app.status(status_line);
                });
                fs::sleep(500).await;
                match fetch_proxy_status(file_id, language).await {
                    Ok(next) => proxy = next,
                    Err(err) => {
                        log::warn!("poll proxy status {file_id}: {err:?}");
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    None
}

async fn fetch_proxy_status(file_id: &str, language: Language) -> Result<Value, JsValue> {
    let url = format!("{PROXIES_API}/{file_id}/status");
    let response = fetch_same_origin("GET", &url, None, None, language).await?;
    let payload = parse_json_response(&response, language).await?;
    Ok(payload["proxy"].clone())
}

async fn ensure_server_proxy(file_id: &str, language: Language) -> Result<Value, JsValue> {
    let url = format!("{PROXIES_API}/{file_id}/ensure");
    let response = fetch_same_origin("POST", &url, None, None, language).await?;
    let payload = parse_json_response(&response, language).await?;
    Ok(payload["proxy"].clone())
}

pub async fn attach_proxy_to_item(item_id: u64, proxy_path: &str) -> Result<(), String> {
    for force in [false, true] {
        for _ in 0..400 {
            let path = proxy_path.to_owned();
            let (res, pending) = on_ui(move |w, _| {
                let _ = filmcraft_media::pending::take();
                let res = w.app.session.execute("media.attachProxies", json!({"item": item_id, "path": path, "force": force})).map_err(|e| e.to_string());
                (res, filmcraft_media::pending::take())
            })
            .await;
            if res.is_ok() {
                return Ok(());
            }
            if pending {
                fs::idle().await;
                continue;
            }
            if force {
                return res.map(|_| ());
            }
            break;
        }
    }
    Err("timed out attaching proxy".into())
}

fn server_file_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(SERVER_FILE_PREFIX)?;
    let (id, _) = rest.split_once('/')?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

async fn attach_missing_proxies_for_open_project() {
    let language = i18n::current();
    let missing: Vec<(u64, String, String, String)> = on_ui(|w, _| {
        w.app
            .session
            .project
            .items
            .values()
            .filter_map(|item| {
                let media = item.as_media()?;
                if media.proxy.is_some() || !media.info.has_video() {
                    return None;
                }
                let filmcraft_engine::project::MediaRef::File { path } = &media.media else { return None };
                let file_id = server_file_id(path)?.to_owned();
                Some((item.id.0, file_id, item.name.clone(), path.clone()))
            })
            .collect()
    })
    .await;
    for (item_id, file_id, name, media_path) in missing {
        if let Ok(proxy) = ensure_server_proxy(&file_id, language).await {
            let status = proxy.get("status").and_then(Value::as_str).unwrap_or("skipped");
            if matches!(status, "ready" | "queued" | "running") {
                let upload_id = if matches!(status, "queued" | "running") {
                    let task_name = name.clone();
                    let path_for_bind = media_path.clone();
                    let uid = on_ui(move |w, _| {
                        let uid = w.app.server_projects.begin_upload_in_stage(task_name, 0, UploadStage::Optimizing(0.0));
                        w.app.server_projects.bind_upload_item(uid, Some(filmcraft_engine::project::ItemId(item_id)), Some(path_for_bind));
                        uid
                    })
                    .await;
                    Some(uid)
                } else {
                    None
                };
                if let Some(proxy_path) = wait_for_server_proxy(upload_id, &file_id, &name, proxy).await {
                    if let Err(err) = attach_proxy_to_item(item_id, &proxy_path).await {
                        log::warn!("attach 720p proxy {proxy_path} to item {item_id}: {err}");
                    } else {
                        request_immediate_save();
                    }
                }
                if let Some(uid) = upload_id {
                    finish_upload_task(uid, &name, Ok(()));
                }
            }
        }
    }
}

/// Cancel any in-flight original-media pre-caching pass (e.g. when returning to Fluent 720p).
pub fn cancel_original_cache() {
    ORIGINAL_CACHE_GEN.with(|g| g.set(g.get().wrapping_add(1)));
}

/// Pre-cache original media windows locally when the user switches to Original playback, reporting
/// real-time byte progress to the monitor overlay.
pub fn prepare_original_media(targets: Vec<(String, f64)>) {
    let generation = ORIGINAL_CACHE_GEN.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    });
    spawn_local(async move {
        let language = i18n::current();
        let is_cancelled = move || ORIGINAL_CACHE_GEN.with(Cell::get) != generation;
        let mut cached_any_remote = false;

        for (path, frac) in targets {
            if is_cancelled() {
                return;
            }
            if !fs::is_remote(&path) {
                continue;
            }
            let Some(size) = fs::size_of(&path) else { continue };
            cached_any_remote = true;
            let label = path.rsplit('/').next().unwrap_or(&path).to_owned();
            let label_for_start = label.clone();
            crate::post(move |w, _| w.app.server_projects.set_original_caching(label_for_start, 0, size.min(ORIGINAL_WINDOW_BYTES)));

            // Prewarm container index (e.g. MP4 moov) so seeking/decoding starts cleanly.
            crate::import::prewarm(&path, size).await;
            if is_cancelled() {
                return;
            }

            let (start, end) = if size <= ORIGINAL_FULL_CACHE_LIMIT {
                (0u64, size)
            } else {
                let anchor = ((frac.clamp(0.0, 1.0) * size as f64) as u64).saturating_sub(4 << 20);
                let aligned = (anchor / fs::CHUNK) * fs::CHUNK;
                (aligned, (aligned + ORIGINAL_WINDOW_BYTES).min(size))
            };

            let label_for_progress = label.clone();
            let last_reported = Cell::new(u64::MAX);
            match fs::prefetch_with_progress(&path, start, end, is_cancelled, |loaded, total| {
                if loaded != last_reported.get() {
                    last_reported.set(loaded);
                    let name = label_for_progress.clone();
                    crate::post(move |w, _| w.app.server_projects.set_original_caching(name, loaded, total));
                }
            })
            .await
            {
                Ok(true) => {}
                Ok(false) => return,
                Err(err) => {
                    crate::post(move |w, _| w.app.server_projects.fail_original_caching(err));
                    return;
                }
            }
        }

        if !is_cancelled() {
            let ready_msg = language.tr("Original video cached and ready").to_owned();
            crate::post(move |w, ctx| {
                w.app.server_projects.finish_original_caching();
                if cached_any_remote {
                    w.app.status(ready_msg);
                }
                ctx.request_repaint();
            });
        }
    });
}

async fn upload_media_file_xhr(
    file: &web_sys::File,
    upload_id: u64,
    display_name: &str,
    total: u64,
    language: Language,
) -> Result<(String, String, Value), JsValue> {
    check_upload_size(FILES_API, total, language).await?;
    let url = format!("{FILES_API}?name={}", encode_component(display_name));
    let xhr = web_sys::XmlHttpRequest::new()?;
    xhr.open_with_async("POST", &url, true)?;
    xhr.set_request_header("Content-Type", "application/octet-stream")?;

    let last_pct = Rc::new(Cell::new(u32::MAX));
    let name_for_progress = display_name.to_owned();
    let progress_cb = Closure::<dyn FnMut(web_sys::ProgressEvent)>::new(move |ev: web_sys::ProgressEvent| {
        let loaded = ev.loaded().max(0.0) as u64;
        let expected = if ev.length_computable() && ev.total() > 0.0 { ev.total() as u64 } else { total };
        let pct = if expected > 0 { ((loaded as f64 / expected as f64) * 100.0).clamp(0.0, 100.0).round() as u32 } else { 0 };
        if pct != last_pct.get() || loaded >= expected {
            last_pct.set(pct);
            let status_name = name_for_progress.clone();
            let pct_str = pct.to_string();
            let status = i18n::fmt(language.tr("Uploading {name} ({pct}%)…"), &[("name", &status_name), ("pct", &pct_str)]);
            crate::post(move |w, _| {
                w.app.server_projects.update_upload_progress(upload_id, loaded, expected);
                w.app.status(status);
            });
        }
    });
    if let Ok(upload) = xhr.upload() {
        upload.set_onprogress(Some(progress_cb.as_ref().unchecked_ref()));
    }

    let xhr_send = xhr.clone();
    let file_to_send = file.clone();
    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let settled = Rc::new(Cell::new(false));
        let xhr_done = xhr_send.clone();
        let settled_load = settled.clone();
        let resolve_load = resolve.clone();
        let reject_load = reject.clone();
        let on_load = Closure::<dyn FnMut()>::new(move || {
            if settled_load.replace(true) {
                return;
            }
            let status = xhr_done.status().unwrap_or(0);
            let text = xhr_done.response_text().ok().flatten().unwrap_or_default();
            if (200..300).contains(&status) {
                let _ = resolve_load.call1(&JsValue::NULL, &JsValue::from_str(&text));
            } else {
                let msg =
                    serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| {
                        let code = status.to_string();
                        i18n::fmt(language.tr("The project server rejected the request (HTTP {status})."), &[("status", &code)])
                    });
                let _ = reject_load.call1(&JsValue::NULL, &JsValue::from_str(&msg));
            }
        });
        xhr_send.set_onload(Some(on_load.as_ref().unchecked_ref()));
        on_load.forget();

        let settled_err = settled.clone();
        let reject_err = reject.clone();
        let on_err = Closure::<dyn FnMut()>::new(move || {
            if settled_err.replace(true) {
                return;
            }
            let _ = reject_err.call1(&JsValue::NULL, &JsValue::from_str(language.tr("Could not reach the project server.")));
        });
        xhr_send.set_onerror(Some(on_err.as_ref().unchecked_ref()));
        on_err.forget();

        let reject_send = reject.clone();
        let settled_abort = settled;
        let on_abort = Closure::<dyn FnMut()>::new(move || {
            if settled_abort.replace(true) {
                return;
            }
            let _ = reject.call1(&JsValue::NULL, &JsValue::from_str(language.tr("Upload cancelled.")));
        });
        xhr_send.set_onabort(Some(on_abort.as_ref().unchecked_ref()));
        on_abort.forget();

        if let Err(err) = xhr_send.send_with_opt_blob(Some(&file_to_send)) {
            let _ = reject_send.call1(&JsValue::NULL, &err);
        }
    });

    let result = JsFuture::from(promise).await;
    if let Ok(upload) = xhr.upload() {
        upload.set_onprogress(None);
    }
    drop(progress_cb);

    let text = result?.as_string().ok_or_else(|| JsValue::from_str("Invalid upload response."))?;
    let payload: Value = serde_json::from_str(&text).map_err(|_| JsValue::from_str("Invalid upload response JSON."))?;
    let file_obj = payload.get("file").ok_or_else(|| JsValue::from_str("Missing uploaded file payload from server."))?;
    let file_id = file_obj.get("id").and_then(Value::as_str).ok_or_else(|| JsValue::from_str("Missing uploaded file id from server."))?.to_owned();
    let path = file_obj.get("path").and_then(Value::as_str).ok_or_else(|| JsValue::from_str("Missing uploaded file path from server."))?.to_owned();
    let proxy = file_obj.get("proxy").cloned().unwrap_or(Value::Null);
    Ok((file_id, path, proxy))
}

fn has_fsa_picker() -> bool {
    web_sys::window().is_some_and(|w| js_sys::Reflect::has(&w, &"showOpenFilePicker".into()).unwrap_or(false))
}

fn pick_fcproj_for_upload(done: ServerStorageDone<Option<String>>) {
    let done = Rc::new(RefCell::new(Some(done)));
    let finish = move |result: Result<Option<String>, String>| {
        if let Some(callback) = done.borrow_mut().take() {
            callback(result);
        }
    };

    if has_fsa_picker() {
        let opts = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&opts, &"multiple".into(), &JsValue::FALSE);
        spawn_local(async move {
            let Some(window) = web_sys::window() else {
                finish(Err("Browser window unavailable".into()));
                return;
            };
            let Ok(picker) = js_sys::Reflect::get(&window, &"showOpenFilePicker".into()).and_then(|f| f.dyn_into::<js_sys::Function>()) else {
                finish(Ok(None));
                return;
            };
            let Ok(promise) = picker.call1(&window, &opts).and_then(|p| p.dyn_into::<js_sys::Promise>()) else {
                finish(Ok(None));
                return;
            };
            let Ok(handles) = JsFuture::from(promise).await else {
                finish(Ok(None));
                return;
            };
            let handle = js_sys::Array::from(&handles).iter().next().and_then(|h| h.dyn_into::<web_sys::FileSystemFileHandle>().ok());
            let Some(handle) = handle else {
                finish(Ok(None));
                return;
            };
            let file = match JsFuture::from(handle.get_file()).await.and_then(|f| f.dyn_into::<web_sys::File>()) {
                Ok(file) => file,
                Err(error) => {
                    finish(Err(format!("{error:?}")));
                    return;
                }
            };
            match upload_project_file(file).await {
                Ok(name) => finish(Ok(Some(name))),
                Err(error) => finish(Err(error)),
            }
        });
        return;
    }

    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        finish(Err("Browser window unavailable".into()));
        return;
    };
    let Ok(input) = doc.create_element("input").and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().map_err(Into::into)) else {
        finish(Ok(None));
        return;
    };
    input.set_type("file");
    input.set_multiple(false);
    input.set_accept(".fcproj");

    let finish_rc = Rc::new(finish);
    let inp = input.clone();
    let finish_change = finish_rc.clone();
    let on_change = Closure::<dyn FnMut()>::new(move || {
        let file = inp.files().and_then(|list| list.get(0));
        let Some(file) = file else {
            finish_change(Ok(None));
            return;
        };
        let finish_upload = finish_change.clone();
        spawn_local(async move {
            match upload_project_file(file).await {
                Ok(name) => finish_upload(Ok(Some(name))),
                Err(error) => finish_upload(Err(error)),
            }
        });
    });
    input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
    on_change.forget();

    let finish_cancel = finish_rc;
    let on_cancel = Closure::<dyn FnMut()>::new(move || finish_cancel(Ok(None)));
    let _ = input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
    on_cancel.forget();

    input.click();
}

/// Enable MAJI TV server storage mode and wire all project chooser hooks.
pub fn install_hooks(app: &mut FilmcraftApp) {
    ENABLED.with(|flag| flag.set(true));
    app.hooks.server_storage = Some(ServerStorageHooks {
        list_projects: Box::new(|done| {
            spawn_local(async move {
                done(list_projects().await);
            });
        }),
        create_project: Box::new(|name, done| {
            spawn_local(async move {
                done(create_project(name).await);
            });
        }),
        open_project: Box::new(|project_id, done| {
            spawn_local(async move {
                done(open_project(project_id).await);
            });
        }),
        upload_project: Box::new(|done| {
            pick_fcproj_for_upload(done);
        }),
        delete_project: Box::new(|project_id, done| {
            spawn_local(async move {
                done(delete_project(project_id).await);
            });
        }),
        prepare_original: Box::new(|targets| {
            prepare_original_media(targets);
        }),
    });
}
