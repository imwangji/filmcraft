use filmcraft_ui_egui::FilmcraftApp;
use filmcraft_ui_egui::i18n::{self, Language};
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};

pub(crate) fn install_hooks(app: &mut FilmcraftApp) {
    app.hooks.range_ai_request = Some(Box::new(|path, body, delayed, done| {
        let language = i18n::current();
        spawn_local(async move {
            if delayed {
                crate::fs::sleep(6000).await;
            }
            done(request(&path, body, language).await.map_err(|error| browser_error(error, language, "Could not reach the AI server.")));
        });
    }));
    app.hooks.range_ai_media = Some(Box::new(|url, done| {
        let language = i18n::current();
        spawn_local(async move {
            done(prepare_video(&url, language).await.map_err(|error| browser_error(error, language, "Could not download the generated MP4.")));
        });
    }));
    app.hooks.packaging_analyze = Some(Box::new(|endpoint, body, done| {
        let language = i18n::current();
        spawn_local(async move {
            done(
                request_packaging_analyzer(&endpoint, body, language)
                    .await
                    .map_err(|error| browser_error(error, language, "Could not reach the local AI packaging analyzer.")),
            );
        });
    }));
    app.hooks.import_server_media = Some(Box::new(|req, done| {
        spawn_local(async move {
            done(crate::import::import_server_media_into_bin(req).await);
        });
    }));
}

async fn request_packaging_analyzer(endpoint: &str, body: Value, language: Language) -> Result<Value, JsValue> {
    let url = match endpoint {
        "analyze" => "/api/v1/packaging-analyzer/analyze",
        "analyze-range" => "/api/v1/packaging-analyzer/analyze-range",
        "source-plan" => "/api/v1/packaging-analyzer/source-plan",
        "source-plan-load" => "/api/v1/packaging-analyzer/source-plan-load",
        "source-candidates" => "/api/v1/packaging-analyzer/source-candidates",
        "source-ingest" => "/api/v1/packaging-analyzer/source-ingest",
        "source-ingest-batch" => "/api/v1/packaging-analyzer/source-ingest-batch",
        "source-ingest-status" => "/api/v1/packaging-analyzer/source-ingest-status",
        "source-promote-library" => "/api/v1/packaging-analyzer/source-promote-library",
        "source-locate-clips" => "/api/v1/packaging-analyzer/source-locate-clips",
        "rough-cut-plan" => "/api/v1/packaging-analyzer/rough-cut-plan",
        "auto-broll-io" => "/api/v1/packaging-analyzer/auto-broll-io",
        "auto-package-io" => "/api/v1/packaging-analyzer/auto-package-io",
        "sfx-generate" => "/api/v1/packaging-analyzer/sfx-generate",
        "storage-overview" => "/api/v1/packaging-analyzer/storage-overview",
        "storage-cleanup" => "/api/v1/packaging-analyzer/storage-cleanup",
        "ia-search" => "/api/v1/packaging-analyzer/ia-search",
        "ia-ingest" => "/api/v1/packaging-analyzer/ia-ingest",
        "watch-folder" => "/api/v1/packaging-analyzer/watch-folder",
        "library-shots-search" => "/api/v1/packaging-analyzer/library-shots-search",
        "library-shot-ingest" => "/api/v1/packaging-analyzer/library-shot-ingest",
        "mcp-servers" => "/api/v1/packaging-analyzer/mcp-servers",
        "mcp-tools" => "/api/v1/packaging-analyzer/mcp-tools",
        "mcp-call" => "/api/v1/packaging-analyzer/mcp-call",
        "agent-dispatch" => "/api/v1/packaging-analyzer/agent-dispatch",
        "agent-tasks" => "/api/v1/packaging-analyzer/agent-tasks",
        "torrent-search" => "/api/v1/packaging-analyzer/torrent-search",
        "openlist-status" => "/api/v1/packaging-analyzer/openlist-status",
        "openlist-config" => "/api/v1/packaging-analyzer/openlist-config",
        "openlist-offline" => "/api/v1/packaging-analyzer/openlist-offline",
        "openlist-list" => "/api/v1/packaging-analyzer/openlist-list",
        "openlist-pull" => "/api/v1/packaging-analyzer/openlist-pull",
        "openlist-auto-ingest" => "/api/v1/packaging-analyzer/openlist-auto-ingest",
        "openlist-auto-ingest-batch" => "/api/v1/packaging-analyzer/openlist-auto-ingest-batch",
        "media-search" => "/api/v1/packaging-analyzer/media-search",
        "media-download" => "/api/v1/packaging-analyzer/media-download",
        "media-downloads" => "/api/v1/packaging-analyzer/media-downloads",
        "media-cookies" => "/api/v1/packaging-analyzer/media-cookies",
        "search-clip-assets" => "/api/v1/packaging-analyzer/search-clip-assets",
        _ => return Err(JsValue::from_str(language.tr("Invalid AI packaging analyzer endpoint."))),
    };
    let window = web_sys::window().ok_or_else(|| JsValue::from_str(language.tr("Browser window unavailable")))?;
    let init = web_sys::RequestInit::new();
    init.set_mode(web_sys::RequestMode::SameOrigin);
    init.set_method("POST");
    init.set_body(&JsValue::from_str(&body.to_string()));
    let request = web_sys::Request::new_with_str_and_init(url, &init)?;
    request.headers().set("Content-Type", "application/json")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_request(&request)).await?.dyn_into()?;
    let status = response.status().to_string();
    let invalid = || JsValue::from_str(&i18n::fmt(language.tr("Invalid AI packaging analyzer response (HTTP {status})."), &[("status", &status)]));
    let text = JsFuture::from(response.text()?).await?.as_string().ok_or_else(invalid)?;
    let parsed: Result<Value, _> = serde_json::from_str(&text);
    if !response.ok() {
        if let Ok(ref value) = parsed
            && let Some(msg) =
                value.get("message").or_else(|| value.get("error")).or_else(|| value.get("detail")).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
        {
            return Err(JsValue::from_str(msg));
        }
        return Err(i18n::fmt(language.tr("AI packaging analyzer rejected the request (HTTP {status})."), &[("status", &status)]).into());
    }
    parsed.map_err(|_| invalid())
}

