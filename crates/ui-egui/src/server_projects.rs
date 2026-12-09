//! Project chooser and upload progress state for the MAJI TV web edition.
//!
//! Keeps the user-facing experience dead simple:
//! - The project page only shows "New Project" and "Open Project".
//! - Creating a project always prompts the user to enter a project name.
//! - Opening a project lists existing projects (leaving the list cleanly empty when none exist).
//! - Media uploads report real-time byte progress for the Import/Upload page.

use std::sync::{Arc, Mutex};

use egui::{CornerRadius, Margin, RichText, Stroke, Vec2};

use crate::FilmcraftApp;
use crate::theme::Tokens;

/// Summary of one project stored on the server.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerProject {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub has_file: bool,
    #[serde(default)]
    pub virtual_path: String,
}

/// Which sub-view the project page is currently showing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HubView {
    /// Just the two primary buttons: "New Project" and "Open Project".
    #[default]
    Home,
    /// Prompt asking the user to enter a name for the new project.
    Create,
    /// List of existing projects to open (empty space when none exist).
    Open,
}

/// Live stage of a media upload.
#[derive(Clone, Debug, PartialEq)]
pub enum UploadStage {
    /// Waiting in line behind earlier files in the same batch.
    Queued,
    Uploading,
    /// Generating the server-side 720p fluent editing proxy (`0.0..=1.0`).
    Optimizing(f32),
    Importing,
    Done,
    Failed(String),
}

/// One media file upload tracked for the Upload / Import UI and blocking modal.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadTask {
    pub id: u64,
    pub name: String,
    pub loaded: u64,
    pub total: u64,
    pub stage: UploadStage,
    /// Bound project item id once imported; used to prune entries when the user deletes the clip.
    pub item_id: Option<filmcraft_project::ItemId>,
    /// Bound server media path once uploaded; fallback key for project reconciliation.
    pub media_path: Option<String>,
}

impl UploadTask {
    pub fn fraction(&self) -> f32 {
        match self.stage {
            UploadStage::Queued => 0.0,
            UploadStage::Optimizing(progress) => progress.clamp(0.0, 1.0),
            UploadStage::Importing | UploadStage::Done => 1.0,
            _ if self.total == 0 => 0.0,
            _ => (self.loaded as f32 / self.total as f32).clamp(0.0, 1.0),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.stage, UploadStage::Queued | UploadStage::Uploading | UploadStage::Optimizing(_) | UploadStage::Importing)
    }
}

/// Live local-caching status shown when the user switches to Original playback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OriginalCacheState {
    pub caching: bool,
    pub streaming: bool,
    pub label: String,
    pub loaded: u64,
    pub total: u64,
    pub error: Option<String>,
}

/// One already-uploaded media file stored on the server for instant cross-project reuse.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct ServerLibraryFile {
    pub id: String,
    pub name: String,
    pub path: String,
    pub url: String,
    pub bytes: u64,
    pub updated_at: String,
    pub referenced: bool,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
}

/// Summary of server disk usage and reusable media files.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct ServerStorageOverview {
    pub files_count: usize,
    pub files_bytes: u64,
    pub proxies_bytes: u64,
    pub total_bytes: u64,
    pub orphan_file_count: usize,
    pub orphan_bytes: u64,
    pub files: Vec<ServerLibraryFile>,
}

/// Asynchronous results delivered from the web storage hooks back to the UI thread.
pub enum Event {
    Listed(Result<Vec<ServerProject>, String>),
    Created(Result<ServerProject, String>),
    Opened(Result<String, String>),
    Uploaded(Result<Option<String>, String>),
    Deleted { id: String, result: Result<(), String> },
    StorageOverview(Result<ServerStorageOverview, String>),
    StorageCleaned(Result<(usize, u64, ServerStorageOverview), String>),
    MediaReused { name: String, result: Result<u64, String> },
}

