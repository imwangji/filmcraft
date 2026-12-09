#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use filmcraft_project::ItemId;
use filmcraft_time::Tick;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(not(target_arch = "wasm32"))]
use ureq::http::Uri;

use crate::FilmcraftApp;

#[derive(Clone, Copy)]
struct Range {
    document: u64,
    sequence: ItemId,
    start: Tick,
    end: Tick,
    width: u32,
    height: u32,
}

impl Range {
    fn current(app: &FilmcraftApp) -> Option<Self> {
        let sequence = app.session.state.active_sequence?;
        let q = app.session.active_sequence()?;
        let start = q.mark_in?;
        let out = q.mark_out?;
        let end = out + q.settings.frame_rate.frame_duration();
        (start >= Tick::ZERO && out >= start && end > start).then_some(Self {
            document: app.session.document_epoch,
            sequence,
            start,
            end,
            width: q.settings.width,
            height: q.settings.height,
        })
    }

    fn still_selected(self, app: &FilmcraftApp) -> bool {
        Self::current(app).is_some_and(|r| {
            (r.document, r.sequence, r.start, r.end, r.width, r.height) == (self.document, self.sequence, self.start, self.end, self.width, self.height)
        })
    }
}

#[derive(Default)]
pub(crate) struct State {
    drafts: [Option<Draft>; 3],
    visible: Option<Tool>,
}

struct Draft {
    range: Range,
    query: String,
    action: Action,
    response: Option<Response>,
    pending: Option<Receiver<Result<WorkerOutput, String>>>,
    error: Option<String>,
    focus_query: bool,
    applied: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Tool {
    Packaging,
    Materials,
    Video,
}

impl Tool {
    const MENU_TOOLS: [Self; 2] = [Self::Materials, Self::Video];

    pub(crate) fn for_command(id: &str) -> Option<Self> {
        match id {
            "timeline.analyzePackaging" | "timeline.rangeAi" => Some(Self::Packaging),
            "timeline.findMatchingMedia" => Some(Self::Materials),
            "timeline.generateAiVideo" => Some(Self::Video),
            _ => None,
        }
    }

    fn menu_id(self) -> &'static str {
        match self {
            Self::Packaging => "timeline.rulerMenu.analyzePackaging",
            Self::Materials => "timeline.rulerMenu.findMatchingMedia",
            Self::Video => "timeline.rulerMenu.generateAiVideo",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Packaging => tl!("Analyze Packaging"),
            Self::Materials => tl!("Find Matching Media"),
            Self::Video => tl!("Generate AI Video"),
        }
    }

    fn query_label(self) -> &'static str {
        match self {
            Self::Packaging => tl!("Dialogue"),
            Self::Materials => tl!("Dialogue or search terms"),
            Self::Video => tl!("Video prompt"),
        }
    }

    fn default_action(self) -> Action {
        match self {
            Self::Packaging => Action::Packaging,
            Self::Materials => Action::Stock,
            Self::Video => Action::Video,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Packaging,
    Stock,
    Web,
    Video,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Packaging => Tool::Packaging.label(),
            Self::Stock => tl!("Search Stock Media"),
            Self::Web => tl!("Search Web"),
            Self::Video => Tool::Video.label(),
        }
    }
}