async fn request(path: &str, body: Option<Value>, language: Language) -> Result<Value, JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str(language.tr("Browser window unavailable")))?;
    let init = web_sys::RequestInit::new();
    init.set_mode(web_sys::RequestMode::SameOrigin);
    let url = format!("/api{path}");
    let is_post = body.is_some();
    if let Some(body) = body {
        init.set_method("POST");
        init.set_body(&JsValue::from_str(&body.to_string()));
    }
    let request = web_sys::Request::new_with_str_and_init(&url, &init)?;
    if is_post {
        request.headers().set("Content-Type", "application/json")?;
    }
    let response: web_sys::Response = JsFuture::from(window.fetch_with_request(&request)).await?.dyn_into()?;
    let status = response.status().to_string();
    let invalid = || JsValue::from_str(&i18n::fmt(language.tr("Invalid AI server response (HTTP {status})."), &[("status", &status)]));
    let text = JsFuture::from(response.text()?).await?.as_string().ok_or_else(invalid)?;
    let result: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if !response.ok() && result["status"] != "error" {
        return Err(i18n::fmt(language.tr("The AI server rejected the request (HTTP {status})."), &[("status", &status)]).into());
    }
    Ok(result)
}

async fn prepare_video(url: &str, language: Language) -> Result<String, JsValue> {
    let name = url
        .strip_prefix("/api/v1/range-ai/media/")
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
        .ok_or_else(|| JsValue::from_str(language.tr("Invalid generated video address")))?;
    let file = crate::api::fetch_file(url, Some(format!("ai-video-{name}-clip.mp4"))).await.map_err(|error| {
        log::warn!("range AI media download: {error:?}");
        JsValue::from_str(language.tr("Could not download the generated MP4."))
    })?;
    if !(8.0..=262_144_000.0).contains(&file.size()) {
        return Err(language.tr("The generated MP4 is outside the supported download size.").into());
    }
    let header = JsFuture::from(file.slice_with_f64_and_f64(0.0, 8.0)?.array_buffer()).await?;
    if js_sys::Uint8Array::new(&header).to_vec().get(4..8) != Some(b"ftyp") {
        return Err(language.tr("The generated video is not an MP4.").into());
    }
    let path = if crate::server_storage::enabled() {
        crate::server_storage::upload_media_file(&file).await.map_err(|error| JsValue::from_str(&error))?
    } else {
        let p = crate::fs::register_blob(&file.name(), file.clone().into());
        crate::recovery::keep_media(&p, &file);
        p
    };
    crate::import::prewarm(&path, file.size() as u64).await;
    Ok(path)
}

fn browser_error(error: JsValue, language: Language, fallback: &str) -> String {
    error.as_string().unwrap_or_else(|| {
        log::warn!("range AI browser request: {error:?}");
        language.tr(fallback).to_owned()
    })
}