/// State of the project page and media upload tracker.
pub struct State {
    pub open: bool,
    pub view: HubView,
    pub focus_name_input: bool,
    pub projects: Vec<ServerProject>,
    pub loading: bool,
    pub busy: Option<String>,
    pub error: Option<String>,
    pub new_name: String,
    pub confirm_delete: Option<String>,
    pub initialized: bool,
    pub uploads: Vec<UploadTask>,
    pub original_cache: OriginalCacheState,
    pub library_open: bool,
    pub library_search: String,
    pub library_overview: Option<ServerStorageOverview>,
    pub library_loading: bool,
    pub library_cleanup_confirm: bool,
    pub library_cleaning: bool,
    pub library_importing_id: Option<String>,
    pub library_error: Option<String>,
    /// Project epoch `uploads` belong to; switching/opening another project clears stale rows.
    uploads_project_epoch: u64,
    /// Keeps the blocking overlay visible after a batch finishes with at least one error until dismissed.
    upload_modal_error: bool,
    next_upload_id: u64,
    events: Arc<Mutex<Vec<Event>>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            view: HubView::Home,
            focus_name_input: false,
            projects: Vec::new(),
            loading: false,
            busy: None,
            error: None,
            new_name: String::new(),
            confirm_delete: None,
            initialized: false,
            uploads: Vec::new(),
            original_cache: OriginalCacheState::default(),
            library_open: false,
            library_search: String::new(),
            library_overview: None,
            library_loading: false,
            library_cleanup_confirm: false,
            library_cleaning: false,
            library_importing_id: None,
            library_error: None,
            uploads_project_epoch: 0,
            upload_modal_error: false,
            next_upload_id: 1,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl State {
    fn push(&self, event: Event) {
        if let Ok(mut queue) = self.events.lock() {
            queue.push(event);
        }
    }

    /// Start tracking a new upload task immediately in the `Uploading` stage and return its id.
    pub fn begin_upload(&mut self, name: String, total: u64) -> u64 {
        self.begin_upload_in_stage(name, total, UploadStage::Uploading)
    }

    /// Register a batch item in `Queued` (or `Optimizing`) stage so the blocking modal shows the
    /// full batch without flickering between files. Active tasks are never truncated.
    pub fn begin_upload_in_stage(&mut self, name: String, total: u64, stage: UploadStage) -> u64 {
        let id = self.next_upload_id;
        self.next_upload_id += 1;
        self.uploads.insert(0, UploadTask { id, name, loaded: 0, total, stage, item_id: None, media_path: None });
        const MAX_HISTORY: usize = 500;
        if self.uploads.len() > MAX_HISTORY {
            let mut excess = self.uploads.len() - MAX_HISTORY;
            // Drop oldest finished entries from the tail, never dropping active tasks.
            let mut idx = self.uploads.len();
            while excess > 0 && idx > 0 {
                idx -= 1;
                if !self.uploads[idx].is_active() {
                    self.uploads.remove(idx);
                    excess -= 1;
                }
            }
        }
        id
    }

    /// Bind an upload task to the imported project item and server media path so deleting that
    /// item from the Media Bin automatically removes the corresponding entry from the Upload page.
    pub fn bind_upload_item(&mut self, id: u64, item_id: Option<filmcraft_project::ItemId>, media_path: Option<String>) {
        if let Some(task) = self.uploads.iter_mut().find(|t| t.id == id) {
            if item_id.is_some() {
                task.item_id = item_id;
            }
            if media_path.is_some() {
                task.media_path = media_path;
            }
        }
    }

    /// Update byte progress for an active upload task.
    pub fn update_upload_progress(&mut self, id: u64, loaded: u64, total: u64) {
        if let Some(task) = self.uploads.iter_mut().find(|t| t.id == id) {
            task.loaded = loaded;
            if total > 0 {
                task.total = total;
            }
        }
    }

    /// Mark an upload task stage.
    pub fn set_upload_stage(&mut self, id: u64, stage: UploadStage) {
        if let Some(task) = self.uploads.iter_mut().find(|t| t.id == id) {
            if matches!(stage, UploadStage::Done) && task.total > 0 {
                task.loaded = task.total;
            }
            if matches!(stage, UploadStage::Failed(_)) {
                self.upload_modal_error = true;
            }
            task.stage = stage;
        }
    }

    /// Whether any upload or proxy optimization is currently in flight.
    pub fn has_active_uploads(&self) -> bool {
        self.uploads.iter().any(UploadTask::is_active)
    }

    /// Whether the full-screen blocking upload/optimization overlay should block editing.
    pub fn blocks_editing(&self) -> bool {
        self.has_active_uploads() || self.upload_modal_error
    }

    /// Dismiss the error summary on the blocking upload modal after a failed task.
    pub fn dismiss_upload_modal_error(&mut self) {
        self.upload_modal_error = false;
    }

    /// Remove finished or failed entries from the upload list.
    pub fn clear_finished_uploads(&mut self) {
        self.uploads.retain(UploadTask::is_active);
        self.upload_modal_error = false;
    }

    /// Keep the upload list strictly consistent with the active project's actual media items:
    /// - Switching/opening a different project clears non-active entries from the previous project.
    /// - Deleting an imported media item from the Project Bin immediately removes its `Done` row.
    pub fn reconcile_with_project(&mut self, project_epoch: u64, project: &filmcraft_project::Project) {
        if self.uploads_project_epoch != project_epoch {
            if self.uploads_project_epoch != 0 {
                self.uploads.retain(UploadTask::is_active);
                self.upload_modal_error = false;
            }
            self.uploads_project_epoch = project_epoch;
        }
        self.uploads.retain(|task| {
            if !matches!(task.stage, UploadStage::Done) {
                return true;
            }
            if let Some(item_id) = task.item_id {
                return project.items.contains_key(&item_id);
            }
            if let Some(path) = &task.media_path {
                return project
                    .items
                    .values()
                    .any(|item| item.as_media().is_some_and(|m| matches!(&m.media, filmcraft_project::MediaRef::File { path: p } if p == path)));
            }
            true
        });
    }

    /// Update the active original-media pre-caching progress.
    pub fn set_original_caching(&mut self, label: String, loaded: u64, total: u64) {
        self.original_cache.caching = true;
        self.original_cache.label = label;
        self.original_cache.loaded = loaded;
        self.original_cache.total = total;
        self.original_cache.error = None;
    }

    /// Update whether remote original chunks are actively buffering during Original playback.
    pub fn set_original_streaming(&mut self, streaming: bool) {
        self.original_cache.streaming = streaming;
    }

    /// Clear active original-media caching state.
    pub fn finish_original_caching(&mut self) {
        self.original_cache.caching = false;
        self.original_cache.streaming = false;
        self.original_cache.error = None;
    }

    /// Record an original-media caching failure.
    pub fn fail_original_caching(&mut self, error: String) {
        self.original_cache.caching = false;
        self.original_cache.error = Some(error);
    }
}

/// Collect `/server-files/...` original media paths under the playhead (or in the active sequence /
/// source monitor), paired with their normalized `0.0..=1.0` position for Original pre-caching.
pub fn active_original_targets(app: &FilmcraftApp) -> Vec<(String, f64)> {
    let mut targets: Vec<(String, f64)> = Vec::new();
    let push_item = |targets: &mut Vec<(String, f64)>, item_id: filmcraft_project::ItemId, frac: f64| {
        let Some(item) = app.session.project.item(item_id) else { return };
        let Some(media) = item.as_media() else { return };
        let filmcraft_project::MediaRef::File { path } = &media.media else { return };
        if !path.starts_with("/server-files/") {
            return;
        }
        if !targets.iter().any(|(existing, _)| existing == path) {
            targets.push((path.clone(), frac.clamp(0.0, 1.0)));
        }
    };

    if let Some(seq) = app.session.active_sequence() {
        let playhead = app.session.playhead();
        for track in seq.video_tracks.iter().chain(seq.audio_tracks.iter()) {
            for clip in &track.items {
                if playhead >= clip.start && playhead <= clip.end() {
                    let src_pos = clip.source_in.0.saturating_add(playhead.0.saturating_sub(clip.start.0));
                    let total = app.session.project.item(clip.item).and_then(|i| i.as_media()).map(|m| m.info.duration.0).unwrap_or(0);
                    let frac = if total > 0 { src_pos as f64 / total as f64 } else { 0.0 };
                    push_item(&mut targets, clip.item, frac);
                }
            }
        }
        if targets.is_empty() {
            for track in seq.video_tracks.iter().chain(seq.audio_tracks.iter()) {
                for clip in &track.items {
                    let total = app.session.project.item(clip.item).and_then(|i| i.as_media()).map(|m| m.info.duration.0).unwrap_or(0);
                    let frac = if total > 0 { clip.source_in.0 as f64 / total as f64 } else { 0.0 };
                    push_item(&mut targets, clip.item, frac);
                    if !targets.is_empty() {
                        break;
                    }
                }
                if !targets.is_empty() {
                    break;
                }
            }
        }
    }
    if targets.is_empty()
        && let Some(src_item) = app.session.state.source_item
    {
        let total = app.session.project.item(src_item).and_then(|i| i.as_media()).map(|m| m.info.duration.0).unwrap_or(0);
        let frac = if total > 0 { app.session.state.source_playhead.0 as f64 / total as f64 } else { 0.0 };
        push_item(&mut targets, src_item, frac);
    }
    targets
}

/// Paint a clear caching status pill over the video monitor while Original media is buffering locally.
pub fn draw_original_cache_overlay(app: &mut FilmcraftApp, ui: &mut egui::Ui, video_area: egui::Rect, ctx: &egui::Context) {
    if !app.majitv || app.hooks.server_storage.is_none() || app.session.prefs.media.enable_proxies {
        return;
    }
    let state = app.server_projects.original_cache.clone();
    if !state.caching && !state.streaming && state.error.is_none() {
        return;
    }
    let t = app.tokens;
    let max_w = (video_area.width() - 32.0).clamp(220.0, 420.0);
    let height = if state.caching && state.total > 0 { 68.0 } else { 48.0 };
    let rect = egui::Rect::from_center_size(egui::pos2(video_area.center().x, video_area.min.y + 16.0 + height / 2.0), Vec2::new(max_w, height));
    let mut switch_to_fluent = false;
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt("original-cache-overlay").layout(egui::Layout::top_down(egui::Align::Min)));

