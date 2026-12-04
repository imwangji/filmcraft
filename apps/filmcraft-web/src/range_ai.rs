use filmcraft_ui_egui::FilmcraftApp;
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};

pub(crate) fn install_hooks(app: &mut FilmcraftApp) {
    app.hooks.range_ai_request = Some(Box::new(|path, body, delayed, done| {
        spawn_local(async move {
            if delayed {
                crate::fs::sleep(6000).await;
            }
            done(request(&path, body).await.map_err(browser_error));
        });
    }));
    app.hooks.range_ai_media = Some(Box::new(|url, done| {
        spawn_local(async move { done(prepare_video(&url).await.map_err(browser_error)) });
    }));
}

async fn request(path: &str, body: Option<Value>) -> Result<Value, JsValue> {
    let window = web_sys::window().ok_or("Browser window unavailable")?;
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
    let text = JsFuture::from(response.text()?).await?.as_string().ok_or("Invalid AI server response")?;
    let result: Value = serde_json::from_str(&text).map_err(|_| format!("Invalid AI server response (HTTP {}).", response.status()))?;
    if !response.ok() && result["status"] != "error" {
        return Err(format!("The AI server rejected the request (HTTP {}).", response.status()).into());
    }
    Ok(result)
}

async fn prepare_video(url: &str) -> Result<String, JsValue> {
    let name = url
        .strip_prefix("/api/v1/range-ai/media/")
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
        .ok_or("Invalid generated video address")?;
    let file = crate::api::fetch_file(url, Some(format!("ai-video-{name}-clip.mp4"))).await?;
    if !(8.0..=262_144_000.0).contains(&file.size()) {
        return Err("The generated MP4 is outside the supported download size.".into());
    }
    let header = JsFuture::from(file.slice_with_f64_and_f64(0.0, 8.0)?.array_buffer()).await?;
    if js_sys::Uint8Array::new(&header).to_vec().get(4..8) != Some(b"ftyp") {
        return Err("The generated video is not an MP4.".into());
    }
    let path = crate::fs::register_blob(&file.name(), file.clone().into());
    crate::import::prewarm(&path, file.size() as u64).await;
    crate::recovery::keep_media(&path, &file);
    Ok(path)
}

fn browser_error(error: JsValue) -> String {
    error.as_string().or_else(|| error.dyn_ref::<js_sys::Error>().map(|js| js.message().into())).unwrap_or_else(|| "Could not reach the AI server.".into())
}