#[derive(Deserialize)]
struct Card {
    title: String,
    #[serde(default)]
    description: String,
    url: Option<String>,
    preview_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Response {
    Results {
        cards: Vec<Card>,
    },
    Running {
        job_id: String,
    },
    Ready {
        url: String,
        #[cfg(target_arch = "wasm32")]
        media_url: Option<String>,
    },
    Error {
        message: String,
        #[serde(default)]
        retryable: bool,
    },
}

enum WorkerOutput {
    Response(Response),
    File(String),
}

pub(crate) fn menu_items(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let has_range = enabled(&app.session);
    // `Tool::Packaging` is superseded by `panels::ai_advice::menu_item` ("分析包装方案"), which
    // automatically extracts & transcribes audio from the selected clip/I/O range and sends it to
    // 2号AI包装系统 (127.0.0.1:8770) without asking the user to type dialogue manually.
    for tool in Tool::MENU_TOOLS {
        let label = tool.label();
        let response = ui.add_enabled(has_range, egui::Button::new(label)).on_disabled_hover_text(tl!("Set both an In and an Out point."));
        app.auto.add_response(tool.menu_id(), &response, label);
        if response.clicked() && open(app, tool).is_ok() {
            ui.close();
        }
    }
}

pub(crate) fn enabled(session: &filmcraft_engine::Session) -> bool {
    session.active_sequence().is_some_and(|q| matches!((q.mark_in, q.mark_out), (Some(a), Some(b)) if a >= Tick::ZERO && b >= a))
}

pub(crate) fn open(app: &mut FilmcraftApp, tool: Tool) -> Result<(), String> {
    let index = tool as usize;
    if app.range_ai.drafts[index]
        .as_ref()
        .is_some_and(|draft| draft.pending.is_some() || matches!(draft.response, Some(Response::Running { .. })) || draft.range.still_selected(app))
    {
        app.range_ai.visible = Some(tool);
        return Ok(());
    }
    let range = Range::current(app).ok_or_else(|| tl!("Set both an In and an Out point.").to_owned())?;
    let query = app
        .session
        .active_sequence()
        .and_then(|q| {
            q.caption_tracks.iter().filter(|track| track.enabled).find_map(|track| {
                let text = track
                    .captions
                    .iter()
                    .filter(|caption| caption.start < range.end && caption.end() > range.start)
                    .flat_map(filmcraft_project::Caption::plain_lines)
                    .filter(|line| !line.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                (!text.is_empty()).then_some(text)
            })
        })
        .unwrap_or_default();
    app.range_ai.drafts[index] =
        Some(Draft { range, query, action: tool.default_action(), response: None, pending: None, error: None, focus_query: true, applied: false });
    app.range_ai.visible = Some(tool);
    Ok(())
}

/// Open the Generate AI Video dialog directly with a pre-filled visual prompt at `target_tick`
/// (or the current playhead), without requiring the user to set manual In/Out marks first.
pub(crate) fn open_video_with_prompt(app: &mut FilmcraftApp, prompt: &str, target_tick: Option<Tick>, duration_secs: f64) -> Result<(), String> {
    let sequence = app.session.state.active_sequence.ok_or_else(|| tl!("No active sequence.").to_owned())?;
    let q = app.session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
    let start = target_tick.unwrap_or_else(|| app.session.playhead()).max(Tick::ZERO);
    let end = start + Tick::from_seconds_f64(duration_secs.clamp(3.0, 10.0));
    let range = Range { document: app.session.document_epoch, sequence, start, end, width: q.settings.width, height: q.settings.height };
    let index = Tool::Video as usize;
    app.range_ai.drafts[index] = Some(Draft {
        range,
        query: prompt.trim().to_owned(),
        action: Tool::Video.default_action(),
        response: None,
        pending: None,
        error: None,
        focus_query: true,
        applied: false,
    });
    app.range_ai.visible = Some(Tool::Video);
    app.session.set_playhead(start);
    Ok(())
}

pub(crate) fn show(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(tool) = app.range_ai.visible else { return };
    let Some(mut draft) = app.range_ai.drafts[tool as usize].take() else { return };
    if let Some(receiver) = &draft.pending {
        match receiver.try_recv() {
            Ok(result) => {
                draft.pending = None;
                match result {
                    Ok(WorkerOutput::Response(Response::Error { message, retryable })) => {
                        if !retryable {
                            draft.response = None;
                        }
                        draft.error = Some(message);
                    }
                    Err(message) => draft.error = Some(message),
                    Ok(WorkerOutput::Response(response)) => draft.response = Some(response),
                    Ok(WorkerOutput::File(path)) => match place(app, draft.range, &path) {
                        Ok(()) => draft.applied = true,
                        Err(message) => draft.error = Some(format!("{message}\n{path}")),
                    },
                }
            }
            Err(TryRecvError::Disconnected) => {
                draft.pending = None;
                draft.error = Some(tl!("The AI request stopped.").to_owned());
            }
            Err(TryRecvError::Empty) => (),
        }
    }

    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("range-ai")).show(ctx, |ui| {
        ui.set_width(ui.ctx().content_rect().width().clamp(260.0, 640.0) - 32.0);
        ui.heading(tool.label());
        ui.label(format!("{:.3}–{:.3} s", draft.range.start.seconds(), draft.range.end.seconds()));
        let waiting = draft.pending.is_some();
        let running = matches!(draft.response, Some(Response::Running { .. }));
        ui.add_enabled_ui(!waiting && !running, |ui| {
            if matches!(tool, Tool::Materials) {
                let previous = draft.action;
                ui.horizontal_wrapped(|ui| {
                    for (action, label, id) in [(Action::Stock, tl!("Stock Media"), "rangeAi.source.stock"), (Action::Web, tl!("Web"), "rangeAi.source.web")] {
                        let response = ui.radio_value(&mut draft.action, action, label);
                        app.auto.add_response(id, &response, label);
                    }
                });
                if previous != draft.action {
                    draft.response = None;
                    draft.error = None;
                }
            }

            let query_label = tool.query_label();
            let label = ui.label(query_label);
            let text = egui::TextEdit::multiline(&mut draft.query).desired_rows(3).desired_width(f32::INFINITY).show(ui);
            let response = egui::Response::clone(&text.response).labelled_by(label.id);
            app.auto.add_response("rangeAi.query", &text.response, query_label);
            if draft.focus_query {
                response.request_focus();
                draft.focus_query = false;
            }
            let text = draft.query.trim();
            let accept = !text.is_empty() && text.chars().count() <= 500;
            let label = draft.action.label();
            let button = ui.add_enabled(accept, egui::Button::new(label)).on_disabled_hover_text(tl!("Enter a shorter request before continuing."));
            app.auto.add_response("rangeAi.submit", &button, label);
            if button.clicked() {
                draft.response = None;
                draft.error = None;
                draft.applied = false;
                let request = json!({
                    "action": draft.action,
                    "query": text,
                    "range": {
                        "in_seconds": draft.range.start.seconds(),
                        "end_seconds": draft.range.end.seconds(),
                        "width": draft.range.width,
                        "height": draft.range.height
                    }
                });
                draft.request(app, ctx, "/v1/range-ai".into(), Some(request), false);
            }
        });

        if waiting {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tl!("Waiting for the AI server…"));
            });
        }
        if let Some(error) = &draft.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }

        match &draft.response {
            Some(Response::Results { cards }) => {
                if cards.is_empty() {
                    ui.label(tl!("No results found."));
                }
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    for (index, card) in cards.iter().enumerate() {
                        ui.separator();
                        ui.strong(&card.title);
                        if !card.description.is_empty() {
                            ui.label(&card.description);
                        }
                        ui.horizontal(|ui| {
                            draw_link(app, ui, card.url.as_deref(), tl!("Open Source"), &format!("rangeAi.result.{index}.source"));
                            draw_link(app, ui, card.preview_url.as_deref(), tl!("Open Preview"), &format!("rangeAi.result.{index}.preview"));
                        });
                    }
                });
            }
            Some(Response::Running { job_id }) => {
                ui.label(tl!("The video is being generated."));
                if !waiting && draft.error.is_none() {
                    let path = format!("/v1/range-ai/jobs/{job_id}");
                    draft.request(app, ctx, path, None, true);
                } else if !waiting {
                    let label = tl!("Check Video Status");
                    let button = ui.button(label);
                    app.auto.add_response("rangeAi.checkVideo", &button, label);
                    if button.clicked() {
                        let path = format!("/v1/range-ai/jobs/{job_id}");
                        draft.error = None;
                        draft.request(app, ctx, path, None, false);
                    }
                }
            }
            Some(Response::Ready { url, .. }) => {
                draw_link(app, ui, Some(url), tl!("Open Preview"), "rangeAi.video.preview");
                if draft.applied {
                    ui.label(tl!("Video placed on the timeline."));
                } else {
                    let source = placement_source(app, draft.response.as_ref());
                    let label = tl!("Place on a New Video Track");
                    let button = ui
                        .add_enabled(!waiting && source.is_some() && draft.range.still_selected(app), egui::Button::new(label))
                        .on_disabled_hover_text(crate::i18n::t(PLACEMENT_HINT));
                    app.auto.add_response("rangeAi.place", &button, label);
                    if button.clicked()
                        && let Some(source) = source
                    {
                        draft.error = None;
                        draft.load_media(app, ctx, source);
                    }
                }
            }
            _ => {}
        }
        let label = tl!("Close");
        let button = ui.button(label);
        app.auto.add_response("rangeAi.close", &button, label);
        close = button.clicked();
    });
    if close || modal.should_close() {
        app.range_ai.visible = None;
    }
    app.range_ai.drafts[tool as usize] = Some(draft);
}