    let is_error = state.error.is_some();
    egui::Frame::new()
        .fill(if is_error { egui::Color32::from_rgba_unmultiplied(78, 28, 28, 232) } else { egui::Color32::from_rgba_unmultiplied(22, 24, 28, 230) })
        .stroke(Stroke::new(1.0, if is_error { egui::Color32::from_rgb(200, 84, 80) } else { t.accent }))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .show(&mut child, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let text = if let Some(err) = &state.error {
                    tlf!("Original cache failed: {error}", error = err)
                } else if state.caching && state.total > 0 {
                    let pct = ((state.loaded as f64 / state.total as f64) * 100.0).clamp(0.0, 100.0).round() as u32;
                    tlf!("Caching original {pct}% ({loaded} / {total})…", pct = pct, loaded = format_bytes(state.loaded), total = format_bytes(state.total))
                } else {
                    tl!("Caching original video locally…").to_owned()
                };
                ui.label(RichText::new(text).font(Tokens::semibold(12.5)).color(if is_error {
                    egui::Color32::from_rgb(255, 200, 196)
                } else {
                    egui::Color32::WHITE
                }));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = tl!("Back to Fluent");
                    let btn = ui.button(RichText::new(label).font(Tokens::ui(11.5)));
                    app.auto.add("monitor.originalCache.backToFluent", btn.rect, label);
                    if btn.clicked() {
                        switch_to_fluent = true;
                    }
                });
            });
            if state.caching && state.total > 0 {
                ui.add_space(6.0);
                let frac = (state.loaded as f32 / state.total as f32).clamp(0.0, 1.0);
                let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), egui::Sense::hover());
                ui.painter().rect_filled(bar, 2.5, t.separator);
                ui.painter().rect_filled(egui::Rect::from_min_size(bar.min, Vec2::new(bar.width() * frac, bar.height())), 2.5, t.accent);
            }
        });

    if switch_to_fluent {
        let _ = crate::menus::invoke(app, ctx, "media.toggleProxies", serde_json::json!({"enabled": true}));
    }
}

/// Format a unified status label, text color, and progress bar color for an upload task so
/// every entry point (full-screen blocking overlay and Upload Media page) stays 100% consistent.
pub fn upload_task_status_and_color(task: &UploadTask, t: Tokens) -> (String, egui::Color32, egui::Color32) {
    let fraction = task.fraction();
    match &task.stage {
        UploadStage::Queued => (tl!("Waiting in queue…").to_owned(), t.text_dim, t.accent),
        UploadStage::Uploading => {
            let pct = (fraction * 100.0).round() as u32;
            let text = if task.total > 0 {
                tlf!("Uploading {pct}% ({loaded} / {total})", pct = pct, loaded = format_bytes(task.loaded), total = format_bytes(task.total))
            } else {
                tl!("Uploading…").to_owned()
            };
            (text, t.text_dim, t.accent)
        }
        UploadStage::Optimizing(progress) => {
            let pct = (progress.clamp(0.0, 1.0) * 100.0).round() as u32;
            (tlf!("Optimizing smooth playback {pct}%…", pct = pct), t.accent, t.accent)
        }
        UploadStage::Importing => (tl!("Importing into project…").to_owned(), t.text_dim, t.accent),
        UploadStage::Done => (tl!("Uploaded and optimized").to_owned(), egui::Color32::from_rgb(138, 224, 164), egui::Color32::from_rgb(76, 175, 110)),
        UploadStage::Failed(err) => (tlf!("Upload failed: {error}", error = err), egui::Color32::from_rgb(255, 160, 154), egui::Color32::from_rgb(220, 86, 82)),
    }
}

/// Order all tasks shown in the blocking upload/optimization modal:
/// currently processing (`Uploading` / `Optimizing` / `Importing`) first, then `Queued`,
/// then `Failed`, then `Done`, preserving relative order inside each group with no item cap.
pub fn modal_upload_tasks(uploads: &[UploadTask], active: bool) -> Vec<UploadTask> {
    let mut tasks: Vec<UploadTask> = uploads.iter().filter(|task| if active { true } else { matches!(task.stage, UploadStage::Failed(_)) }).cloned().collect();
    tasks.sort_by_key(|task| match task.stage {
        UploadStage::Uploading | UploadStage::Optimizing(_) | UploadStage::Importing => 0u8,
        UploadStage::Queued => 1u8,
        UploadStage::Failed(_) => 2u8,
        UploadStage::Done => 3u8,
    });
    tasks
}

