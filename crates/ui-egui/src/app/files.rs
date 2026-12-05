use super::{EXPORT_SAVE_DIALOGS, FileDialog, FilmcraftApp, Value, json, panels};

impl FilmcraftApp {
    // ---------------------------------------------------------------- files

    /// Destination of imports started from the currently shown Project panel view.
    pub fn import_bin(&self) -> filmcraft_project::BinId {
        panels::project::view_of(self, panels::project::shown_inst(self)).bin
    }

    pub fn file_dialog(&mut self, id: &str, params: &Value) -> Result<Value, String> {
        match id {
            "file.import" => {
                let exts: Vec<&str> = filmcraft_media::VIDEO_EXTENSIONS
                    .iter()
                    .chain(filmcraft_media::AUDIO_EXTENSIONS)
                    .chain(filmcraft_media::STILL_EXTENSIONS)
                    .chain(&["srt", "vtt", "scc", "edl", "xml", "fcpxml", "otio", "aaf", "omf", "prfpset"])
                    .copied()
                    .collect();
                let bin = params.get("bin").cloned();
                self.pick(FileDialog::open_files(&exts), move |app, paths| {
                    if paths.is_empty() {
                        return Ok(Value::Null);
                    }
                    let bin = bin.unwrap_or_else(|| json!(app.import_bin().0));
                    let r = app.session.execute("file.import", json!({"paths": paths, "bin": bin})).map_err(|e| e.to_string());
                    if let Ok(v) = &r {
                        if let Some(errs) = v.get("errors").and_then(Value::as_array)
                            && !errs.is_empty()
                        {
                            app.ui.status = errs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
                        } else if let Some(presets) = v.get("presets").and_then(Value::as_array)
                            && !presets.is_empty()
                        {
                            if !app.ui.expanded_fx.contains(&"Presets".to_string()) {
                                app.ui.expanded_fx.push("Presets".to_string());
                            }
                            app.ui.status = tlf!("Imported {n} preset(s)", n = presets.len());
                        }
                    }
                    r
                })
            }
            "file.importFolder" => {
                if let Some(pick) = self.hooks.pick_import_folder.as_mut() {
                    pick();
                    return Ok(Value::Null);
                }
                let bin = params.get("bin").cloned();
                self.pick(FileDialog::Folder { at: None }, move |app, paths| {
                    let Some(folder) = paths.into_iter().next() else { return Ok(Value::Null) };
                    let root = std::path::PathBuf::from(&folder);
                    let base_bin = bin.as_ref().and_then(Value::as_u64).unwrap_or_else(|| app.import_bin().0);
                    let entries = collect_native_folder(&root);
                    if entries.is_empty() {
                        app.ui.status = tl!("No importable media files were found in the selected folder.").to_owned();
                        return Ok(json!({"items": [], "errors": []}));
                    }
                    let mut total_items = Vec::new();
                    let mut total_errors = Vec::new();
                    for (dirs, file_path) in entries {
                        let target_bin = ensure_native_bin_path(app, base_bin, &dirs);
                        match app.session.execute("file.import", json!({"paths": [file_path], "bin": target_bin})) {
                            Ok(v) => {
                                if let Some(items) = v.get("items").and_then(Value::as_array) {
                                    total_items.extend(items.iter().cloned());
                                }
                                if let Some(errs) = v.get("errors").and_then(Value::as_array) {
                                    total_errors.extend(errs.iter().cloned());
                                }
                            }
                            Err(e) => total_errors.push(json!(e.to_string())),
                        }
                    }
                    if !total_errors.is_empty() {
                        app.ui.status = total_errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
                    }
                    Ok(json!({"items": total_items, "errors": total_errors}))
                })
            }
            // File ▸ Import with Image Sequence: choose the first numbered still
            "file.importImageSequence" => self.pick(FileDialog::open_files(filmcraft_media::STILL_EXTENSIONS), |app, paths| {
                let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
                let r = app.session.execute("file.importImageSequence", json!({"path": path})).map_err(|e| e.to_string());
                if let Err(e) = &r {
                    app.ui.status = e.clone();
                }
                r
            }),
            "file.saveAs" | "file.save" | "file.saveCopy" => {
                let suggested =
                    if id == "file.saveCopy" { format!("{} copy.fcproj", self.session.project.name) } else { format!("{}.fcproj", self.session.project.name) };
                let cmd = if id == "file.saveCopy" { "file.saveCopy" } else { "file.saveAs" };
                self.pick(FileDialog::SaveProject { name: suggested }, move |app, paths| {
                    let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
                    let r = app.session.execute(cmd, json!({"path": path})).map_err(|e| e.to_string());
                    match &r {
                        Ok(_) => crate::menus::saved_status(app, cmd, &path),
                        Err(e) => app.ui.status = e.clone(),
                    }
                    r
                })
            }
            "file.open" => self.pick(FileDialog::OpenProject, |app, paths| {
                let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
                if let Some(asked) = crate::panels::clip_dialogs::ask_before_open(app, &path) {
                    return asked;
                }
                app.session.execute("file.open", json!({"path": path})).map_err(|e| e.to_string())
            }),
            "graphics.newFromFile" => {
                let exts: Vec<&str> = filmcraft_media::STILL_EXTENSIONS.iter().chain(filmcraft_media::VIDEO_EXTENSIONS).copied().collect();
                self.pick(FileDialog::open_files(&exts), |app, paths| {
                    let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
                    app.session.execute("graphics.newFromFile", json!({"path": path})).map_err(|e| e.to_string())
                })
            }
            "captions.import" => self.pick(FileDialog::open_files(&["srt", "vtt", "scc", "mcc", "stl", "ttml", "dfxp", "xml"]), |app, paths| {
                let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
                app.session.execute("captions.import", json!({"path": path})).map_err(|e| e.to_string())
            }),
            _ => match EXPORT_SAVE_DIALOGS.iter().find(|(c, ..)| *c == id) {
                Some(&(_, filter, ext)) => self.export_save_dialog(id, filter, ext, params),
                None => Err(format!("no dialog for {id}")),
            },
        }
    }

