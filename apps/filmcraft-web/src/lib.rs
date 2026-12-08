//! FilmCraft in the browser.
//!
//! The same engine and egui UI as the desktop app, compiled to `wasm32-unknown-unknown` and run
//! by eframe's web runner on WebGPU (WebGL2 fallback). What the desktop shell gets from the OS,
//! this crate gets from the browser:
//!
//! | Desktop | Web ([module]) |
//! |---|---|
//! | file system ([`filmcraft_engine::FsServices`]) | virtual file table of `File`/`Blob`s with chunked range reads, downloads ([`fs`]) |
//! | file dialogs (rfd) | `<input type=file>` / File System Access pickers, drag-and-drop ([`import`]) |
//! | auto-save + recovery journal (data dir) | OPFS snapshot + media copies ([`recovery`], [`opfs`]) |
//! | cpal audio output | WebAudio `AudioWorklet`, played-frame clock ([`audio`]) |
//! | VideoToolbox… | WebCodecs `VideoDecoder` ([`webcodecs`]) |
//! | frame worker threads | cooperative frame queue pumped between UI frames (`FrameServer::pump`) |
//! | TCP control channel / MCP | `window.filmcraft` JavaScript API ([`api`]) |
//!
//! Everything here is `wasm32`-only; on other targets the crate is empty.
#![cfg(target_arch = "wasm32")]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

pub mod api;
pub mod audio;
pub mod decoder_pool;
pub mod download_pacing;
pub mod folder_import;
pub mod fs;
pub mod host;
pub mod hostmode;
pub mod import;
mod lookahead;
pub mod lookahead_policy;
pub mod opfs;
pub mod proxy_cache;
mod range_ai;
pub mod recovery;
pub mod recovery_policy;
pub mod scrub_policy;
pub mod server_autosave;
mod server_storage;
pub mod webcodecs;

use std::cell::RefCell;
use std::sync::Arc;

use filmcraft_engine::Session;
use filmcraft_ui_egui::FilmcraftApp;
use filmcraft_ui_egui::i18n::{self, Language};
use serde_json::json;
use wasm_bindgen::prelude::*;

/// Work for the UI thread with access to the app (posted by async tasks and the JS API).
pub type Action = Box<dyn FnOnce(&mut WebApp, &egui::Context)>;

thread_local! {
    static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
    static CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
    static INFO: RefCell<serde_json::Value> = const { RefCell::new(serde_json::Value::Null) };
}

/// Run `f` on the UI thread at the next frame.
pub fn post(f: impl FnOnce(&mut WebApp, &egui::Context) + 'static) {
    ACTIONS.with(|a| a.borrow_mut().push(Box::new(f)));
    repaint();
}

/// Ask for a UI frame.
pub fn repaint() {
    CTX.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            c.request_repaint();
        }
    });
}

/// Give a host that builds its own [`WebApp`] the egui context that [`post`] and [`repaint`] wake.
/// [`start`] calls it; an embedding app that runs `WebApp` in its own eframe runner calls it once
/// from its app creator, or posted actions and JS API requests wait for the next input event.
pub fn set_context(ctx: egui::Context) {
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
}

/// Environment facts reported by `filmcraft.info()` (backend, isolation, codecs…).
pub fn set_info(key: &str, v: serde_json::Value) {
    INFO.with(|i| {
        let mut i = i.borrow_mut();
        if !i.is_object() {
            *i = json!({});
        }
        i[key] = v;
    });
}

pub fn info() -> serde_json::Value {
    INFO.with(|i| i.borrow().clone())
}

/// The eframe app: the shared FilmCraft UI plus the web host's per-frame duties.
pub struct WebApp {
    pub app: FilmcraftApp,
    pub audio: Option<audio::Handle>,
    pub autosave: recovery::Autosave,
    pub server_autosave: server_storage::ServerAutosave,
    pub lookahead: lookahead::Lookahead,
    /// The host bridge in host mode (`?host=parent` / `data-host="page"`): written files go to
    /// the host instead of downloads, it hears about unsaved changes, and it opens the files it
    /// sends.
    pub host: Option<host::Bridge>,
}