/// Draw a full-screen blocking modal whenever MAJI TV media is uploading or optimizing so the
/// user cannot drag unoptimized media onto the timeline, regardless of which entry point started it.
pub fn draw_upload_blocking_overlay(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if !app.majitv || !app.server_projects.blocks_editing() {
        return;
    }
    let active = app.server_projects.has_active_uploads();
    if active {
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
    }
    let t = app.tokens;
    let screen = ctx.content_rect();
    let tasks = modal_upload_tasks(&app.server_projects.uploads, active);
    let total_count = tasks.len();
    let done_count = tasks.iter().filter(|task| matches!(task.stage, UploadStage::Done)).count();
    let mut dismiss = false;

    // Layer 1: full-screen scrim in its own Area so it blocks background clicks/drags without
    // interfering with ScrollArea wheel or scrollbar drag events inside the modal card.
    egui::Area::new(egui::Id::unique("majitv-upload-blocking-scrim")).order(egui::Order::Foreground).fixed_pos(screen.min).interactable(true).show(ctx, |ui| {
        let (bg_rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
        ui.painter().rect_filled(bg_rect, 0.0, egui::Color32::from_rgba_unmultiplied(10, 12, 16, 195));
    });

    let card_w = (screen.width() - 48.0).clamp(360.0, 620.0);
    let max_card_h = (screen.height() * 0.78).clamp(240.0, (screen.height() - 64.0).max(240.0));
    let desired_h = 152.0 + tasks.len() as f32 * 64.0 + if active { 0.0 } else { 42.0 };
    let card_h = desired_h.clamp(210.0, max_card_h);
    let list_h = (card_h - 104.0 - if active { 0.0 } else { 42.0 }).max(96.0);

    // Layer 2: centered modal card in a separate Foreground Area painted on top of the scrim.
    egui::Area::new(egui::Id::unique("majitv-upload-blocking-card"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_CENTER)
        .fixed_pos(screen.center())
        .interactable(true)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(t.panel_bg)
                .stroke(Stroke::new(1.0, if active { t.accent } else { egui::Color32::from_rgb(200, 84, 80) }))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(22, 18))
                .show(ui, |ui| {
                    ui.set_width(card_w - 44.0);
                    let title = if active { tl!("Uploading and Optimizing Media") } else { tl!("Some Media Could Not Be Processed") };
                    let subtitle = if active {
                        tl!("Editing is paused until upload and optimization finish.")
                    } else {
                        tl!("Check the errors below, then continue editing.")
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).font(Tokens::semibold(17.0)).color(t.text));
                        if active && total_count > 0 {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(tlf!("Completed {done} / {total}", done = done_count, total = total_count))
                                        .font(Tokens::semibold(13.0))
                                        .color(t.accent),
                                );
                            });
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(RichText::new(subtitle).font(Tokens::ui(12.5)).color(t.text_dim));
                    ui.add_space(12.0);

                    let sb_vis = if tasks.len() > 5 {
                        egui::scroll_area::ScrollBarVisibility::AlwaysVisible
                    } else {
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded
                    };
                    egui::ScrollArea::vertical()
                        .id_salt("majitv-upload-modal-scroll")
                        .max_height(list_h)
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(sb_vis)
                        .show(ui, |ui| {
                            for task in &tasks {
                                let (status_text, text_color, bar_color) = upload_task_status_and_color(task, t);
                                let fraction = task.fraction();
                                egui::Frame::new()
                                    .fill(t.control_surface)
                                    .stroke(Stroke::new(1.0, t.separator))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(&task.name).font(Tokens::semibold(13.0)).color(t.text));
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                ui.label(RichText::new(&status_text).font(Tokens::ui(12.0)).color(text_color));
                                            });
                                        });
                                        ui.add_space(6.0);
                                        let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), egui::Sense::hover());
                                        ui.painter().rect_filled(bar_rect, 3.0, t.separator);
                                        let fill_w = match task.stage {
                                            UploadStage::Done | UploadStage::Importing => bar_rect.width(),
                                            _ => bar_rect.width() * fraction,
                                        };
                                        if fill_w > 0.0 {
                                            ui.painter().rect_filled(
                                                egui::Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, bar_rect.height())),
                                                3.0,
                                                bar_color,
                                            );
                                        }
                                    });
                                ui.add_space(6.0);
                            }
                        });

                    if !active {
                        ui.add_space(10.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = tl!("OK");
                            let btn = ui.add(egui::Button::new(RichText::new(label).font(Tokens::semibold(13.0)).color(egui::Color32::WHITE)).fill(t.accent));
                            app.auto.add("uploadModal.dismiss", btn.rect, label);
                            if btn.clicked() {
                                dismiss = true;
                            }
                        });
                    }
                });
        });

    if dismiss {
        app.server_projects.dismiss_upload_modal_error();
    }
}

/// Open the project chooser at the simple Home view ("New Project" / "Open Project").
pub fn open_hub(app: &mut FilmcraftApp, ctx: &egui::Context) {
    app.server_projects.open = true;
    app.server_projects.view = HubView::Home;
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    refresh(app, ctx);
}

/// Open the project chooser directly to the New Project naming view.
pub fn open_create(app: &mut FilmcraftApp) {
    app.server_projects.open = true;
    app.server_projects.view = HubView::Create;
    app.server_projects.focus_name_input = true;
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
}

/// Open the project chooser directly to the Open Project list.
pub fn open_list(app: &mut FilmcraftApp, ctx: &egui::Context) {
    app.server_projects.open = true;
    app.server_projects.view = HubView::Open;
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    refresh(app, ctx);
}

/// Close the project chooser and return to the active project.
pub fn close_hub(app: &mut FilmcraftApp) {
    app.server_projects.open = false;
    app.server_projects.view = HubView::Home;
    app.server_projects.confirm_delete = None;
    app.server_projects.error = None;
}

/// Request a fresh project list from the backend.
pub fn refresh(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(storage) = app.hooks.server_storage.as_ref() else {
        return;
    };
    app.server_projects.initialized = true;
    app.server_projects.loading = true;
    app.server_projects.error = None;
    let events = app.server_projects.events.clone();
    let wake = ctx.clone();
    (storage.list_projects)(Box::new(move |result| {
        if let Ok(mut queue) = events.lock() {
            queue.push(Event::Listed(result));
        }
        wake.request_repaint();
    }));
}

fn start_create(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(storage) = app.hooks.server_storage.as_ref() else {
        return;
    };
    if app.server_projects.busy.is_some() {
        return;
    }
    let name = app.server_projects.new_name.trim().to_owned();
    if name.is_empty() {
        app.server_projects.error = Some(tl!("Please enter a project name.").to_owned());
        app.server_projects.focus_name_input = true;
        return;
    }
    app.server_projects.busy = Some(tl!("Creating project…").to_owned());
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    let events = app.server_projects.events.clone();
    let wake = ctx.clone();
    (storage.create_project)(
        name,
        Box::new(move |result| {
            if let Ok(mut queue) = events.lock() {
                queue.push(Event::Created(result));
            }
            wake.request_repaint();
        }),
    );
}

fn start_open(app: &mut FilmcraftApp, ctx: &egui::Context, project_id: String, name: String) {
    let Some(storage) = app.hooks.server_storage.as_ref() else {
        return;
    };
    if app.server_projects.busy.is_some() {
        return;
    }
    app.server_projects.busy = Some(tlf!("Opening “{name}”…", name = name));
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    let events = app.server_projects.events.clone();
    let wake = ctx.clone();
    (storage.open_project)(
        project_id,
        Box::new(move |result| {
            if let Ok(mut queue) = events.lock() {
                queue.push(Event::Opened(result));
            }
            wake.request_repaint();
        }),
    );
}

fn start_upload(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(storage) = app.hooks.server_storage.as_ref() else {
        return;
    };
    if app.server_projects.busy.is_some() {
        return;
    }
    app.server_projects.busy = Some(tl!("Importing project…").to_owned());
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    let events = app.server_projects.events.clone();
    let wake = ctx.clone();
    (storage.upload_project)(Box::new(move |result| {
        if let Ok(mut queue) = events.lock() {
            queue.push(Event::Uploaded(result));
        }
        wake.request_repaint();
    }));
}

