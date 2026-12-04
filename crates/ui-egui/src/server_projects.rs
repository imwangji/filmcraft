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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadStage {
    Uploading,
    Importing,
    Done,
    Failed(String),
}

/// One media file upload tracked for the Upload / Import UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadTask {
    pub id: u64,
    pub name: String,
    pub loaded: u64,
    pub total: u64,
    pub stage: UploadStage,
}

impl UploadTask {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            return match self.stage {
                UploadStage::Done => 1.0,
                _ => 0.0,
            };
        }
        (self.loaded as f32 / self.total as f32).clamp(0.0, 1.0)
    }
}

/// Asynchronous results delivered from the web storage hooks back to the UI thread.
pub enum Event {
    Listed(Result<Vec<ServerProject>, String>),
    Created(Result<ServerProject, String>),
    Opened(Result<String, String>),
    Uploaded(Result<Option<String>, String>),
    Deleted { id: String, result: Result<(), String> },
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

    /// Start tracking a new upload task and return its id.
    pub fn begin_upload(&mut self, name: String, total: u64) -> u64 {
        let id = self.next_upload_id;
        self.next_upload_id += 1;
        self.uploads.insert(0, UploadTask { id, name, loaded: 0, total, stage: UploadStage::Uploading });
        if self.uploads.len() > 50 {
            self.uploads.truncate(50);
        }
        id
    }

    /// Update byte progress for an active upload task.
    pub fn update_upload_progress(&mut self, id: u64, loaded: u64, total: u64) {
        if let Some(task) = self.uploads.iter_mut().find(|t| t.id == id) {
            task.loaded = loaded;
            if total > 0 {
                task.total = total;
            }
            if matches!(task.stage, UploadStage::Uploading) && task.total > 0 && task.loaded >= task.total {
                task.stage = UploadStage::Importing;
            }
        }
    }

    /// Mark an upload task stage.
    pub fn set_upload_stage(&mut self, id: u64, stage: UploadStage) {
        if let Some(task) = self.uploads.iter_mut().find(|t| t.id == id) {
            if matches!(stage, UploadStage::Done) && task.total > 0 {
                task.loaded = task.total;
            }
            task.stage = stage;
        }
    }

    /// Whether any upload is currently in flight.
    pub fn has_active_uploads(&self) -> bool {
        self.uploads.iter().any(|t| matches!(t.stage, UploadStage::Uploading | UploadStage::Importing))
    }

    /// Remove finished or failed entries from the upload list.
    pub fn clear_finished_uploads(&mut self) {
        self.uploads.retain(|t| matches!(t.stage, UploadStage::Uploading | UploadStage::Importing));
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
        }
    }
    if should_refresh && app.server_projects.open {
        refresh(app, ctx);
    }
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
}