impl eframe::App for WebApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, raw_input);
    }

    /// Hidden logic pass: host actions, app logic, API replies, jobs, host saves and dirty reports, audio, autosave, then IME reset; it does not draw UI.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let actions = ACTIONS.with(|a| std::mem::take(&mut *a.borrow_mut()));
        for f in actions {
            f(self, ctx);
        }
        self.app.logic_inner(ctx);
        // exports advance between frames (no threads)
        if self.app.session.pump_jobs(std::time::Duration::from_millis(30)) {
            ctx.request_repaint();
        }
        // In host mode: files written this frame (commands, exports) go to the host, and it
        // hears when unsaved changes appear or go away.
        if let Some(host) = &self.host {
            host.sync(&self.app.session);
        }
        if let Some(a) = &self.audio {
            a.pump();
        }
        if self.app.majitv && !self.app.session.prefs.media.enable_proxies {
            self.app.server_projects.set_original_streaming(fs::remote_inflight() > 0);
        } else if self.app.server_projects.original_cache.caching || self.app.server_projects.original_cache.streaming {
            server_storage::cancel_original_cache();
            self.app.server_projects.finish_original_caching();
        }
        self.lookahead.tick(&self.app);
        self.server_autosave.tick(&mut self.app, ctx);
        self.autosave.tick(&self.app.session, ctx);
        self.app.finish_ime_reset_logic(ctx);
        filmcraft_ui_egui::framework::close_path(ctx, &mut self.app);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.app.ui(ui, frame);
    }
}

fn query_flag(name: &str) -> bool {
    web_sys::window().and_then(|w| w.location().search().ok()).and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok()).is_some_and(|p| p.has(name))
}