fn start_delete(app: &mut FilmcraftApp, ctx: &egui::Context, project_id: String, name: String) {
    let Some(storage) = app.hooks.server_storage.as_ref() else {
        return;
    };
    if app.server_projects.busy.is_some() {
        return;
    }
    app.server_projects.busy = Some(tlf!("Deleting “{name}”…", name = name));
    app.server_projects.error = None;
    let events = app.server_projects.events.clone();
    let wake = ctx.clone();
    let id = project_id.clone();
    (storage.delete_project)(
        project_id,
        Box::new(move |result| {
            if let Ok(mut queue) = events.lock() {
                queue.push(Event::Deleted { id, result });
            }
            wake.request_repaint();
        }),
    );
}

/// Apply completed project storage responses during the logic pass.
pub fn poll(app: &mut FilmcraftApp, ctx: &egui::Context) {
    app.server_projects.reconcile_with_project(app.session.document_epoch, &app.session.project);
    let drained: Vec<Event> = match app.server_projects.events.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => return,
    };
    let mut should_refresh = false;
    for event in drained {
        match event {
            Event::Listed(Ok(list)) => {
                app.server_projects.loading = false;
                app.server_projects.projects = list;
            }
            Event::Listed(Err(error)) => {
                app.server_projects.loading = false;
                app.server_projects.error = Some(error);
            }
            Event::Created(Ok(project)) => {
                app.server_projects.busy = None;
                app.server_projects.error = None;
                app.server_projects.new_name.clear();
                app.server_projects.view = HubView::Home;
                app.server_projects.open = false;
                let name = project.name.clone();
                app.server_projects.projects.retain(|item| item.id != project.id);
                app.server_projects.projects.insert(0, project);
                app.status(tlf!("Created project “{name}”", name = name));
            }
            Event::Created(Err(error)) => {
                app.server_projects.busy = None;
                app.server_projects.error = Some(error);
            }
            Event::Opened(Ok(name)) => {
                app.server_projects.busy = None;
                app.server_projects.error = None;
                app.server_projects.view = HubView::Home;
                app.server_projects.open = false;
                app.status(tlf!("Opened project “{name}”", name = name));
                should_refresh = true;
            }
            Event::Opened(Err(error)) => {
                app.server_projects.busy = None;
                app.server_projects.error = Some(error);
            }
            Event::Uploaded(Ok(Some(name))) => {
                app.server_projects.busy = None;
                app.server_projects.error = None;
                app.server_projects.view = HubView::Home;
                app.server_projects.open = false;
                app.status(tlf!("Opened project “{name}”", name = name));
                should_refresh = true;
            }
            Event::Uploaded(Ok(None)) => {
                app.server_projects.busy = None;
            }
            Event::Uploaded(Err(error)) => {
                app.server_projects.busy = None;
                app.server_projects.error = Some(error);
            }
            Event::Deleted { id, result: Ok(()) } => {
                app.server_projects.busy = None;
                app.server_projects.confirm_delete = None;
                app.server_projects.projects.retain(|item| item.id != id);
                app.status(tl!("Deleted project").to_owned());
            }
            Event::Deleted { result: Err(error), .. } => {
                app.server_projects.busy = None;
                app.server_projects.confirm_delete = None;
                app.server_projects.error = Some(error);
            }
            Event::StorageOverview(Ok(overview)) => {
                app.server_projects.library_loading = false;
                app.server_projects.library_error = None;
                app.server_projects.library_overview = Some(overview);
            }
            Event::StorageOverview(Err(error)) => {
                app.server_projects.library_loading = false;
                app.server_projects.library_error = Some(error);
            }
            Event::StorageCleaned(Ok((removed, freed, overview))) => {
                app.server_projects.library_cleaning = false;
                app.server_projects.library_cleanup_confirm = false;
                app.server_projects.library_error = None;
                app.server_projects.library_overview = Some(overview);
                app.status(tlf!("Cleaned {count} unused media files ({size} freed).", count = removed, size = format_bytes(freed)));
            }
            Event::StorageCleaned(Err(error)) => {
                app.server_projects.library_cleaning = false;
                app.server_projects.library_cleanup_confirm = false;
                app.server_projects.library_error = Some(error);
            }
            Event::MediaReused { name, result: Ok(_) } => {
                app.server_projects.library_importing_id = None;
                app.status(tlf!("Imported existing media “{name}” into project.", name = name));
            }
            Event::MediaReused { result: Err(error), .. } => {
                app.server_projects.library_importing_id = None;
                app.server_projects.library_error = Some(error);
            }
        }
    }
    if should_refresh && app.server_projects.open {
        refresh(app, ctx);
    }
}

/// Request fresh disk usage and reusable media file list from the MAJI TV host.
pub fn refresh_library_overview(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    app.server_projects.library_loading = true;
    app.server_projects.library_error = None;
    let events = app.server_projects.events.clone();
    let ctx_clone = ctx.clone();
    hook(
        "storage-overview".to_owned(),
        serde_json::json!({}),
        Box::new(move |result| {
            let parsed = result.and_then(|v| serde_json::from_value::<ServerStorageOverview>(v).map_err(|e| e.to_string()));
            if let Ok(mut q) = events.lock() {
                q.push(Event::StorageOverview(parsed));
            }
            ctx_clone.request_repaint();
        }),
    );
}

/// Clean up unreferenced orphan media files on the server.
pub fn cleanup_unused_media(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    app.server_projects.library_cleaning = true;
    app.server_projects.library_error = None;
    let events = app.server_projects.events.clone();
    let ctx_clone = ctx.clone();
    hook(
        "storage-cleanup".to_owned(),
        serde_json::json!({"include_proxies": false}),
        Box::new(move |result| {
            let parsed = result.and_then(|v| {
                let removed = v.get("removed_files").and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
                let freed = v.get("freed_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);
                let stats_val = v.get("stats").cloned().unwrap_or_else(|| serde_json::json!({}));
                let overview = serde_json::from_value::<ServerStorageOverview>(stats_val).map_err(|e| e.to_string())?;
                Ok((removed, freed, overview))
            });
            if let Ok(mut q) = events.lock() {
                q.push(Event::StorageCleaned(parsed));
            }
            ctx_clone.request_repaint();
        }),
    );
}

/// Reuse an already-uploaded server file in the active project with zero re-upload time.
pub fn reuse_server_file(app: &mut FilmcraftApp, ctx: &egui::Context, file: &ServerLibraryFile) {
    let Some(hook) = &app.hooks.import_server_media else {
        app.server_projects.library_error = Some(tl!("This build does not support instant media reuse.").to_owned());
        return;
    };
    app.server_projects.library_importing_id = Some(file.id.clone());
    app.server_projects.library_error = None;
    let events = app.server_projects.events.clone();
    let ctx_clone = ctx.clone();
    let name = file.name.clone();
    let req = crate::hooks::ServerMediaImport {
        virtual_path: file.path.clone(),
        file_url: file.url.clone(),
        bytes: file.bytes,
        proxy_path: (!file.proxy_path.is_empty()).then(|| file.proxy_path.clone()),
        proxy_url: (!file.proxy_url.is_empty()).then(|| file.proxy_url.clone()),
        proxy_bytes: file.proxy_bytes,
        bin_path: Vec::new(),
    };
    hook(
        req,
        Box::new(move |result| {
            if let Ok(mut q) = events.lock() {
                q.push(Event::MediaReused { name, result });
            }
            ctx_clone.request_repaint();
        }),
    );
}

/// Push an event directly (used by external hooks or tests).
pub fn push_event(app: &FilmcraftApp, event: Event) {
    app.server_projects.push(event);
}

/// Draw the MAJI TV startup / project page.
pub fn show(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    if app.hooks.server_storage.is_none() {
        fallback_chooser(app, ui);
        return;
    }
    if !app.server_projects.initialized {
        refresh(app, ui.ctx());
    }
    let can_return = app.session.document_epoch > 0;
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        match app.server_projects.view {
            HubView::Home if can_return => {
                close_hub(app);
                return;
            }
            HubView::Create | HubView::Open => {
                app.server_projects.view = HubView::Home;
                app.server_projects.error = None;
                app.server_projects.confirm_delete = None;
                return;
            }
            HubView::Home => {}
        }
    }

    match app.server_projects.view {
        HubView::Home => show_home(app, ui, can_return),
        HubView::Create => show_create(app, ui),
        HubView::Open => show_open(app, ui),
    }
}

