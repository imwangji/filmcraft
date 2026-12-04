//! Server-backed project chooser for the MAJI TV web edition.
//!
//! Projects (`.fcproj`) and media files are stored in separate directories on the server.
//! This screen lets the user browse and open server projects, create a new server project,
//! or upload an existing `.fcproj` file to the server before entering the editor.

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

/// Asynchronous results delivered from the web storage hooks back to the UI thread.
pub enum Event {
    Listed(Result<Vec<ServerProject>, String>),
    Created(Result<ServerProject, String>),
    Opened(Result<String, String>),
    Uploaded(Result<Option<String>, String>),
    Deleted { id: String, result: Result<(), String> },
}

/// State of the server project chooser page.
pub struct State {
    pub open: bool,
    pub projects: Vec<ServerProject>,
    pub loading: bool,
    pub busy: Option<String>,
    pub error: Option<String>,
    pub new_name: String,
    pub confirm_delete: Option<String>,
    pub initialized: bool,
    events: Arc<Mutex<Vec<Event>>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            projects: Vec::new(),
            loading: false,
            busy: None,
            error: None,
            new_name: String::new(),
            confirm_delete: None,
            initialized: false,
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
}

/// Open the server project chooser and refresh the project list.
pub fn open_hub(app: &mut FilmcraftApp, ctx: &egui::Context) {
    app.server_projects.open = true;
    app.server_projects.error = None;
    app.server_projects.confirm_delete = None;
    refresh(app, ctx);
}

/// Close the project chooser and return to the active project.
pub fn close_hub(app: &mut FilmcraftApp) {
    app.server_projects.open = false;
    app.server_projects.confirm_delete = None;
}

/// Request a fresh project list from the server.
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
    let raw = app.server_projects.new_name.trim();
    let name = if raw.is_empty() { tl!("Untitled").to_owned() } else { raw.to_owned() };
    app.server_projects.busy = Some(tl!("Creating project on server…").to_owned());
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
    app.server_projects.busy = Some(tl!("Uploading project to server…").to_owned());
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