impl Draft {
    #[cfg(not(target_arch = "wasm32"))]
    fn request(&mut self, _app: &FilmcraftApp, ctx: &egui::Context, path: String, mut body: Option<Value>, delayed: bool) {
        if let Some(body) = &mut body {
            body["project_id"] = json!(std::env::var("FILMCRAFT_AI_PROJECT_ID").ok());
            body["editor_id"] = json!(std::env::var("FILMCRAFT_AI_EDITOR_ID").ok());
        }
        self.start(ctx, move || {
            if delayed {
                std::thread::sleep(Duration::from_secs(6));
            }
            let method = if body.is_some() { "POST" } else { "GET" };
            gateway(method, &path, body.as_ref()).map(WorkerOutput::Response)
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn load_media(&mut self, _app: &FilmcraftApp, ctx: &egui::Context, (url, folder): PlacementSource) {
        self.start(ctx, move || download(&url, &folder).map(|path| WorkerOutput::File(path.to_string_lossy().into_owned())));
    }

    #[cfg(target_arch = "wasm32")]
    fn request(&mut self, app: &FilmcraftApp, ctx: &egui::Context, path: String, body: Option<Value>, delayed: bool) {
        if let Some(request) = &app.hooks.range_ai_request {
            let done = self.completion(ctx);
            request(
                path,
                body,
                delayed,
                Box::new(move |result| {
                    let decoded = result.and_then(|value| serde_json::from_value(value).map_err(|_| tl!("Invalid response from the AI server.").to_owned()));
                    done(decoded.and_then(validate_response).map(WorkerOutput::Response));
                }),
            );
        } else {
            self.error = Some(tl!("This FilmCraft site does not provide an AI server.").to_owned());
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn load_media(&mut self, app: &FilmcraftApp, ctx: &egui::Context, source: PlacementSource) {
        if let Some(load) = &app.hooks.range_ai_media {
            let done = self.completion(ctx);
            load(source, Box::new(move |result| done(result.map(WorkerOutput::File))));
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn completion(&mut self, ctx: &egui::Context) -> impl FnOnce(Result<WorkerOutput, String>) + 'static + use<> {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(rx);
        move |result| {
            let _ = tx.send(result);
            ctx.request_repaint();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start(&mut self, ctx: &egui::Context, work: impl FnOnce() -> Result<WorkerOutput, String> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new().name("filmcraft-range-ai".into()).spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        }) {
            Ok(_) => self.pending = Some(rx),
            Err(e) => self.error = Some(e.to_string()),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
type PlacementSource = (String, PathBuf);
#[cfg(target_arch = "wasm32")]
type PlacementSource = String;

#[cfg(not(target_arch = "wasm32"))]
fn placement_source(app: &FilmcraftApp, response: Option<&Response>) -> Option<PlacementSource> {
    let Response::Ready { url } = response? else { return None };
    let folder = Path::new(app.session.path.as_deref()?).parent()?.join("FilmCraft AI Media");
    Some((url.clone(), folder))
}

#[cfg(target_arch = "wasm32")]
fn placement_source(app: &FilmcraftApp, response: Option<&Response>) -> Option<PlacementSource> {
    app.hooks.range_ai_media.as_ref()?;
    let Response::Ready { media_url, .. } = response? else { return None };
    media_url.clone()
}

#[cfg(not(target_arch = "wasm32"))]
const PLACEMENT_HINT: &str = "Save the project and keep the original In and Out points to place the video.";
#[cfg(target_arch = "wasm32")]
const PLACEMENT_HINT: &str = "Keep the original In and Out points to place the video.";

#[cfg(not(target_arch = "wasm32"))]
fn web_uri(url: &str) -> Option<Uri> {
    let uri = url.parse::<Uri>().ok()?;
    let authority = uri.authority()?;
    let local = matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (matches!(uri.scheme_str(), Some("https")) || (local && uri.scheme_str() == Some("http"))).then_some(())?;
    (!authority.as_str().contains('@')).then_some(uri)
}

fn link_allowed(url: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    return web_uri(url).is_some();
    #[cfg(target_arch = "wasm32")]
    return url.starts_with("/api/v1/range-ai/packaging/") || filmcraft_project::marker_web_url(url).is_some();
}

fn draw_link(app: &mut FilmcraftApp, ui: &mut egui::Ui, url: Option<&str>, label: &str, id: &str) {
    if let Some(url) = url.filter(|url| link_allowed(url)) {
        let response = ui.hyperlink_to(label, url);
        app.auto.add_response(id, &response, label);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(std::sync::Arc::new(rustls_rustcrypto::provider()))
                .build(),
        )
        .timeout_global(Some(Duration::from_secs(45)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

#[cfg(not(target_arch = "wasm32"))]
fn gateway(method: &str, path: &str, request: Option<&Value>) -> Result<Response, String> {
    let url = std::env::var("FILMCRAFT_AI_URL").unwrap_or_else(|_| "http://127.0.0.1:8875".into());
    let uri = web_uri(&format!("{}{path}", url.trim_end_matches('/'))).ok_or_else(|| tl!("The AI server URL must use HTTPS or loopback HTTP.").to_owned())?;
    let agent = http();
    let token = std::env::var("FILMCRAFT_AI_TOKEN").unwrap_or_default();
    let connect = || tl!("Could not reach the AI server. Check the server address and connection.").to_owned();
    let response = if method == "POST" {
        let mut call = agent.post(uri).header("Content-Type", "application/json");
        if !token.is_empty() {
            call = call.header("Authorization", format!("Bearer {token}"));
        }
        call.send(serde_json::to_vec(&request).map_err(|e| e.to_string())?).map_err(|_| connect())?
    } else {
        let mut call = agent.get(uri);
        if !token.is_empty() {
            call = call.header("Authorization", format!("Bearer {token}"));
        }
        call.call().map_err(|_| connect())?
    };
    let code = response.status();
    let bytes = response.into_body().with_config().limit(1_048_576).read_to_vec().map_err(|_| connect())?;
    let result: Response = serde_json::from_slice(&bytes).map_err(|_| format!("{} ({code})", tl!("Invalid response from the AI server.")))?;
    if !code.is_success() && !matches!(result, Response::Error { .. }) {
        return Err(format!("{} ({code})", tl!("The AI server rejected the request.")));
    }
    validate_response(result)
}

fn validate_response(result: Response) -> Result<Response, String> {
    match &result {
        Response::Running { job_id }
            if job_id.is_empty() || job_id.len() > 64 || !job_id.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_') =>
        {
            Err(tl!("The AI server returned an invalid video job ID.").to_owned())
        }
        _ => Ok(result),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn download(url: &str, folder: &Path) -> Result<PathBuf, String> {
    const LIMIT: u64 = 250 * 1024 * 1024;
    let error = || tl!("Could not download the generated MP4.").to_owned();
    let uri = web_uri(url).ok_or_else(error)?;
    let response = http().get(uri).call().map_err(|_| error())?;
    if !response.status().is_success() {
        return Err(error());
    }
    let mut body = response.into_body().into_reader().take(LIMIT + 1);
    let mut header = [0; 8];
    body.read_exact(&mut header).map_err(|_| error())?;
    if &header[4..] != b"ftyp" {
        return Err(error());
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let path = folder.join(format!("ai-video-{stamp}-clip.mp4"));
    let partial = path.with_extension("part");
    let mut file = std::fs::File::create_new(&partial).map_err(|e| e.to_string())?;
    let save = (|| -> std::io::Result<()> {
        file.write_all(&header)?;
        let size = std::io::copy(&mut body, &mut file)? + header.len() as u64;
        if size > LIMIT {
            return Err(std::io::Error::other(tl!("The generated MP4 exceeds the download limit.")));
        }
        drop(file);
        std::fs::rename(&partial, &path)
    })();
    if let Err(e) = save {
        let _ = std::fs::remove_file(&partial);
        return Err(e.to_string());
    }
    Ok(path)
}

fn place(app: &mut FilmcraftApp, range: Range, path: &str) -> Result<(), String> {
    if !range.still_selected(app) {
        return Err(tl!("The active In/Out range changed.").to_owned());
    }
    app.session
        .edit_group("Place Generated Video", |session| {
            let result = session.execute("file.import", json!({"paths": [path]}))?;
            let item = result["items"][0]
                .as_u64()
                .ok_or_else(|| filmcraft_engine::EngineError::Other(tl!("The generated video could not be imported.").to_owned()))?;
            session.execute(
                "timeline.place",
                json!({
                    "item": item,
                    "track": "new",
                    "time": range.start.0,
                    "duration": (range.end - range.start).0,
                    "video": true,
                    "audio": false
                }),
            )?;
            Ok(())
        })
        .map_err(|error| error.to_string())
}