fn show_home(app: &mut FilmcraftApp, ui: &mut egui::Ui, can_return: bool) {
    let t = app.tokens;
    let center = ui.max_rect().center();
    let width = (ui.available_width() - 32.0).clamp(180.0, 260.0);

    let new_rect = egui::Rect::from_center_size(center + egui::vec2(0.0, -28.0), egui::vec2(width, 44.0));
    let new_label = tl!("New Project");
    let new_btn = ui.put(new_rect, egui::Button::new(RichText::new(new_label).font(Tokens::semibold(16.0)).color(egui::Color32::WHITE)).fill(t.accent));
    app.auto.add("startup.server.newProject", new_btn.rect, new_label);
    if new_btn.clicked() {
        app.server_projects.view = HubView::Create;
        app.server_projects.focus_name_input = true;
        app.server_projects.error = None;
    }

    let open_rect = egui::Rect::from_center_size(center + egui::vec2(0.0, 28.0), egui::vec2(width, 44.0));
    let open_label = tl!("Open Project");
    let open_btn = ui.put(open_rect, egui::Button::new(RichText::new(open_label).font(Tokens::semibold(16.0))));
    app.auto.add("startup.server.openProject", open_btn.rect, open_label);
    if open_btn.clicked() {
        app.server_projects.view = HubView::Open;
        app.server_projects.error = None;
        app.server_projects.confirm_delete = None;
        refresh(app, ui.ctx());
    }

    if can_return {
        let back_rect = egui::Rect::from_center_size(center + egui::vec2(0.0, 84.0), egui::vec2(width, 34.0));
        let back_label = tl!("Back to Editor");
        let back_btn = ui.put(back_rect, egui::Button::new(RichText::new(back_label).font(Tokens::ui(13.5))));
        app.auto.add("startup.server.back", back_btn.rect, back_label);
        if back_btn.clicked() {
            close_hub(app);
        }
    }
}

fn show_create(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let t = app.tokens;
    let busy = app.server_projects.busy.is_some();
    let max_rect = ui.max_rect();
    let box_width = (max_rect.width() - 48.0).clamp(280.0, 420.0);
    let box_height = 200.0;
    let container = egui::Rect::from_center_size(max_rect.center(), Vec2::new(box_width, box_height));

    let mut trigger_create = false;
    let mut trigger_cancel = false;

    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(container).id_salt("server-project-create").layout(egui::Layout::top_down(egui::Align::Min)));

    egui::Frame::new().fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(20)).show(
        &mut child,
        |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(tl!("New Project")).font(Tokens::semibold(18.0)).color(t.text));
            ui.add_space(14.0);
            ui.label(RichText::new(tl!("Project Name")).font(Tokens::ui(13.0)).color(t.text_dim));
            ui.add_space(6.0);

            let name_edit = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.server_projects.new_name).desired_width(ui.available_width()).hint_text(tl!("Enter project name…")),
            );
            app.auto.add("startup.server.newName", name_edit.rect, tl!("Enter project name…"));
            if app.server_projects.focus_name_input {
                name_edit.request_focus();
                app.server_projects.focus_name_input = false;
            }
            if !app.server_projects.new_name.trim().is_empty() && app.server_projects.error.is_some() {
                app.server_projects.error = None;
            }
            let enter_pressed = (name_edit.lost_focus() || name_edit.has_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter));

            if let Some(message) = app.server_projects.busy.clone().or_else(|| app.server_projects.error.clone()) {
                let is_error = app.server_projects.busy.is_none();
                ui.add_space(8.0);
                ui.label(RichText::new(message).font(Tokens::ui(12.0)).color(if is_error { egui::Color32::from_rgb(255, 160, 154) } else { t.text_dim }));
            }

            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_submit = !busy && !app.server_projects.new_name.trim().is_empty();
                let ok_label = tl!("Create");
                let ok_btn = ui.add_enabled(
                    can_submit,
                    egui::Button::new(RichText::new(ok_label).font(Tokens::semibold(13.5)).color(egui::Color32::WHITE))
                        .fill(t.accent)
                        .min_size(Vec2::new(88.0, 32.0)),
                );
                app.auto.add("startup.server.create", ok_btn.rect, ok_label);
                if ok_btn.clicked() || (!busy && enter_pressed) {
                    trigger_create = true;
                }

                let cancel_label = tl!("Cancel");
                let cancel_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(cancel_label).font(Tokens::ui(13.5))).min_size(Vec2::new(76.0, 32.0)));
                app.auto.add("startup.server.cancelCreate", cancel_btn.rect, cancel_label);
                if cancel_btn.clicked() {
                    trigger_cancel = true;
                }
            });
        },
    );

    if trigger_cancel {
        app.server_projects.view = HubView::Home;
        app.server_projects.error = None;
    } else if trigger_create {
        start_create(app, ui.ctx());
    }
}