/// Entry point (called by the page's bootstrap script once the wasm module is instantiated).
#[wasm_bindgen]
pub async fn start(canvas_id: String) -> Result<(), JsValue> {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    let t0 = web_time::Instant::now();
    let doc = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
    let canvas: web_sys::HtmlCanvasElement = doc.get_element_by_id(&canvas_id).ok_or("no canvas")?.dyn_into()?;
    let majitv = canvas.get_attribute("data-filmcraft-edition").as_deref() == Some("majitv");
    let interface_language = canvas.get_attribute("data-interface-language").as_deref().and_then(Language::parse);
    if let Some(url) = canvas.get_attribute("data-chinese-font") {
        let file = api::fetch_file(&url, Some("Noto Sans SC Medium".to_owned())).await?;
        let bytes = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await?;
        filmcraft_ui_egui::i18n::configure_web_chinese_font(js_sys::Uint8Array::new(&bytes).to_vec());
    }
    if let Some(url) = canvas.get_attribute("data-chinese-font-bold") {
        let file = api::fetch_file(&url, Some("Noto Sans SC Bold".to_owned())).await?;
        let bytes = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await?;
        filmcraft_ui_egui::i18n::configure_web_chinese_bold_font(js_sys::Uint8Array::new(&bytes).to_vec());
    }

    // Host modes (`craft-web-host`): `?host=parent`, a same-origin page framing FilmCraft in an
    // `<iframe>`, opens files in it and stores what it saves (`host`); unframed there is no parent,
    // so that URL on its own stays the normal app with downloads. `data-host="page"` on the canvas
    // opts a page in instead: it runs FilmCraft in its own document and talks over DOM
    // `CustomEvent`s on the canvas. In host mode the host sends the document to edit, so no demo
    // project opens and nothing from an earlier visit is recovered.
    let host = host::Bridge::connect(&canvas);
    let in_host_mode = host.is_some();

    let isolated = js_sys::Reflect::get(&js_sys::global(), &"crossOriginIsolated".into()).ok().and_then(|v| v.as_bool()).unwrap_or(false);
    // Frame rendering runs cooperatively on this thread. wasm threads need a cross-origin
    // isolated page *and* a build with atomics (nightly `build-std`); this build has none.
    set_info("crossOriginIsolated", json!(isolated));
    set_info("threads", json!(false));
    set_info("frameWorkers", json!("cooperative"));
    set_info("opfs", json!(opfs::available()));

    // Media kept in OPFS by earlier sessions come back under their paths (recovery).
    let restored = if !in_host_mode && opfs::available() && !query_flag("fresh") { recovery::restore_media().await } else { 0 };
    let recovered = if in_host_mode || query_flag("fresh") || query_flag("norecover") || (majitv && !query_flag("recover")) {
        None
    } else {
        if majitv {
            server_storage::sync_server_files_for_startup().await;
        }
        recovery::load_snapshot().await
    };
    webcodecs::probe().await;

    api::install()?;
    import::install_drop_handlers()?;

    let demo = !majitv && !in_host_mode && !query_flag("empty");
    let mut web_options = eframe::WebOptions::default();
    // `?webgl`: WebGL2 only. The page reloads with it when starting on WebGPU fails (an adapter
    // whose device can't be created, a driver the browser rejects…); see `index.html`.
    if query_flag("webgl")
        && let eframe::egui_wgpu::WgpuSetup::CreateNew(c) = &mut web_options.wgpu_options.wgpu_setup
    {
        c.instance_descriptor.backends = eframe::wgpu::Backends::GL;
    }
    let runner = eframe::WebRunner::new();
    let host_for_app = host.clone();
    let started = runner
        .start(
            canvas,
            web_options,
            Box::new(move |cc| {
                filmcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
                filmcraft_ui_egui::install_ime_reset_callbacks(&cc.egui_ctx);
                set_context(cc.egui_ctx.clone());
                let ctx = cc.egui_ctx.clone();
                fs::set_on_data(move || ctx.request_repaint());
                // Host mode: written files (saved projects, exports, …) are handed to the host
                // instead of downloading, and it opens the files it sends. Otherwise the app
                // offers what it writes as a browser download.
                match &host_for_app {
                    Some(bridge) => bridge.install(),
                    None => {
                        fs::set_on_write(|path, data| {
                            if server_storage::enabled() && server_storage::parse_server_project_path(path).is_some() {
                                server_storage::save_project_to_server(path.to_owned(), data.to_vec());
                                return;
                            }
                            if let Err(e) = fs::download(path, data) {
                                log::warn!("download {path}: {e:?}");
                            }
                        });
                    }
                }
                webcodecs::install();
                let mut session = Session::new(Arc::new(fs::WebServices));
                if let Some(language) = interface_language {
                    session.prefs.general.interface_language = language.code().to_owned();
                }
                let mut toast = None;
                let mut recovered_opened = false;
                if let Some((name, bytes)) = recovered {
                    let path = format!("/recovered/{name}");
                    fs::put(&path, bytes);
                    match session.execute("file.open", json!({"path": path})) {
                        Ok(_) => {
                            // the recovered changes are unsaved
                            session.saved_revision = 0;
                            recovered_opened = true;
                            toast = Some(i18n::fmt(interface_language.unwrap_or_default().tr("Recovered unsaved changes to {name}"), &[("name", &name)]));
                        }
                        Err(e) => log::warn!("recovery failed: {e}"),
                    }
                } else if demo {
                    let _ = session.execute("file.openDemoProject", json!({}));
                }
                let mut app = FilmcraftApp::new(session);
                app.majitv = majitv && !in_host_mode;
                import::install_hooks(&mut app);
                range_ai::install_hooks(&mut app);
                if app.majitv {
                    app.session.prefs.media.enable_proxies = true;
                    app.session.media.set_use_proxies(true);
                    server_storage::install_hooks(&mut app);
                    server_storage::install_unload_flush();
                    app.show_panel(filmcraft_ui_egui::dock::PanelKind::AiAdvice);
                    if !recovered_opened {
                        app.server_projects.open = true;
                    }
                }
                // Settings ▸ General ▸ Interface Language ▸ System Language (#218): the browser's languages.
                app.hooks.system_languages =
                    Some(Box::new(|| web_sys::window().map(|w| w.navigator().languages().iter().filter_map(|v| v.as_string()).collect()).unwrap_or_default()));
                let (tx, rx) = std::sync::mpsc::channel();
                api::set_sender(tx);
                app = app.with_control(rx);
                if let Some(t) = toast {
                    app.status(t);
                }
                let backend = cc.wgpu_render_state.as_ref().map(|rs| rs.adapter.get_info().backend);
                set_info("backend", json!(backend.map(|b| format!("{b:?}"))));
                // The GPU compositor needs float render targets everywhere: WebGPU only (WebGL2
                // composites on the CPU).
                if let Some(rs) = cc.wgpu_render_state.clone()
                    && backend == Some(eframe::wgpu::Backend::BrowserWebGpu)
                    && !query_flag("cpu")
                {
                    app.set_wgpu(rs);
                    set_info("compositor", json!("gpu"));
                } else {
                    set_info("compositor", json!("cpu"));
                }
                let audio = audio::Handle::new();
                if let Some(a) = &audio {
                    app.audio = Some(Box::new(a.clone()));
                }
                set_info("audio", json!(audio.is_some()));
                set_info("restoredMedia", json!(restored));
                Ok(Box::new(WebApp {
                    app,
                    audio,
                    autosave: recovery::Autosave::default(),
                    server_autosave: server_storage::ServerAutosave::default(),
                    lookahead: lookahead::Lookahead::default(),
                    host: host_for_app,
                }))
            }),
        )
        .await;
    // Ready only once the runner is up: starting can still fail after the app is made.
    if let Some(bridge) = &host {
        match &started {
            Ok(()) => bridge.post_ready(),
            Err(e) => bridge.post_failed(&e.as_string().unwrap_or_else(|| format!("{e:?}"))),
        }
    }
    started?;
    set_info("startupMs", json!(t0.elapsed().as_secs_f64() * 1000.0));
    // keep the runner alive for the page's lifetime
    std::mem::forget(runner);
    if let Some(el) = doc.get_element_by_id("loading") {
        el.remove();
    }
    Ok(())
}