    /// File ▸ Export ▸ EDL…, Final Cut Pro XML… etc. from the menus (#382): ask where to save, then
    /// run the command with that `path` and the rest of `params`.
    fn export_save_dialog(&mut self, id: &str, filter: &str, ext: &str, params: &Value) -> Result<Value, String> {
        filmcraft_engine::find_command(id).map_or(Ok(()), |c| (c.enabled)(&self.session))?;
        if !FileDialog::save_as(filter, &[ext], "").available(&self.hooks) {
            return Err("no save dialog available: run the command with a `path`".into());
        }
        // Timelines are named after the sequence; a selection must not suggest the open project's file.
        let sequence = self.session.state.active_sequence.and_then(|s| self.session.project.item(s)).map(|i| i.name.clone());
        let stem = match id {
            "file.exportAle" => self.session.project.name.clone(),
            "file.exportSelectionProject" => format!("{} selection", self.session.project.name),
            _ => sequence.unwrap_or_else(|| self.session.project.name.clone()),
        };
        let stem: String = stem.chars().map(|c| if matches!(c, '/' | '\\') || c.is_control() { '-' } else { c }).collect();
        let stem = if stem.trim().is_empty() { "Untitled".to_string() } else { stem };
        let mut p = params.as_object().cloned().unwrap_or_default();
        let id = id.to_string();
        self.pick(FileDialog::save_as(filter, &[ext], &format!("{stem}.{ext}")), move |app, paths| {
            let Some(path) = paths.into_iter().next() else { return Ok(Value::Null) };
            p.insert("path".into(), json!(path));
            let r = app.session.execute(&id, Value::Object(p)).map_err(|e| e.to_string());
            app.ui.status = match &r {
                Ok(_) => tlf!("Exported {path}", path),
                Err(e) => e.clone(),
            };
            r
        })
    }
}

fn is_ignored_folder_entry(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.eq_ignore_ascii_case("Thumbs.db")
        || trimmed.eq_ignore_ascii_case("desktop.ini")
        || trimmed.eq_ignore_ascii_case("__MACOSX")
}

fn is_importable_native_file(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    if is_ignored_folder_entry(name) {
        return false;
    }
    if filmcraft_media::is_importable(path) {
        return true;
    }
    path.extension().and_then(std::ffi::OsStr::to_str).is_some_and(|ext| {
        ["srt", "vtt", "scc", "edl", "xml", "fcpxml", "otio", "aaf", "omf", "prfpset"].iter().any(|allowed| allowed.eq_ignore_ascii_case(ext))
    })
}

fn collect_native_folder(root: &std::path::Path) -> Vec<(Vec<String>, String)> {
    let mut out = Vec::new();
    let root_name = root.file_name().and_then(std::ffi::OsStr::to_str).map(str::to_owned);
    let initial_dirs: Vec<String> = root_name.into_iter().filter(|n| !is_ignored_folder_entry(n)).collect();
    let mut stack = vec![(initial_dirs, root.to_path_buf())];
    while let Some((dirs, dir)) = stack.pop() {
        if dirs.len() > 16 {
            continue;
        }
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str).map(str::to_owned) else { continue };
            if is_ignored_folder_entry(&name) {
                continue;
            }
            if path.is_dir() {
                let mut next = dirs.clone();
                next.push(name);
                stack.push((next, path));
            } else if path.is_file() && is_importable_native_file(&path) {
                out.push((dirs.clone(), path.to_string_lossy().into_owned()));
            }
        }
    }
    out.sort_by(|a, b| {
        let dir_cmp = a.0.iter().map(|s| s.to_lowercase()).cmp(b.0.iter().map(|s| s.to_lowercase()));
        dir_cmp.then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });
    out
}

fn ensure_native_bin_path(app: &mut FilmcraftApp, base_bin: u64, dirs: &[String]) -> u64 {
    let mut current = filmcraft_project::BinId(base_bin);
    for dir_name in dirs {
        let trimmed = dir_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let existing = app.session.project.root.find_bin(current).and_then(|bin| {
            bin.children.iter().find_map(|entry| match entry {
                filmcraft_project::BinEntry::Bin(child) if child.name == trimmed => Some(child.id),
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
        if let Ok(v) = app.session.execute("file.newBin", json!({"name": trimmed, "parent": parent_param}))
            && let Some(id) = v.get("bin").and_then(Value::as_u64)
        {
            if !app.ui.expanded_bins.contains(&id) {
                app.ui.expanded_bins.push(id);
            }
            current = filmcraft_project::BinId(id);
        }
    }
    current.0
}