fn show_open(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let t = app.tokens;
    let busy = app.server_projects.busy.is_some();
    let max_rect = ui.max_rect();
    let box_width = (max_rect.width() - 48.0).clamp(320.0, 640.0);
    let box_height = (max_rect.height() - 64.0).clamp(260.0, 560.0);
    let container = egui::Rect::from_center_size(max_rect.center(), Vec2::new(box_width, box_height));

    let mut trigger_back = false;
    let mut trigger_upload = false;
    let mut open_target: Option<(String, String)> = None;
    let mut delete_target: Option<(String, String)> = None;

    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(container).id_salt("server-project-open").layout(egui::Layout::top_down(egui::Align::Min)));

    egui::Frame::new().fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(20)).show(
        &mut child,
        |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(ui.available_height());

            ui.horizontal(|ui| {
                ui.label(RichText::new(tl!("Open Project")).font(Tokens::semibold(18.0)).color(t.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let back_label = tl!("Back");
                    let back_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(back_label).font(Tokens::ui(13.0))));
                    app.auto.add("startup.server.openBack", back_btn.rect, back_label);
                    if back_btn.clicked() {
                        trigger_back = true;
                    }
                    let upload_label = tl!("Import Local Project…");
                    let upload_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(upload_label).font(Tokens::ui(13.0))));
                    app.auto.add("startup.server.upload", upload_btn.rect, upload_label);
                    if upload_btn.clicked() {
                        trigger_upload = true;
                    }
                });
            });

            if let Some(message) = app.server_projects.busy.clone().or_else(|| app.server_projects.error.clone()) {
                let is_error = app.server_projects.busy.is_none();
                ui.add_space(8.0);
                ui.label(RichText::new(message).font(Tokens::ui(12.5)).color(if is_error { egui::Color32::from_rgb(255, 160, 154) } else { t.text_dim }));
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);

            // Empty area when there are no projects yet.
            if !app.server_projects.projects.is_empty() {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let projects = app.server_projects.projects.clone();
                    for (index, project) in projects.iter().enumerate() {
                        let bg = if index % 2 == 0 { t.control_surface } else { t.row_alt };
                        egui::Frame::new()
                            .fill(bg)
                            .stroke(Stroke::new(1.0, t.separator))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new(&project.name).font(Tokens::semibold(14.0)).color(t.text));
                                        ui.label(RichText::new(format_project_meta(project)).font(Tokens::ui(11.5)).color(t.text_dim));
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let confirming = app.server_projects.confirm_delete.as_deref() == Some(project.id.as_str());
                                        if confirming {
                                            let cancel_label = tl!("Cancel");
                                            let cancel_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(cancel_label).font(Tokens::ui(12.5))));
                                            app.auto.add(&format!("startup.server.cancelDelete.{}", project.id), cancel_btn.rect, cancel_label);
                                            if cancel_btn.clicked() {
                                                app.server_projects.confirm_delete = None;
                                            }
                                            let confirm_label = tl!("Confirm Delete");
                                            let confirm_btn = ui.add_enabled(
                                                !busy,
                                                egui::Button::new(RichText::new(confirm_label).font(Tokens::ui(12.5)).color(egui::Color32::WHITE))
                                                    .fill(egui::Color32::from_rgb(176, 54, 54)),
                                            );
                                            app.auto.add(&format!("startup.server.confirmDelete.{}", project.id), confirm_btn.rect, confirm_label);
                                            if confirm_btn.clicked() {
                                                delete_target = Some((project.id.clone(), project.name.clone()));
                                            }
                                        } else {
                                            let del_label = tl!("Delete");
                                            let del_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(del_label).font(Tokens::ui(12.5))));
                                            app.auto.add(&format!("startup.server.delete.{}", project.id), del_btn.rect, del_label);
                                            if del_btn.clicked() {
                                                app.server_projects.confirm_delete = Some(project.id.clone());
                                            }
                                            let open_label = tl!("Open");
                                            let open_btn = ui.add_enabled(
                                                !busy,
                                                egui::Button::new(RichText::new(open_label).font(Tokens::semibold(13.0)).color(egui::Color32::WHITE))
                                                    .fill(t.accent)
                                                    .min_size(Vec2::new(72.0, 28.0)),
                                            );
                                            app.auto.add(&format!("startup.server.open.{}", project.id), open_btn.rect, open_label);
                                            if open_btn.clicked() {
                                                open_target = Some((project.id.clone(), project.name.clone()));
                                            }
                                        }
                                    });
                                });
                            });
                        ui.add_space(6.0);
                    }
                });
            }
        },
    );

    if trigger_back {
        app.server_projects.view = HubView::Home;
        app.server_projects.error = None;
        app.server_projects.confirm_delete = None;
    } else if trigger_upload {
        start_upload(app, ui.ctx());
    } else if let Some((id, name)) = open_target {
        start_open(app, ui.ctx(), id, name);
    } else if let Some((id, name)) = delete_target {
        start_delete(app, ui.ctx(), id, name);
    }
}

fn fallback_chooser(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let center = ui.max_rect().center();
    let width = (ui.available_width() - 32.0).clamp(1.0, 260.0);
    let actions = [("file.newProject", tl!("New Project"), -25.0), ("file.open", tl!("Open Project"), 25.0)];
    for (command, label, y) in actions {
        let rect = egui::Rect::from_center_size(center + egui::vec2(0.0, y), egui::vec2(width, 40.0));
        let button = egui::Button::new(RichText::new(label).font(Tokens::semibold(16.0)));
        let response = ui.put(rect, button);
        app.auto.add(&format!("startup.{command}"), response.rect, label);
        if response.clicked() {
            let params = if command == "file.newProject" { serde_json::json!({"name": tl!("Untitled")}) } else { serde_json::json!({}) };
            app.ui.status.clear();
            if let Err(error) = crate::menus::invoke(app, ui.ctx(), command, params) {
                app.status(error);
            }
        }
    }
    if !app.ui.status.is_empty() {
        let rect = egui::Rect::from_center_size(center + egui::vec2(0.0, 76.0), egui::vec2(ui.available_width() - 32.0, 40.0));
        ui.put(rect, egui::Label::new(RichText::new(&app.ui.status).color(app.tokens.text_dim)));
    }
}

fn format_project_meta(project: &ServerProject) -> String {
    let when = format_timestamp(&project.updated_at);
    if project.has_file { format!("{when}  ·  {}", format_bytes(project.bytes)) } else { when }
}

fn format_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 16 && trimmed.as_bytes().get(10) == Some(&b'T') {
        let date = &trimmed[..10];
        let time = &trimmed[11..16];
        return format!("{date} {time}");
    }
    if trimmed.is_empty() { "-".to_owned() } else { trimmed.to_owned() }
}