/// Apply completed server storage responses during the logic pass.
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
                app.server_projects.open = false;
                let name = project.name.clone();
                app.server_projects.projects.retain(|item| item.id != project.id);
                app.server_projects.projects.insert(0, project);
                app.status(tlf!("Created server project “{name}”", name = name));
            }
            Event::Created(Err(error)) => {
                app.server_projects.busy = None;
                app.server_projects.error = Some(error);
            }
            Event::Opened(Ok(name)) => {
                app.server_projects.busy = None;
                app.server_projects.error = None;
                app.server_projects.open = false;
                app.status(tlf!("Opened server project “{name}”", name = name));
                should_refresh = true;
            }
            Event::Opened(Err(error)) => {
                app.server_projects.busy = None;
                app.server_projects.error = Some(error);
            }
            Event::Uploaded(Ok(Some(name))) => {
                app.server_projects.busy = None;
                app.server_projects.error = None;
                app.server_projects.open = false;
                app.status(tlf!("Uploaded and opened “{name}”", name = name));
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
                app.status(tl!("Deleted project from server").to_owned());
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

/// Draw the MAJI TV startup / server project chooser page.
pub fn show(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    if app.hooks.server_storage.is_none() {
        fallback_chooser(app, ui);
        return;
    }
    if !app.server_projects.initialized {
        refresh(app, ui.ctx());
    }
    let can_return = app.session.document_epoch > 0;
    if can_return && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        close_hub(app);
        return;
    }

    let t = app.tokens;
    let busy = app.server_projects.busy.is_some();
    let max_rect = ui.max_rect();
    let container_width = (max_rect.width() - 48.0).clamp(320.0, 860.0);
    let container_height = (max_rect.height() - 48.0).clamp(260.0, 720.0);
    let container = egui::Rect::from_center_size(max_rect.center(), Vec2::new(container_width, container_height));

    let mut trigger_refresh = false;
    let mut trigger_back = false;
    let mut trigger_create = false;
    let mut trigger_upload = false;
    let mut open_target: Option<(String, String)> = None;
    let mut delete_target: Option<(String, String)> = None;

    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(container).id_salt("server-project-hub").layout(egui::Layout::top_down(egui::Align::Min)));

    // Header row
    child.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new("FilmCraft MAJI TV").font(Tokens::semibold(22.0)).color(t.text));
            ui.label(RichText::new(tl!("Projects and media files are stored separately on the server.")).font(Tokens::ui(12.5)).color(t.text_dim));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if can_return {
                let label = tl!("Back to Editor");
                let back = ui.add_enabled(!busy, egui::Button::new(RichText::new(label).font(Tokens::ui(13.0))));
                app.auto.add("startup.server.back", back.rect, label);
                if back.clicked() {
                    trigger_back = true;
                }
            }
            let label = tl!("Refresh");
            let refresh_btn = ui.add_enabled(!busy && !app.server_projects.loading, egui::Button::new(RichText::new(label).font(Tokens::ui(13.0))));
            app.auto.add("startup.server.refresh", refresh_btn.rect, label);
            if refresh_btn.clicked() {
                trigger_refresh = true;
            }
        });
    });

    child.add_space(16.0);

    // Create & Upload card
    egui::Frame::new().fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(16)).show(
        &mut child,
        |ui| {
            ui.label(RichText::new(tl!("Create or Upload Project")).font(Tokens::semibold(14.0)).color(t.text));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let input_w = (ui.available_width() - 250.0).max(160.0);
                let name_edit = ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut app.server_projects.new_name).desired_width(input_w).hint_text(tl!("Enter new project name…")),
                );
                app.auto.add("startup.server.newName", name_edit.rect, tl!("Enter new project name…"));
                let enter_pressed = name_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let create_label = tl!("New Project");
                let create_btn = ui.add_enabled(
                    !busy,
                    egui::Button::new(RichText::new(create_label).font(Tokens::semibold(13.5)).color(egui::Color32::WHITE))
                        .fill(t.accent)
                        .min_size(Vec2::new(104.0, 32.0)),
                );
                app.auto.add("startup.server.create", create_btn.rect, create_label);
                if create_btn.clicked() || (!busy && enter_pressed) {
                    trigger_create = true;
                }

                let upload_label = tl!("Upload Project…");
                let upload_btn = ui
                    .add_enabled(!busy, egui::Button::new(RichText::new(upload_label).font(Tokens::ui(13.5))).min_size(Vec2::new(124.0, 32.0)))
                    .on_hover_text(tl!("Upload a local .fcproj file to the server"));
                app.auto.add("startup.server.upload", upload_btn.rect, upload_label);
                if upload_btn.clicked() {
                    trigger_upload = true;
                }
            });
        },
    );

    if let Some(message) = app.server_projects.busy.clone().or_else(|| app.server_projects.error.clone()) {
        let is_error = app.server_projects.busy.is_none();
        child.add_space(10.0);
        egui::Frame::new()
            .fill(if is_error { egui::Color32::from_rgb(72, 28, 28) } else { t.header_bg })
            .stroke(Stroke::new(1.0, if is_error { egui::Color32::from_rgb(180, 72, 72) } else { t.separator }))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(12, 8))
            .show(&mut child, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(message).font(Tokens::ui(12.5)).color(if is_error { egui::Color32::from_rgb(255, 200, 196) } else { t.text }));
            });
    }

    child.add_space(12.0);

    // Server projects list card
    egui::Frame::new().fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(16)).show(
        &mut child,
        |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(ui.available_height());
            ui.horizontal(|ui| {
                ui.label(RichText::new(tl!("Server Projects")).font(Tokens::semibold(14.0)).color(t.text));
                ui.label(RichText::new(format!("({})", app.server_projects.projects.len())).font(Tokens::ui(12.5)).color(t.text_dim));
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            if app.server_projects.loading && app.server_projects.projects.is_empty() {
                ui.label(RichText::new(tl!("Loading server projects…")).font(Tokens::ui(13.0)).color(t.text_dim));
            } else if app.server_projects.projects.is_empty() {
                ui.label(
                    RichText::new(tl!("No projects on the server yet. Create a new project or upload an existing .fcproj file."))
                        .font(Tokens::ui(13.0))
                        .color(t.text_dim),
                );
            } else {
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
                                        let meta = format_project_meta(project);
                                        ui.label(RichText::new(meta).font(Tokens::ui(11.5)).color(t.text_dim));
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
        close_hub(app);
    } else if trigger_refresh {
        refresh(app, ui.ctx());
    } else if trigger_create {
        start_create(app, ui.ctx());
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
    let size = if project.has_file { format_bytes(project.bytes) } else { tl!("Not saved yet").to_owned() };
    format!("{when}  ·  {size}")
}

fn format_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 16 && trimmed.as_bytes().get(10) == Some(&b'T') {
        let date = &trimmed[..10];
        let time = &trimmed[11..16];
        return format!("{date} {time} UTC");
    }
    if trimmed.is_empty() { "-".to_owned() } else { trimmed.to_owned() }
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if bytes >= MB {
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
    fn server_hub_lists_projects_and_dispatches_open_and_create() {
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
        // First draw triggers initial refresh.
        ctx.run_ui(egui::RawInput::default(), |ui| show(&mut app, ui)).textures_delta.clear();
        poll(&mut app, &ctx);
        assert_eq!(app.server_projects.projects.len(), 1);
        assert_eq!(app.server_projects.projects[0].name, "Episode 1");
        assert!(app.auto.find("startup.server.create").is_some());
        assert!(app.auto.find("startup.server.upload").is_some());

        // Second draw renders the loaded project row.
        ctx.run_ui(egui::RawInput::default(), |ui| show(&mut app, ui)).textures_delta.clear();
        assert!(app.auto.find("startup.server.open.20261204-175000-a1b2c3d4").is_some());

        // Opening a project closes the hub.
        start_open(&mut app, &ctx, "20261204-175000-a1b2c3d4".into(), "Episode 1".into());
        poll(&mut app, &ctx);
        assert!(!app.server_projects.open);

        // Re-opening hub via file.projectHub works and triggers another refresh.
        crate::menus::invoke(&mut app, &ctx, "file.projectHub", serde_json::json!({})).unwrap();
        assert!(app.server_projects.open);
        poll(&mut app, &ctx);
        assert!(calls.lock().unwrap().iter().filter(|c| c.as_str() == "list").count() >= 2);
    }
}