/// Format a byte count for display in project and upload rows.
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::hooks::ServerStorageHooks;

    #[test]
    fn simple_project_hub_prompts_for_name_and_lists_projects_in_open_view() {
        let mut app = FilmcraftApp::new(filmcraft_engine::Session::default());
        app.majitv = true;
        app.server_projects.open = true;

        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let list_calls = calls.clone();
        let create_calls = calls.clone();
        let open_calls = calls.clone();
        let upload_calls = calls.clone();
        let delete_calls = calls.clone();

        app.hooks.server_storage = Some(ServerStorageHooks {
            list_projects: Box::new(move |done| {
                list_calls.lock().unwrap().push("list".into());
                done(Ok(vec![ServerProject {
                    id: "20261204-175000-a1b2c3d4".into(),
                    name: "Episode 1".into(),
                    created_at: "2026-12-04T09:50:00Z".into(),
                    updated_at: "2026-12-04T10:15:00Z".into(),
                    bytes: 4096,
                    has_file: true,
                    virtual_path: "/server-projects/20261204-175000-a1b2c3d4/Episode 1.fcproj".into(),
                }]));
            }),
            create_project: Box::new(move |name, done| {
                create_calls.lock().unwrap().push(format!("create:{name}"));
                done(Ok(ServerProject {
                    id: "20261204-180000-deadbeef".into(),
                    name,
                    created_at: "2026-12-04T10:00:00Z".into(),
                    updated_at: "2026-12-04T10:00:00Z".into(),
                    bytes: 128,
                    has_file: true,
                    virtual_path: "/server-projects/20261204-180000-deadbeef/New.fcproj".into(),
                }));
            }),
            open_project: Box::new(move |id, done| {
                open_calls.lock().unwrap().push(format!("open:{id}"));
                done(Ok("Episode 1".into()));
            }),
            upload_project: Box::new(move |done| {
                upload_calls.lock().unwrap().push("upload".into());
                done(Ok(None));
            }),
            delete_project: Box::new(move |id, done| {
                delete_calls.lock().unwrap().push(format!("delete:{id}"));
                done(Ok(()));
            }),
            prepare_original: Box::new(|_| {}),
        });

        let ctx = egui::Context::default();
        // Home view only exposes New Project and Open Project.
        ctx.run_ui(egui::RawInput::default(), |ui| show(&mut app, ui)).textures_delta.clear();
        poll(&mut app, &ctx);
        assert!(app.auto.find("startup.server.newProject").is_some());
        assert!(app.auto.find("startup.server.openProject").is_some());
        assert!(app.auto.find("startup.server.open.20261204-175000-a1b2c3d4").is_none());

        // Create view refuses empty name, accepts named project.
        open_create(&mut app);
        ctx.run_ui(egui::RawInput::default(), |ui| show(&mut app, ui)).textures_delta.clear();
        start_create(&mut app, &ctx);
        assert!(app.server_projects.error.is_some());
        app.server_projects.new_name = "第一期".into();
        start_create(&mut app, &ctx);
        poll(&mut app, &ctx);
        assert!(!app.server_projects.open);
        assert!(calls.lock().unwrap().iter().any(|c| c == "create:第一期"));

        // Open view shows existing projects.
        open_list(&mut app, &ctx);
        poll(&mut app, &ctx);
        ctx.run_ui(egui::RawInput::default(), |ui| show(&mut app, ui)).textures_delta.clear();
        assert!(app.auto.find("startup.server.open.20261204-175000-a1b2c3d4").is_some());

        // Upload task progress tracks bytes cleanly.
        let uid = app.server_projects.begin_upload("clip.mp4".into(), 1000);
        app.server_projects.update_upload_progress(uid, 500, 1000);
        assert!((app.server_projects.uploads[0].fraction() - 0.5).abs() < 0.001);
        app.server_projects.set_upload_stage(uid, UploadStage::Done);
        assert!(!app.server_projects.has_active_uploads());
    }

    #[test]
    fn blocking_overlay_stays_active_through_upload_optimize_and_import_and_syncs_deletion() {
        let mut project = filmcraft_project::Project::new("Demo");
        let kind = filmcraft_project::ItemKind::AdjustmentLayer {
            width: 1280,
            height: 720,
            rate: filmcraft_time::FrameRate::FPS_30,
            duration: filmcraft_time::Tick::from_seconds_f64(1.0),
        };
        let kept_id = project.add_item("keep.mp4", filmcraft_project::Label::Iris, kind.clone(), None);
        let removed_id = project.add_item("remove.mp4", filmcraft_project::Label::Iris, kind, None);

        let mut st = State::default();
        st.reconcile_with_project(1, &project);

        let u_keep = st.begin_upload_in_stage("keep.mp4".into(), 1000, UploadStage::Queued);
        let u_rem = st.begin_upload_in_stage("remove.mp4".into(), 2000, UploadStage::Queued);
        assert!(st.has_active_uploads());
        assert!(st.blocks_editing());

        st.set_upload_stage(u_keep, UploadStage::Uploading);
        st.update_upload_progress(u_keep, 1000, 1000);
        assert!(st.blocks_editing());
        st.set_upload_stage(u_keep, UploadStage::Optimizing(0.4));
        assert!(st.blocks_editing());
        st.set_upload_stage(u_keep, UploadStage::Importing);
        assert!(st.blocks_editing());
        st.bind_upload_item(u_keep, Some(kept_id), Some("/server-files/id-keep/keep.mp4".into()));
        st.set_upload_stage(u_keep, UploadStage::Done);
        // Second file is still queued, so editing remains blocked.
        assert!(st.blocks_editing());

        st.bind_upload_item(u_rem, Some(removed_id), Some("/server-files/id-rem/remove.mp4".into()));
        st.set_upload_stage(u_rem, UploadStage::Done);
        assert!(!st.has_active_uploads());
        assert!(!st.blocks_editing());
        assert_eq!(st.uploads.len(), 2);

        // Deleting `removed_id` from the Media Bin immediately prunes its completed row.
        project.items.remove(&removed_id);
        st.reconcile_with_project(1, &project);
        assert_eq!(st.uploads.len(), 1);
        assert_eq!(st.uploads[0].name, "keep.mp4");

        // Switching to another project clears previous project's completed rows.
        st.reconcile_with_project(2, &project);
        assert!(st.uploads.is_empty());

        // Failed upload keeps the modal open until dismissed.
        let u_fail = st.begin_upload("broken.mp4".into(), 100);
        st.set_upload_stage(u_fail, UploadStage::Failed("network".into()));
        assert!(!st.has_active_uploads());
        assert!(st.blocks_editing());
        st.dismiss_upload_modal_error();
        assert!(!st.blocks_editing());
    }

    #[test]
    fn large_folder_batch_is_not_truncated_and_modal_surfaces_active_tasks_first() {
        let mut st = State::default();
        let mut ids = Vec::new();
        for i in (0..80).rev() {
            ids.push(st.begin_upload_in_stage(format!("folder/clip_{i:02}.mp4"), 1000, UploadStage::Queued));
        }
        ids.reverse();
        assert_eq!(st.uploads.len(), 80);

        for id in &ids[..10] {
            st.set_upload_stage(*id, UploadStage::Done);
        }
        st.set_upload_stage(ids[10], UploadStage::Optimizing(0.45));

        let ordered = modal_upload_tasks(&st.uploads, true);
        assert_eq!(ordered.len(), 80);
        assert_eq!(ordered[0].id, ids[10]);
        assert!(matches!(ordered[1].stage, UploadStage::Queued));
        assert!(matches!(ordered[79].stage, UploadStage::Done));
    }
}
