//! AI Editing & Packaging Advice panel (`PanelKind::AiAdvice`).
//!
//! Connects FilmCraft's active timeline In/Out range to the local
//! `ai-editing-packaging-analyzer` service (`http://127.0.0.1:8766`, proxied on
//! Web through same-origin `/api/v1/packaging-analyzer/*`), displaying
//! per-sentence packaging advice and role-based editor checklists, and writing
//! colored timeline markers (`markers.add`) or 120% host punch-in edits
//! (`timeline.razor` + `effects.setParam`) back to the sequence through
//! registered engine commands.

use std::collections::{BTreeMap, HashSet};
use std::sync::mpsc::{self, Receiver, TryRecvError};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use egui::{Align, Color32, Layout, Rect, RichText, Stroke};
use filmcraft_project::{ClipId, ItemId, ItemKind, MediaRef, Project, TrackItem};
use filmcraft_time::{TICKS_PER_SECOND, Tick, TimeDisplay, format_time};
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use serde_json::Value;
use serde_json::json;

use crate::FilmcraftApp;
use crate::dock::PanelKind;
use crate::theme::Tokens;

#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_ANALYZER_URL: &str = "http://127.0.0.1:8766";
const MARKER_AUTHOR: &str = "AI Packaging";

/// The 8 packaging techniques defined by `API-CONTRACT.md`, in display order.
const TECHNIQUES: [(&str, &str, &str); 8] = [
    ("host_punch_in", "Punch-In", "#f59e0b"),
    ("ae_kinetic_text", "Key Text", "#ec4899"),
    ("broll_stock", "B-Roll", "#38bdf8"),
    ("real_interview_news", "Interview", "#ef4444"),
    ("documentary_film", "Documentary", "#a855f7"),
    ("motion_graphics", "MG / Graphic", "#6366f1"),
    ("pip_overlay_card", "Card", "#10b981"),
    ("clean_host_aroll", "Breather", "#64748b"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Sentences,
    Checklists,
    Assets,
    Sources,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum TechniqueFilter {
    #[default]
    All,
    ActionOnly,
    Technique(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RangeAnchor {
    document: u64,
    sequence: ItemId,
    start: Tick,
    end: Tick,
}

impl RangeAnchor {
    fn current(app: &FilmcraftApp) -> Option<Self> {
        let sequence = app.session.state.active_sequence?;
        let seq = app.session.active_sequence()?;
        let start = seq.mark_in?;
        let out = seq.mark_out?;
        let end = out + seq.settings.frame_rate.frame_duration();
        (start >= Tick::ZERO && out >= start && end > start).then_some(Self { document: app.session.document_epoch, sequence, start, end })
    }
}

/// Persistent UI state for the AI Editing Advice panel.
#[derive(Default)]
pub struct State {
    range: Option<RangeAnchor>,
    target_label: Option<String>,
    last_was_clip: bool,
    input_text: String,
    input_is_srt: bool,
    show_input: bool,
    analyzing_audio: bool,
    tab: Tab,
    filter: TechniqueFilter,
    doc: Option<AnalysisDoc>,
    pending: Option<Receiver<Result<AnalysisDoc, String>>>,
    error: Option<String>,
    source_plan: Option<SourcePlanDoc>,
    source_pending: Option<Receiver<Result<SourcePlanDoc, String>>>,
    source_error: Option<String>,
    source_transcribing: bool,
    downloaded_sources: HashSet<String>,
    quick_media_input: String,
    media_search_pending: Option<(String, Receiver<Result<MediaSearchResponse, String>>)>,
    media_search_results: BTreeMap<String, Vec<MediaCandidate>>,
    media_search_error: Option<(String, String)>,
    download_jobs: Vec<DownloadJob>,
    downloads_has_active: bool,
    downloads_pending: Option<Receiver<Result<DownloadListResponse, String>>>,
    download_submit_pending: Option<Receiver<Result<DownloadJob, String>>>,
    download_error: Option<String>,
    last_downloads_poll_sec: f64,
    downloads_initialized: bool,
    show_cookie_drawer: bool,
    cookie_input: String,
    cookies_configured: bool,
    cookies_count: usize,
    cookie_pending: Option<Receiver<Result<CookieStatusResponse, String>>>,
    cookie_error: Option<String>,
    assets_doc: Option<ClipAssetSearchDoc>,
    assets_pending: Option<Receiver<Result<ClipAssetSearchDoc, String>>>,
    assets_error: Option<String>,
    assets_searching_count: usize,
    checked_tasks: HashSet<String>,
    expanded_refs: HashSet<String>,
    expanded_details: HashSet<String>,
    collapsed_groups: HashSet<String>,
}

/// Whole-project downloadable source recommendation list (`POST /api/v1/packaging-analyzer/source-plan`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourcePlanDoc {
    pub plan_id: String,
    pub title: String,
    pub provider: String,
    pub film_library_online: bool,
    pub film_library_url: String,
    pub film_library_dir: String,
    pub film_library_count: usize,
    pub core_themes: Vec<String>,
    pub editor_note: String,
    pub summary: SourcePlanSummary,
    pub movies: Vec<SourceRecommendation>,
    pub documentaries: Vec<SourceRecommendation>,
    pub youtube_videos: Vec<SourceRecommendation>,
    pub interviews_talks: Vec<SourceRecommendation>,
    pub transcribed_srt: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourcePlanSummary {
    pub total_recommended: usize,
    pub in_library_count: usize,
    pub to_download_count: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourceRecommendation {
    pub category: String,
    pub title: String,
    pub subtitle: String,
    pub priority: String,
    pub covered_timecodes: Vec<String>,
    pub scenes_to_clip: String,
    pub why: String,
    pub search_query: String,
    pub in_local_library: bool,
    pub matched_local_film: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MediaCandidate {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration_sec: u64,
    pub duration_tc: String,
    pub view_count: u64,
    pub url: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MediaSearchResponse {
    pub query: String,
    pub count: usize,
    pub results: Vec<MediaCandidate>,
    pub cookies_configured: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DownloadJob {
    pub job_id: String,
    pub url: String,
    pub title: String,
    pub category: String,
    pub folder: String,
    pub status: String,
    pub percent: f32,
    pub speed: String,
    pub eta: String,
    pub saved_path: String,
    pub error: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DownloadListResponse {
    pub jobs: Vec<DownloadJob>,
    pub has_active: bool,
    pub films_dir: String,
    pub cookies_configured: bool,
    pub cookies_count: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CookieStatusResponse {
    pub configured: bool,
    pub entry_count: usize,
    pub source: String,
    pub format: String,
    pub updated_at: u64,
}

/// One distinct logical clip fragment selected on the timeline (linked V+A pairs merged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedClipUnit {
    pub label: String,
    pub start: Tick,
    pub end: Tick,
    pub clip_ids: Vec<ClipId>,
    pub link_ids: Vec<u64>,
}

/// Batch multi-clip editing asset search result (`POST /api/v1/packaging-analyzer/search-clip-assets`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ClipAssetSearchDoc {
    pub title: String,
    pub provider: String,
    pub film_library_online: bool,
    pub film_library_url: String,
    pub film_library_count: usize,
    pub total_clips: usize,
    pub total_shots: usize,
    pub clips: Vec<ClipAssetGroup>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ClipAssetGroup {
    pub clip_index: usize,
    pub label: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_tc: String,
    pub end_tc: String,
    pub spoken_text: String,
    pub topic: String,
    pub visual_direction: String,
    pub library_queries: Vec<String>,
    pub external_queries: Vec<String>,
    pub shots: Vec<LibraryShotHit>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LibraryShotHit {
    pub shot_id: String,
    pub film: String,
    pub start_sec: f64,
    pub end_sec: f64,
    pub duration_sec: f64,
    pub timecode: String,
    pub description: String,
    pub dialogue: String,
    pub tags: Vec<String>,
    pub score: f64,
    pub matched_query: String,
    pub clip_url: String,
    pub download_url: String,
    pub thumbnail_url: String,
}

/// A lightweight timeline clip slice inside `[mark_in, mark_out]` sent to the server
/// so it can cut and transcribe already-uploaded files without re-uploading media.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RangeSegment {
    pub file_id: String,
    pub media_path: String,
    pub source_in_sec: f64,
    pub duration_sec: f64,
    pub timeline_offset_sec: f64,
    pub speed: f64,
}

/// Top-level JSON response from `POST /api/analyze` or `POST /api/v1/packaging-analyzer/analyze-range`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnalysisDoc {
    pub analysis_id: String,
    pub title: String,
    pub input_format: String,
    pub total_duration_ms: u64,
    pub total_duration_tc: String,
    pub transcribed_srt: String,
    pub summary: AnalysisSummary,
    pub editor_checklists: EditorChecklists,
    pub sentences: Vec<SentenceAdvice>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnalysisSummary {
    pub total_sentences: usize,
    pub action_sentences: usize,
    pub breather_sentences: usize,
    pub action_ratio: f64,
    pub density_counts: BTreeMap<String, usize>,
    pub technique_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SentenceAdvice {
    pub index: usize,
    pub sentence_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_tc: String,
    pub end_tc: String,
    pub duration_sec: f64,
    pub text: String,
    pub needs_action: bool,
    pub primary_technique: String,
    pub primary_label: String,
    pub primary_short: String,
    pub primary_color: String,
    pub editor_role: String,
    pub secondary_techniques: Vec<SecondaryTechnique>,
    pub density: String,
    pub highlight_keywords: Vec<String>,
    pub editor_action: String,
    pub asset_search_terms: Vec<String>,
    pub sfx_cue: String,
    pub reason: String,
    pub ae_templates: Vec<AeTemplate>,
    pub local_templates: Vec<LocalTemplate>,
    pub reference_examples: Vec<ReferenceExample>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SecondaryTechnique {
    #[serde(alias = "code")]
    pub technique: String,
    pub label: String,
    pub short: String,
    pub color: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AeTemplate {
    #[serde(alias = "title")]
    pub name: String,
    #[serde(alias = "purpose")]
    pub source: String,
    pub url: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LocalTemplate {
    pub name: String,
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ReferenceExample {
    pub case_id: String,
    #[serde(alias = "pattern_name")]
    pub title: String,
    #[serde(alias = "clip_url")]
    pub video_url: String,
    pub time_tc: String,
    pub visual_chain: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct EditorChecklists {
    pub broll_to_find: Vec<ChecklistMediaItem>,
    pub interviews_news_to_find: Vec<ChecklistMediaItem>,
    pub documentary_film_to_find: Vec<ChecklistMediaItem>,
    pub ae_mg_tasks: Vec<ChecklistAeMgItem>,
    pub punch_in_cues: Vec<ChecklistPunchInItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChecklistMediaItem {
    #[serde(alias = "start_tc")]
    pub timecode: String,
    #[serde(alias = "text")]
    pub sentence: String,
    pub search_terms: Vec<String>,
    pub action: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChecklistAeMgItem {
    #[serde(alias = "start_tc")]
    pub timecode: String,
    pub technique: String,
    #[serde(alias = "text")]
    pub sentence: String,
    pub action: String,
    pub keywords: Vec<String>,
    pub templates: Vec<AeTemplate>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChecklistPunchInItem {
    #[serde(alias = "start_tc")]
    pub timecode: String,
    #[serde(alias = "text")]
    pub sentence: String,
    pub action: String,
    pub sfx_cue: String,
}

/// Whether the active sequence currently has a valid In/Out range marked.
pub fn enabled(session: &filmcraft_engine::Session) -> bool {
    let Some(seq) = session.active_sequence() else {
        return false;
    };
    let (Some(start), Some(out)) = (seq.mark_in, seq.mark_out) else {
        return false;
    };
    start >= Tick::ZERO && out >= start
}

/// Extract every distinct logical clip fragment currently selected on the active sequence.
///
/// Linked video/audio pairs sharing one `link` ID (or identical bounds) are collapsed into a
/// single unit, while multiple separate or non-contiguous selected clips are preserved as
/// individual units ordered by timeline start time so each one can be searched independently.
pub fn selected_clip_units(session: &filmcraft_engine::Session) -> Vec<SelectedClipUnit> {
    let Some(seq) = session.active_sequence() else {
        return Vec::new();
    };
    let mut picked: Vec<&TrackItem> =
        session.state.selection.iter().filter_map(|cid| seq.find_item(*cid).map(|(_, it)| it)).filter(|it| it.end() > it.start).collect();
    if picked.is_empty() {
        return Vec::new();
    }
    picked.sort_by_key(|it| (it.start, it.id.0));

    let mut units: Vec<SelectedClipUnit> = Vec::new();
    for it in picked {
        let existing_idx =
            units.iter().position(|u| (it.link.is_some() && it.link.is_some_and(|l| u.link_ids.contains(&l))) || (u.start == it.start && u.end == it.end()));
        if let Some(idx) = existing_idx {
            let unit = &mut units[idx];
            unit.start = unit.start.min(it.start);
            unit.end = unit.end.max(it.end());
            if !unit.clip_ids.contains(&it.id) {
                unit.clip_ids.push(it.id);
            }
            if let Some(link) = it.link
                && !unit.link_ids.contains(&link)
            {
                unit.link_ids.push(link);
            }
        } else {
            let label = if !it.name.trim().is_empty() {
                it.name.trim().to_owned()
            } else {
                session.project.item(it.item).map(|p| p.name.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| tl!("Clip").to_owned())
            };
            units.push(SelectedClipUnit { label, start: it.start, end: it.end(), clip_ids: vec![it.id], link_ids: it.link.into_iter().collect() });
        }
    }
    units.sort_by_key(|u| (u.start, u.end));
    units
}

/// Compute the bounding timeline range `[min_start, max_end)` and display label
/// for the currently selected clip(s) on the active sequence.
pub fn selected_clips_range(session: &filmcraft_engine::Session) -> Option<(Tick, Tick, String)> {
    let units = selected_clip_units(session);
    if units.is_empty() {
        return None;
    }
    let start = units.iter().map(|u| u.start).min()?;
    let end = units.iter().map(|u| u.end).max()?;
    if end <= start {
        return None;
    }
    let label = if units.len() > 1 { format!("{} (+{})", units[0].label, units.len() - 1) } else { units[0].label.clone() };
    Some((start, end, label))
}

/// Whether at least one timeline clip fragment is currently selected on the active sequence.
pub fn clip_enabled(session: &filmcraft_engine::Session) -> bool {
    selected_clips_range(session).is_some()
}

/// Draw the `AI Editing Advice` (`AI 剪辑建议`) button inside a timeline context menu
/// (ruler or gap) for the active In/Out range.
pub fn menu_item(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, auto_id: &str) {
    let label = tl!("AI Editing Advice");
    let ok = enabled(&app.session);
    let mut r = ui.add_enabled(ok, egui::Button::new(label));
    if !ok {
        r = r.on_disabled_hover_text(tl!("Mark In and Out points on the timeline first (I / O)."));
    }
    app.auto.add(auto_id, r.rect, label);
    if r.clicked() {
        if let Err(error) = open_for_current_range(app, ctx) {
            app.ui.status = error;
        }
        ui.close();
    }
}

/// Draw `AI Editing Advice` menu entries inside a timeline clip right-click menu.
///
/// - When no In/Out range is marked, shows a single `AI Editing Advice` button that
///   analyzes the clicked/selected clip fragment directly without requiring I/O marks.
/// - When an In/Out range IS also marked, offers both `AI Editing Advice (This Clip)`
///   and `AI Editing Advice (I/O Range)` so there is no ambiguity.
pub fn clip_menu_items(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let has_io = enabled(&app.session);
    let has_clip = clip_enabled(&app.session);

    let clip_label = if has_io { tl!("AI Editing Advice (This Clip)") } else { tl!("AI Editing Advice") };
    let mut clip_btn = ui.add_enabled(has_clip, egui::Button::new(clip_label));
    if !has_clip {
        clip_btn = clip_btn.on_disabled_hover_text(tl!("Select a clip on the timeline first."));
    }
    app.auto.add("timeline.clipMenu.aiEditingAdviceClip", clip_btn.rect, clip_label);
    if clip_btn.clicked() {
        if let Err(error) = open_for_selected_clips(app, ctx) {
            app.ui.status = error;
        }
        ui.close();
    }

    if has_io {
        let io_label = tl!("AI Editing Advice (I/O Range)");
        let io_btn = ui.add(egui::Button::new(io_label));
        app.auto.add("timeline.clipMenu.aiEditingAdvice", io_btn.rect, io_label);
        if io_btn.clicked() {
            if let Err(error) = open_for_current_range(app, ctx) {
                app.ui.status = error;
            }
            ui.close();
        }
    }

    let unit_count = selected_clip_units(&app.session).len();
    let search_label = if unit_count > 1 { tlf!("Search Editing Assets ({count} clips)", count = unit_count) } else { tl!("Search Editing Assets").to_owned() };
    let mut search_btn = ui.add_enabled(has_clip, egui::Button::new(&search_label));
    if !has_clip {
        search_btn = search_btn.on_disabled_hover_text(tl!("Select a clip on the timeline first."));
    }
    app.auto.add("timeline.clipMenu.searchEditingAssets", search_btn.rect, &search_label);
    if search_btn.clicked() {
        if let Err(error) = search_assets_for_selected_clips(app, ctx) {
            app.ui.status = error;
        }
        ui.close();
    }
}

/// Command handler for `timeline.searchEditingAssets`.
///
/// Opens/activates `PanelKind::AiAdvice`, activates the `Recommended Assets` (`推荐剪辑素材`)
/// tab, and searches matching footage for EVERY selected timeline clip fragment.
pub fn search_assets_for_selected_clips(app: &mut FilmcraftApp, ctx: &egui::Context) -> Result<(), String> {
    let Some(seq) = app.session.active_sequence() else {
        return Err(tl!("No active sequence.").to_owned());
    };
    let units = selected_clip_units(&app.session);
    if units.is_empty() {
        return Err(tl!("Select a clip on the timeline first.").to_owned());
    }
    let rate = seq.settings.frame_rate;
    let drop_frame = seq.settings.drop_frame;

    let mut clip_payloads = Vec::with_capacity(units.len());
    for (idx, unit) in units.iter().enumerate() {
        let start_tc = format_time(unit.start, rate, drop_frame, TimeDisplay::Timecode, 48_000);
        let end_tc = format_time(unit.end, rate, drop_frame, TimeDisplay::Timecode, 48_000);
        let text = extract_range_srt(&app.session, unit.start, unit.end).map(|(s, _)| s).unwrap_or_default();
        let segments: Vec<RangeSegment> = if text.is_empty() {
            collect_segments_for_clip_unit(&app.session, unit).into_iter().filter(|s| !s.file_id.is_empty()).collect()
        } else {
            Vec::new()
        };
        clip_payloads.push(json!({
            "clip_index": idx + 1,
            "label": unit.label,
            "start_ms": tick_to_ms(unit.start),
            "end_ms": tick_to_ms(unit.end),
            "start_tc": start_tc,
            "end_tc": end_tc,
            "text": text,
            "segments": segments,
        }));
    }

    app.show_panel(PanelKind::AiAdvice);
    app.ai_advice.tab = Tab::Assets;
    app.ai_advice.assets_error = None;
    app.ai_advice.assets_searching_count = units.len();

    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.assets_error = Some(tl!("Editing asset search requires the MAJI TV web server.").to_owned());
        return Ok(());
    };

    let payload = json!({
        "title": active_title(app),
        "clips": clip_payloads,
        "shots_per_clip": 5,
    });
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.assets_pending = Some(rx);
    app.ui.status = tlf!("Searching editing assets for {count} selected clip(s)…", count = units.len());
    hook(
        "search-clip-assets".to_owned(),
        payload,
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                serde_json::from_value::<ClipAssetSearchDoc>(value).map_err(|e| tlf!("Invalid asset search response: {error}", error = e.to_string()))
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
    Ok(())
}

/// Command handler for `timeline.aiEditingAdvice`.
///
/// Opens/activates `PanelKind::AiAdvice`, extracts the active In/Out range text
/// as `.srt` (from captions or transcript), and immediately submits the analysis
/// request when text is found. If no captions/transcript exist yet in the range,
/// sends timestamp-only server clip segments for automatic server-side transcription,
/// or opens the script/SRT input drawer as fallback.
pub fn open_for_current_range(app: &mut FilmcraftApp, ctx: &egui::Context) -> Result<(), String> {
    let Some(range) = RangeAnchor::current(app) else {
        return Err(tl!("Mark In and Out points on the timeline first (I / O).").to_owned());
    };
    app.show_panel(PanelKind::AiAdvice);
    app.ai_advice.range = Some(range);
    app.ai_advice.target_label = None;
    app.ai_advice.last_was_clip = false;
    app.ai_advice.tab = Tab::Sentences;
    app.ai_advice.error = None;
    if let Some((srt, is_srt)) = extract_range_srt(&app.session, range.start, range.end) {
        app.ai_advice.input_text = srt;
        app.ai_advice.input_is_srt = is_srt;
        app.ai_advice.show_input = false;
        submit_analysis(app, ctx);
    } else {
        let segments = collect_range_segments(&app.session, range.start, range.end);
        let server_segments: Vec<RangeSegment> = segments.into_iter().filter(|s| !s.file_id.is_empty()).collect();
        if !server_segments.is_empty() && app.hooks.packaging_analyze.is_some() {
            app.ai_advice.show_input = false;
            submit_range_analysis(app, ctx, range, server_segments);
        } else if !server_segments.is_empty() {
            app.ai_advice.show_input = true;
            app.ui.status =
                tl!("Server-side range audio transcription is available in the MAJI TV web server edition. Please paste script or SRT below.").to_owned();
        } else {
            app.ai_advice.show_input = true;
            app.ui.status = tl!("No clips or captions found in the selected In/Out range. Place media on the timeline or paste script / SRT below.").to_owned();
        }
    }
    Ok(())
}

/// Command handler for `timeline.aiEditingAdviceClip`.
///
/// Opens/activates `PanelKind::AiAdvice` and analyzes the currently selected timeline
/// clip fragment(s) directly without requiring In/Out marks.
pub fn open_for_selected_clips(app: &mut FilmcraftApp, ctx: &egui::Context) -> Result<(), String> {
    let Some(sequence) = app.session.state.active_sequence else {
        return Err(tl!("No active sequence.").to_owned());
    };
    let Some((start, end, label)) = selected_clips_range(&app.session) else {
        return Err(tl!("Select a clip on the timeline first.").to_owned());
    };
    let range = RangeAnchor { document: app.session.document_epoch, sequence, start, end };
    app.show_panel(PanelKind::AiAdvice);
    app.ai_advice.range = Some(range);
    app.ai_advice.target_label = Some(label);
    app.ai_advice.last_was_clip = true;
    app.ai_advice.tab = Tab::Sentences;
    app.ai_advice.error = None;
    if let Some((srt, is_srt)) = extract_range_srt(&app.session, range.start, range.end) {
        app.ai_advice.input_text = srt;
        app.ai_advice.input_is_srt = is_srt;
        app.ai_advice.show_input = false;
        submit_analysis(app, ctx);
    } else {
        let segments = collect_selected_clip_segments(&app.session, range.start, range.end);
        let server_segments: Vec<RangeSegment> = segments.into_iter().filter(|s| !s.file_id.is_empty()).collect();
        if !server_segments.is_empty() && app.hooks.packaging_analyze.is_some() {
            app.ai_advice.show_input = false;
            submit_range_analysis(app, ctx, range, server_segments);
        } else if !server_segments.is_empty() {
            app.ai_advice.show_input = true;
            app.ui.status =
                tl!("Server-side range audio transcription is available in the MAJI TV web server edition. Please paste script or SRT below.").to_owned();
        } else {
            app.ai_advice.show_input = true;
            app.ui.status = tl!("No captions or server media found in the selected clip. Paste script or SRT below.").to_owned();
        }
    }
    Ok(())
}

/// Poll any in-flight packaging analysis or source-plan request; called once per frame so
/// responses arrive even if the panel tab is currently backgrounded.
pub fn poll(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some(rx) = &app.ai_advice.pending {
        match rx.try_recv() {
            Ok(Ok(doc)) => {
                app.ai_advice.pending = None;
                app.ai_advice.analyzing_audio = false;
                app.ai_advice.error = None;
                app.ai_advice.filter = TechniqueFilter::All;
                app.ai_advice.checked_tasks.clear();
                app.ai_advice.expanded_refs.clear();
                app.ai_advice.expanded_details.clear();
                app.ai_advice.collapsed_groups.clear();
                if !doc.transcribed_srt.trim().is_empty() {
                    app.ai_advice.input_text = doc.transcribed_srt.clone();
                    app.ai_advice.input_is_srt = true;
                }
                let count = doc.sentences.len();
                let action = doc.summary.action_sentences;
                app.ai_advice.doc = Some(doc);
                app.ui.status = tlf!("AI editing advice ready: {count} sentences ({action} need packaging).", count = count, action = action);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.pending = None;
                app.ai_advice.analyzing_audio = false;
                app.ai_advice.error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.pending = None;
                app.ai_advice.analyzing_audio = false;
                let error = tl!("AI packaging analyzer request stopped unexpectedly.").to_owned();
                app.ai_advice.error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.source_pending {
        match rx.try_recv() {
            Ok(Ok(plan)) => {
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                app.ai_advice.source_error = None;
                app.ai_advice.downloaded_sources.clear();
                if !plan.transcribed_srt.trim().is_empty() && app.ai_advice.input_text.trim().is_empty() {
                    app.ai_advice.input_text = plan.transcribed_srt.clone();
                    app.ai_advice.input_is_srt = true;
                }
                let total = plan.summary.total_recommended;
                let to_dl = plan.summary.to_download_count;
                app.ai_advice.source_plan = Some(plan);
                app.ai_advice.tab = Tab::Sources;
                app.ui.status = tlf!("Recommended download list ready: {total} titles ({to_dl} to download).", total = total, to_dl = to_dl);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                app.ai_advice.source_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                let error = tl!("Source list request stopped unexpectedly.").to_owned();
                app.ai_advice.source_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((key, rx)) = &app.ai_advice.media_search_pending {
        let key = key.clone();
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                app.ai_advice.media_search_pending = None;
                app.ai_advice.media_search_error = None;
                let count = resp.results.len();
                app.ai_advice.media_search_results.insert(key, resp.results);
                app.ui.status = tlf!("Found {count} downloadable public videos.", count = count);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.media_search_pending = None;
                app.ai_advice.media_search_error = Some((key, error.clone()));
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.media_search_pending = None;
                let error = tl!("Video search request stopped unexpectedly.").to_owned();
                app.ai_advice.media_search_error = Some((key, error.clone()));
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.download_submit_pending {
        match rx.try_recv() {
            Ok(Ok(job)) => {
                app.ai_advice.download_submit_pending = None;
                app.ai_advice.download_error = None;
                let title = job.title.clone();
                if let Some(existing) = app.ai_advice.download_jobs.iter_mut().find(|j| j.job_id == job.job_id) {
                    *existing = job;
                } else {
                    app.ai_advice.download_jobs.insert(0, job);
                }
                app.ai_advice.downloads_has_active = true;
                app.ui.status = tlf!("Queued download into FilmLibrary: {title}", title = title);
                request_downloads_refresh(app, ctx);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.download_submit_pending = None;
                app.ai_advice.download_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.download_submit_pending = None;
                let error = tl!("Download request stopped unexpectedly.").to_owned();
                app.ai_advice.download_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.downloads_pending {
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                app.ai_advice.downloads_pending = None;
                app.ai_advice.download_jobs = resp.jobs;
                app.ai_advice.downloads_has_active = resp.has_active;
                app.ai_advice.cookies_configured = resp.cookies_configured;
                app.ai_advice.cookies_count = resp.cookies_count;
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                app.ai_advice.downloads_pending = None;
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.cookie_pending {
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                app.ai_advice.cookie_pending = None;
                app.ai_advice.cookie_error = None;
                app.ai_advice.cookies_configured = resp.configured;
                app.ai_advice.cookies_count = resp.entry_count;
                app.ai_advice.cookie_input.clear();
                if resp.configured {
                    app.ai_advice.show_cookie_drawer = false;
                    app.ui.status = tlf!("Saved YouTube Cookie ({count} entries).", count = resp.entry_count);
                } else {
                    app.ui.status = tl!("Cleared saved YouTube Cookie.").to_owned();
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.cookie_pending = None;
                app.ai_advice.cookie_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.cookie_pending = None;
                let error = tl!("Cookie configuration request stopped unexpectedly.").to_owned();
                app.ai_advice.cookie_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.assets_pending {
        match rx.try_recv() {
            Ok(Ok(doc)) => {
                app.ai_advice.assets_pending = None;
                app.ai_advice.assets_error = None;
                let clips = doc.total_clips;
                let shots = doc.total_shots;
                app.ai_advice.assets_doc = Some(doc);
                app.ai_advice.tab = Tab::Assets;
                app.ui.status = tlf!("Editing assets ready: {clips} clip(s), {shots} matched shots.", clips = clips, shots = shots);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.assets_pending = None;
                app.ai_advice.assets_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.assets_pending = None;
                let error = tl!("Editing asset search request stopped unexpectedly.").to_owned();
                app.ai_advice.assets_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if app.ai_advice.downloads_has_active && app.ai_advice.downloads_pending.is_none() {
        let now_sec = ctx.input(|i| i.time);
        if now_sec - app.ai_advice.last_downloads_poll_sec >= 1.2 {
            request_downloads_refresh(app, ctx);
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(400));
        }
    }
}

/// Draw the AI Editing Advice panel body.
pub fn show(app: &mut FilmcraftApp, ui: &mut egui::Ui, rect: Rect) {
    let ctx = ui.ctx().clone();
    poll(app, &ctx);
    let t = app.tokens;
    ui.painter().rect_filled(rect, 0.0, t.panel_bg);
    let inner = rect.shrink2(egui::vec2(10.0, 8.0));
    if inner.width() <= 8.0 || inner.height() <= 8.0 {
        return;
    }

    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).id_salt("ai-advice-panel"));
    child.spacing_mut().item_spacing = egui::vec2(6.0, 8.0);

    draw_toolbar(app, &ctx, &mut child, &t);
    draw_input_drawer(app, &ctx, &mut child, &t);
    draw_tabs_bar(app, &mut child, &t);

    if app.ai_advice.tab == Tab::Assets {
        if let Some(error) = app.ai_advice.assets_error.clone() {
            draw_assets_error_banner(app, &ctx, &mut child, &t, &error);
        }
        if app.ai_advice.assets_pending.is_some() {
            draw_assets_loading_state(&mut child, &t, app.ai_advice.assets_searching_count);
            return;
        }
        let Some(assets_doc) = app.ai_advice.assets_doc.clone() else {
            draw_assets_empty_state(app, &ctx, &mut child, &t);
            return;
        };
        egui::ScrollArea::vertical().id_salt("ai-advice-assets-scroll").auto_shrink([false, false]).show(&mut child, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            draw_assets_tab(app, &ctx, ui, &t, &assets_doc);
        });
        return;
    }

    if app.ai_advice.tab == Tab::Sources {
        if !app.ai_advice.downloads_initialized && app.hooks.packaging_analyze.is_some() {
            app.ai_advice.downloads_initialized = true;
            request_downloads_refresh(app, &ctx);
        }
        if let Some(error) = app.ai_advice.source_error.clone() {
            draw_source_error_banner(app, &ctx, &mut child, &t, &error);
        }
        if app.ai_advice.source_pending.is_some() {
            draw_source_loading_state(&mut child, &t, app.ai_advice.source_transcribing);
            return;
        }
        let plan = app.ai_advice.source_plan.clone();
        egui::ScrollArea::vertical().id_salt("ai-advice-sources-scroll").auto_shrink([false, false]).show(&mut child, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            draw_quick_media_downloader(app, &ctx, ui, &t);
            draw_download_queue_card(app, &ctx, ui, &t);
            if let Some(plan) = &plan {
                draw_sources_tab(app, &ctx, ui, &t, plan);
            } else {
                draw_sources_empty_state(app, &ctx, ui, &t);
            }
        });
        return;
    }

    if let Some(error) = app.ai_advice.error.clone() {
        draw_error_banner(app, &ctx, &mut child, &t, &error);
    }

    if app.ai_advice.pending.is_some() {
        draw_loading_state(&mut child, &t, app.ai_advice.analyzing_audio);
        return;
    }

    let Some(doc) = app.ai_advice.doc.clone() else {
        draw_empty_state(app, &ctx, &mut child, &t);
        return;
    };

    draw_doc_summary_strip(&mut child, &t, &doc);

    egui::ScrollArea::vertical().id_salt("ai-advice-body-scroll").auto_shrink([false, false]).show(&mut child, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        match app.ai_advice.tab {
            Tab::Sentences => draw_sentences_tab(app, &ctx, ui, &t, &doc),
            Tab::Checklists => draw_checklists_tab(app, &ctx, ui, &t, &doc),
            Tab::Assets | Tab::Sources => {}
        }
    });
}

fn draw_loading_state(ui: &mut egui::Ui, t: &Tokens, analyzing_audio: bool) {
    ui.add_space(12.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.add_space(4.0);
            let headline = if analyzing_audio {
                tl!("Extracting range audio on server and transcribing speech…")
            } else {
                tl!("Analyzing editing & packaging suggestions…")
            };
            ui.label(RichText::new(headline).font(Tokens::semibold(12.5)).color(t.text));
        });
        ui.add_space(4.0);
        ui.label(RichText::new(tl!("Calling local AI packaging analyzer (127.0.0.1:8766).")).size(11.0).color(t.text_dim));
    });
}

fn draw_toolbar(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    let target_display = if let Some(r) = app.ai_advice.range {
        app.session.project.sequence(r.sequence).map(|seq| {
            let rate = seq.settings.frame_rate;
            let df = seq.settings.drop_frame;
            let a = format_time(r.start, rate, df, TimeDisplay::Timecode, 48_000);
            let b = format_time(r.end, rate, df, TimeDisplay::Timecode, 48_000);
            (app.ai_advice.target_label.clone(), format!("{a} – {b}"))
        })
    } else if let Some(r) = RangeAnchor::current(app) {
        app.session.project.sequence(r.sequence).map(|seq| {
            let rate = seq.settings.frame_rate;
            let df = seq.settings.drop_frame;
            let a = format_time(r.start, rate, df, TimeDisplay::Timecode, 48_000);
            let b = format_time(r.end, rate, df, TimeDisplay::Timecode, 48_000);
            (None, format!("{a} – {b}"))
        })
    } else if let Some((start, end, label)) = selected_clips_range(&app.session) {
        app.session.active_sequence().map(|seq| {
            let rate = seq.settings.frame_rate;
            let df = seq.settings.drop_frame;
            let a = format_time(start, rate, df, TimeDisplay::Timecode, 48_000);
            let b = format_time(end, rate, df, TimeDisplay::Timecode, 48_000);
            (Some(label), format!("{a} – {b}"))
        })
    } else {
        None
    };

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
        let has_io = enabled(&app.session);
        let has_clip = clip_enabled(&app.session);
        let busy = app.ai_advice.pending.is_some();
        let use_clip_mode = !has_io && has_clip;
        let can_analyze = (has_io || has_clip) && !busy;
        let primary_label = if use_clip_mode { tl!("Analyze Clip") } else { tl!("Analyze I/O") };
        let primary_auto = if use_clip_mode { "aiAdvice.analyzeClip" } else { "aiAdvice.analyzeRange" };
        let reanalyze = ui
            .add_enabled(
                can_analyze,
                egui::Button::new(RichText::new(primary_label).font(Tokens::semibold(11.5)).color(if can_analyze { Color32::WHITE } else { t.text_dim }))
                    .fill(if can_analyze { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
            )
            .on_disabled_hover_text(tl!("Mark In/Out (I / O) or select a clip on the timeline first."));
        app.auto.add_response(primary_auto, &reanalyze, primary_label);
        if reanalyze.clicked() {
            let res = if use_clip_mode { open_for_selected_clips(app, ctx) } else { open_for_current_range(app, ctx) };
            if let Err(e) = res {
                app.ui.status = e;
            }
        }

        let can_plan = app.session.active_sequence().is_some() && app.ai_advice.source_pending.is_none();
        let plan_btn = ui
            .add_enabled(
                can_plan,
                egui::Button::new(RichText::new(tl!("Whole-Film Sources")).font(Tokens::semibold(11.5)).color(if can_plan { t.text } else { t.text_dim }))
                    .corner_radius(4.0),
            )
            .on_hover_text(tl!("Recommend movies, documentaries, YouTube videos & interviews to download for the entire sequence"));
        app.auto.add_response("aiAdvice.generateSourcePlan", &plan_btn, tl!("Whole-Film Sources"));
        if plan_btn.clicked() {
            app.ai_advice.tab = Tab::Sources;
            request_whole_project_source_plan(app, ctx);
        }

        if app.ai_advice.tab == Tab::Sources {
            if let Some(plan) = app.ai_advice.source_plan.clone()
                && !plan.plan_id.is_empty()
            {
                let export = ui
                    .add(egui::Button::new(RichText::new(tl!("Export List .md")).size(11.5)).corner_radius(4.0))
                    .on_hover_text(tl!("Export Source Download List (.md)"));
                app.auto.add_response("aiAdvice.exportSourcePlan", &export, tl!("Export List .md"));
                if export.clicked() {
                    let url = source_plan_markdown_url(&plan.plan_id);
                    crate::links::open(app, ctx, &url);
                }
            }
        } else if let Some(doc) = app.ai_advice.doc.clone() {
            let sync =
                ui.add(egui::Button::new(RichText::new(tl!("Sync Markers")).size(11.5)).corner_radius(4.0)).on_hover_text(tl!("Sync Markers to Timeline"));
            app.auto.add_response("aiAdvice.syncMarkers", &sync, tl!("Sync Markers to Timeline"));
            if sync.clicked() {
                match sync_markers_to_timeline(app, &doc) {
                    Ok(added) => {
                        app.ui.status = tlf!("Added {count} AI advice markers to the timeline.", count = added);
                    }
                    Err(e) => app.ui.status = e,
                }
            }

            if !doc.analysis_id.is_empty() {
                let export = ui.add(egui::Button::new(RichText::new(tl!("Export .md")).size(11.5)).corner_radius(4.0)).on_hover_text(tl!("Export Sheet (.md)"));
                app.auto.add_response("aiAdvice.exportMarkdown", &export, tl!("Export Sheet (.md)"));
                if export.clicked() {
                    let url = markdown_export_url(&doc.analysis_id);
                    crate::links::open(app, ctx, &url);
                }
            }
        }

        let toggle_label = if app.ai_advice.show_input { tl!("Hide Script") } else { tl!("Script") };
        let toggle = ui.add(egui::Button::new(RichText::new(toggle_label).size(11.5)).corner_radius(4.0));
        app.auto.add_response("aiAdvice.toggleScript", &toggle, toggle_label);
        if toggle.clicked() {
            app.ai_advice.show_input = !app.ai_advice.show_input;
        }
    });

    if let Some((clip_label, range_tc)) = target_display {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 2.0);
            if let Some(name) = clip_label {
                ui.label(RichText::new(tl!("Fragment")).size(10.5).color(t.text_faint));
                ui.label(RichText::new(format!("· {name}")).size(10.5).color(t.text_dim));
            } else {
                ui.label(RichText::new(tl!("I/O")).size(10.5).color(t.text_faint));
            }
            ui.label(RichText::new(range_tc).font(Tokens::mono(11.0)).color(t.text_dim));
        });
    }
}

fn draw_input_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    if !app.ai_advice.show_input {
        return;
    }
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.label(RichText::new(tl!("Paste spoken script or SRT captions for the selected range, then click Start Analysis.")).size(11.5).color(t.text_dim));
        let edit = crate::widgets::accessible_name(
            ui.add(
                egui::TextEdit::multiline(&mut app.ai_advice.input_text)
                    .id(egui::Id::unique("ai-advice-script-input"))
                    .desired_rows(5)
                    .desired_width(ui.available_width())
                    .hint_text(tl!("Paste SRT captions or plain dialogue text…"))
                    .font(Tokens::ui(12.0)),
            ),
            tl!("Dialogue or SRT input"),
        );
        app.auto.add_response("aiAdvice.scriptInput", &edit, tl!("Dialogue or SRT input"));
        if edit.changed() {
            app.ai_advice.input_is_srt = looks_like_srt(&app.ai_advice.input_text);
        }
        ui.horizontal(|ui| {
            let can_submit = !app.ai_advice.input_text.trim().is_empty() && app.ai_advice.pending.is_none();
            let btn = ui.add_enabled(can_submit, egui::Button::new(RichText::new(tl!("Start Analysis")).size(11.5).color(Color32::WHITE)).fill(t.accent));
            app.auto.add_response("aiAdvice.startAnalysis", &btn, tl!("Start Analysis"));
            if btn.clicked() {
                app.ai_advice.input_is_srt = looks_like_srt(&app.ai_advice.input_text);
                app.ai_advice.show_input = false;
                submit_analysis(app, ctx);
            }
            let fmt_hint = if app.ai_advice.input_is_srt { tl!("Detected format: SRT") } else { tl!("Detected format: Plain text") };
            ui.label(RichText::new(fmt_hint).size(11.0).color(t.text_dim));
        });
    });
}

fn draw_error_banner(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, error: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 26))
        .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(RichText::new(error).size(12.0).color(t.text));
            ui.horizontal(|ui| {
                let retry = ui.button(RichText::new(tl!("Retry")).size(11.5));
                app.auto.add_response("aiAdvice.retry", &retry, tl!("Retry"));
                if retry.clicked() {
                    if app.ai_advice.input_text.trim().is_empty() {
                        let _ = if app.ai_advice.last_was_clip { open_for_selected_clips(app, ctx) } else { open_for_current_range(app, ctx) };
                    } else {
                        submit_analysis(app, ctx);
                    }
                }
            });
        });
}

fn draw_empty_state(app: &mut FilmcraftApp, _ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    ui.add_space(10.0);
    egui::Frame::NONE
        .fill(t.app_bg)
        .stroke(Stroke::new(1.0, t.separator))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.label(RichText::new(tl!("AI Editing Advice")).font(Tokens::semibold(13.5)).color(t.text));
            ui.add_space(4.0);
            ui.label(
                RichText::new(tl!(
                    "Right-click any clip on the timeline (or mark In / Out with I / O) and choose AI Editing Advice. You can also paste spoken script or SRT captions directly."
                ))
                .size(11.5)
                .color(t.text_dim),
            );
            if !app.ai_advice.show_input {
                ui.add_space(6.0);
                let btn = ui.add(egui::Button::new(RichText::new(tl!("Paste Script / SRT…")).size(11.5)).corner_radius(4.0));
                app.auto.add_response("aiAdvice.openPaste", &btn, tl!("Paste Script / SRT…"));
                if btn.clicked() {
                    app.ai_advice.show_input = true;
                }
            }
        });
}

fn draw_tabs_bar(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let sent_count = app.ai_advice.doc.as_ref().map_or(0, |d| d.sentences.len());
    let task_count = app.ai_advice.doc.as_ref().map_or(0, |d| checklist_total(&d.editor_checklists));
    let assets_count = app.ai_advice.assets_doc.as_ref().map_or(0, |d| d.total_shots);
    let source_count = app.ai_advice.source_plan.as_ref().map_or(0, |p| p.summary.total_recommended);

    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(3)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            let tabs = [
                (
                    Tab::Sentences,
                    "aiAdvice.tab.sentences",
                    if sent_count > 0 { tlf!("Sentences ({count})", count = sent_count) } else { tl!("Sentences").to_owned() },
                ),
                (
                    Tab::Checklists,
                    "aiAdvice.tab.checklists",
                    if task_count > 0 { tlf!("Checklists ({count})", count = task_count) } else { tl!("Checklists").to_owned() },
                ),
                (
                    Tab::Assets,
                    "aiAdvice.tab.assets",
                    if assets_count > 0 { tlf!("Recommended Assets ({count})", count = assets_count) } else { tl!("Recommended Assets").to_owned() },
                ),
                (
                    Tab::Sources,
                    "aiAdvice.tab.sources",
                    if source_count > 0 { tlf!("Sources ({count})", count = source_count) } else { tl!("Sources").to_owned() },
                ),
            ];
            for (kind, auto_id, label) in tabs {
                let active = app.ai_advice.tab == kind;
                let btn = ui.add(
                    egui::Button::new(RichText::new(&label).font(if active { Tokens::semibold(11.5) } else { Tokens::ui(11.5) }).color(if active {
                        t.text
                    } else {
                        t.text_dim
                    }))
                    .min_size(egui::vec2(0.0, 26.0))
                    .fill(if active { t.control_surface } else { Color32::TRANSPARENT })
                    .stroke(if active { Stroke::new(1.0, t.field_border) } else { Stroke::NONE })
                    .corner_radius(4.0),
                );
                app.auto.add_response(auto_id, &btn, &label);
                if btn.clicked() {
                    app.ai_advice.tab = kind;
                }
            }
        });
    });
}

fn draw_doc_summary_strip(ui: &mut egui::Ui, t: &Tokens, doc: &AnalysisDoc) {
    // Proportional 5px technique distribution strip + compact stats
    let total = doc.summary.total_sentences.max(doc.sentences.len()).max(1);
    let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 5.0), egui::Sense::hover());
    ui.painter().rect_filled(bar_rect, 2.5, t.separator);
    let mut x = bar_rect.min.x;
    let bar_w = bar_rect.width();
    let mut counted = 0usize;
    for &(key, _, hex) in &TECHNIQUES {
        let n = doc.summary.technique_counts.get(key).copied().unwrap_or(0);
        if n == 0 {
            continue;
        }
        counted += n;
        let seg_w = (bar_w * (n as f32 / total as f32)).max(2.0).min(bar_rect.max.x - x);
        let seg = Rect::from_min_size(egui::pos2(x, bar_rect.min.y), egui::vec2(seg_w, bar_rect.height()));
        ui.painter().rect_filled(seg, 1.5, parse_hex_color(hex).unwrap_or(t.accent));
        x += seg_w;
    }
    if counted == 0 && !doc.sentences.is_empty() {
        let act_w = bar_w * (doc.summary.action_sentences as f32 / total as f32);
        let seg = Rect::from_min_size(bar_rect.min, egui::vec2(act_w, bar_rect.height()));
        ui.painter().rect_filled(seg, 2.5, t.accent);
    }

    ui.horizontal(|ui| {
        let summary_text = tlf!("Packaging {action} / {total} sentences", action = doc.summary.action_sentences, total = doc.summary.total_sentences);
        ui.label(RichText::new(summary_text).size(11.0).color(t.text_dim));
        if !doc.total_duration_tc.is_empty() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(&doc.total_duration_tc).font(Tokens::mono(10.5)).color(t.text_faint));
            });
        }
    });
}

fn draw_sentences_tab(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, doc: &AnalysisDoc) {
    // Compact pill filter bar
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
        if draw_filter_pill(ui, t, tl!("All"), None, app.ai_advice.filter == TechniqueFilter::All, "aiAdvice.filter.all", &mut app.auto) {
            app.ai_advice.filter = TechniqueFilter::All;
        }
        if draw_filter_pill(
            ui,
            t,
            tl!("Packaging Only"),
            Some(t.accent),
            app.ai_advice.filter == TechniqueFilter::ActionOnly,
            "aiAdvice.filter.action",
            &mut app.auto,
        ) {
            app.ai_advice.filter = TechniqueFilter::ActionOnly;
        }

        let mut shown_keys: HashSet<&str> = HashSet::new();
        for &(key, fallback_label, hex) in &TECHNIQUES {
            let count = doc.summary.technique_counts.get(key).copied().unwrap_or(0);
            if count == 0 {
                continue;
            }
            shown_keys.insert(key);
            let sample = doc.sentences.iter().find(|s| s.primary_technique == key);
            let chip_color = sample.and_then(|s| parse_hex_color(&s.primary_color)).or_else(|| parse_hex_color(hex)).unwrap_or(t.accent);
            let active = matches!(&app.ai_advice.filter, TechniqueFilter::Technique(k) if k == key);
            let label_text = sample.map(|s| s.primary_short.as_str()).filter(|s| !s.is_empty()).unwrap_or_else(|| crate::i18n::t(fallback_label));
            let text = format!("{label_text} {count}");
            if draw_filter_pill(ui, t, &text, Some(chip_color), active, &format!("aiAdvice.filter.{key}"), &mut app.auto) {
                app.ai_advice.filter = TechniqueFilter::Technique(key.to_owned());
            }
        }
        for (key, &count) in &doc.summary.technique_counts {
            if count == 0 || shown_keys.contains(key.as_str()) {
                continue;
            }
            let sample = doc.sentences.iter().find(|s| s.primary_technique == *key);
            let chip_color = sample.and_then(|s| parse_hex_color(&s.primary_color)).unwrap_or(t.accent);
            let active = matches!(&app.ai_advice.filter, TechniqueFilter::Technique(k) if k == key);
            let label_text = sample
                .map(|s| {
                    if !s.primary_short.is_empty() {
                        s.primary_short.as_str()
                    } else if !s.primary_label.is_empty() {
                        s.primary_label.as_str()
                    } else {
                        key.as_str()
                    }
                })
                .unwrap_or(key.as_str());
            let text = format!("{label_text} {count}");
            if draw_filter_pill(ui, t, &text, Some(chip_color), active, &format!("aiAdvice.filter.{key}"), &mut app.auto) {
                app.ai_advice.filter = TechniqueFilter::Technique(key.clone());
            }
        }
    });

    ui.add_space(4.0);

    let playhead = app.session.playhead();
    let base_offset = timeline_offset_tick(app, doc);

    let mut shown = 0usize;
    for s in &doc.sentences {
        if !matches_filter(&app.ai_advice.filter, s) {
            continue;
        }
        shown += 1;
        let start_tick = base_offset + ms_to_tick(s.start_ms);
        let end_tick = base_offset + ms_to_tick(s.end_ms.max(s.start_ms + 200));
        let active_playhead = playhead >= start_tick && playhead < end_tick;
        if s.needs_action {
            draw_sentence_card(app, ctx, ui, t, s, start_tick, end_tick, active_playhead);
        } else {
            draw_breather_row(app, ui, t, s, start_tick, active_playhead);
        }
    }

    if shown == 0 {
        ui.add_space(8.0);
        ui.label(RichText::new(tl!("No sentences match the selected filter.")).size(12.0).color(t.text_dim));
    }
}

fn draw_filter_pill(
    ui: &mut egui::Ui,
    t: &Tokens,
    label: &str,
    dot_color: Option<Color32>,
    active: bool,
    auto_id: &str,
    auto: &mut crate::automation::Registry,
) -> bool {
    let accent = dot_color.unwrap_or(t.accent);
    let fill = if active { Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 48) } else { t.app_bg };
    let stroke = if active { Stroke::new(1.0, accent) } else { Stroke::new(1.0, t.separator) };
    let text_color = if active { t.text } else { t.text_dim };
    let shown = if dot_color.is_some() { format!("● {label}") } else { label.to_owned() };
    let btn = ui.add(
        egui::Button::new(RichText::new(&shown).size(10.5).color(if active { text_color } else { dot_color.unwrap_or(text_color) }))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(10.0),
    );
    auto.add_response(auto_id, &btn, label);
    btn.clicked()
}

fn draw_breather_row(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens, s: &SentenceAdvice, start_tick: Tick, active_playhead: bool) {
    let accent = parse_hex_color(&s.primary_color).unwrap_or(Color32::from_rgb(100, 116, 139));
    let fill = if active_playhead { Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28) } else { t.app_bg };
    let stroke = if active_playhead { Stroke::new(1.0, accent) } else { Stroke::new(1.0, t.separator) };

    let frame_resp =
        egui::Frame::NONE.fill(fill).stroke(stroke).corner_radius(4.0).inner_margin(egui::Margin { left: 10, right: 8, top: 4, bottom: 4 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                let tc_label = if !s.start_tc.is_empty() { s.start_tc.clone() } else { format_ms_tc(s.start_ms) };
                let seek = ui.add(egui::Button::new(RichText::new(&tc_label).font(Tokens::mono(10.5)).color(t.text_dim)).frame(false));
                app.auto.add_response(&format!("aiAdvice.sentence.{}.seek", s.index), &seek, &tc_label);
                if seek.on_hover_text(tl!("Jump playhead to this sentence")).clicked() {
                    app.session.set_playhead(start_tick);
                }
                paint_subtle_tag(ui, tl!("Breather"), accent);
                if !s.text.is_empty() {
                    ui.add(egui::Label::new(RichText::new(&s.text).size(11.0).color(t.text_faint)).truncate()).on_hover_text(&s.text);
                }
            });
        });

    let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.0, frame_resp.response.rect.height()));
    ui.painter().rect_filled(left_bar, 2.0, accent);
}

#[allow(clippy::too_many_arguments)]
fn draw_sentence_card(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    s: &SentenceAdvice,
    start_tick: Tick,
    end_tick: Tick,
    active_playhead: bool,
) {
    let badge_color = parse_hex_color(&s.primary_color).unwrap_or(t.accent);
    let fill = if active_playhead { Color32::from_rgba_unmultiplied(badge_color.r(), badge_color.g(), badge_color.b(), 22) } else { t.control_surface };
    let stroke = if active_playhead { Stroke::new(1.5, badge_color) } else { Stroke::new(1.0, t.separator) };
    let card_key = if s.sentence_id.is_empty() { format!("s-{}", s.index) } else { s.sentence_id.clone() };

    let frame_resp =
        egui::Frame::NONE.fill(fill).stroke(stroke).corner_radius(6.0).inner_margin(egui::Margin { left: 12, right: 10, top: 8, bottom: 8 }).show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

            // Row 1: Technique badge + secondary tags + clickable timecode + quick action buttons
            ui.horizontal_wrapped(|ui| {
                let badge_label = if !s.primary_short.is_empty() {
                    s.primary_short.as_str()
                } else if !s.primary_label.is_empty() {
                    s.primary_label.as_str()
                } else {
                    s.primary_technique.as_str()
                };
                paint_badge(ui, badge_label, badge_color);

                for sec in &s.secondary_techniques {
                    let sc = parse_hex_color(&sec.color).unwrap_or(t.text_dim);
                    let sl = if !sec.short.is_empty() { sec.short.as_str() } else { sec.label.as_str() };
                    if !sl.is_empty() {
                        paint_subtle_tag(ui, sl, sc);
                    }
                }

                let tc_label = if !s.start_tc.is_empty() && !s.end_tc.is_empty() {
                    format!("{} – {}", short_tc(&s.start_tc), short_tc(&s.end_tc))
                } else {
                    format!("{} – {}", format_ms_tc(s.start_ms), format_ms_tc(s.end_ms))
                };
                let seek = ui.add(
                    egui::Button::new(RichText::new(&tc_label).font(Tokens::mono(10.5)).color(t.hot_text))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(3.0),
                );
                app.auto.add_response(&format!("aiAdvice.sentence.{}.seek", s.index), &seek, &tc_label);
                if seek.on_hover_text(tl!("Jump playhead to this sentence")).clicked() {
                    app.session.set_playhead(start_tick);
                }

                if active_playhead {
                    ui.label(RichText::new(tl!("NOW")).font(Tokens::semibold(10.0)).color(badge_color));
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let add_m = ui.add(egui::Button::new(RichText::new(tl!("+ Marker")).size(10.5)).corner_radius(4.0)).on_hover_text(tl!("Add Marker"));
                    app.auto.add_response(&format!("aiAdvice.sentence.{}.addMarker", s.index), &add_m, tl!("Add Marker"));
                    if add_m.clicked() {
                        match add_sentence_marker(&mut app.session, s, start_tick, end_tick) {
                            Ok(true) => app.ui.status = tlf!("Added timeline marker at {tc}.", tc = s.start_tc),
                            Ok(false) => app.ui.status = tl!("Marker already exists at this position.").to_owned(),
                            Err(e) => app.ui.status = e,
                        }
                    }

                    if s.primary_technique == "host_punch_in" {
                        let punch = ui.add(
                            egui::Button::new(RichText::new(tl!("Punch-In 120%")).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                                .fill(Color32::from_rgb(217, 119, 6))
                                .corner_radius(4.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.sentence.{}.punchIn", s.index), &punch, tl!("Apply Punch-In 120%"));
                        if punch.clicked() {
                            match apply_host_punch_in(&mut app.session, start_tick, end_tick) {
                                Ok(()) => app.ui.status = tlf!("Applied 120% punch-in at {tc} (Ctrl+Z to undo).", tc = s.start_tc),
                                Err(e) => app.ui.status = e,
                            }
                        }
                    }
                });
            });

            // Row 2: Spoken dialogue (clean softer quote)
            if !s.text.is_empty() {
                ui.label(RichText::new(&s.text).font(Tokens::ui(11.5)).color(t.text_dim));
            }

            // Row 3: Prominent Action Callout (primary focal point)
            if !s.editor_action.is_empty() || !s.highlight_keywords.is_empty() {
                egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 6)).show(
                    ui,
                    |ui| {
                        ui.set_width(ui.available_width());
                        if !s.editor_action.is_empty() {
                            ui.label(RichText::new(&s.editor_action).font(Tokens::semibold(12.0)).color(t.text));
                        }
                        if !s.highlight_keywords.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(tl!("Keywords:")).size(10.5).color(t.text_faint));
                                for kw in &s.highlight_keywords {
                                    paint_subtle_tag(ui, kw, Color32::from_rgb(6, 182, 212));
                                }
                            });
                        }
                    },
                );
            }

            // Row 4: Copyable asset search terms (compact pills)
            if !s.asset_search_terms.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    ui.label(RichText::new(tl!("Search:")).size(10.5).color(t.text_faint));
                    for (ti, term) in s.asset_search_terms.iter().enumerate() {
                        let btn = ui.add(
                            egui::Button::new(RichText::new(term).size(10.5).color(t.text))
                                .fill(t.panel_bg)
                                .stroke(Stroke::new(1.0, t.field_border))
                                .corner_radius(10.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.sentence.{}.term.{ti}", s.index), &btn, term);
                        if btn.on_hover_text(tl!("Click to copy search term")).clicked() {
                            ctx.copy_text(term.clone());
                            app.ui.status = tlf!("Copied search term: {term}", term = term);
                        }
                    }
                });
            }

            // Row 5: Progressive-disclosure footer (Details + References + Role)
            let has_details = !s.reason.is_empty() || !s.sfx_cue.is_empty() || !s.ae_templates.is_empty();
            let has_refs = !s.reference_examples.is_empty();
            if has_details || has_refs || !s.editor_role.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    if has_details {
                        let expanded = app.ai_advice.expanded_details.contains(&card_key);
                        let label = if expanded { tl!("Hide Details ▾") } else { tl!("Details ▸") };
                        let btn = ui.add(egui::Button::new(RichText::new(label).size(10.5).color(t.text_dim)).frame(false));
                        app.auto.add_response(&format!("aiAdvice.sentence.{}.details", s.index), &btn, label);
                        if btn.clicked() {
                            toggle_checked(&mut app.ai_advice.expanded_details, &card_key, !expanded);
                        }
                    }

                    if has_refs {
                        let expanded = app.ai_advice.expanded_refs.contains(&card_key);
                        let label = if expanded {
                            tlf!("Hide References ({count}) ▾", count = s.reference_examples.len())
                        } else {
                            tlf!("References ({count}) ▸", count = s.reference_examples.len())
                        };
                        let btn = ui.add(egui::Button::new(RichText::new(&label).size(10.5).color(t.hot_text)).frame(false));
                        app.auto.add_response(&format!("aiAdvice.sentence.{}.refs", s.index), &btn, &label);
                        if btn.clicked() {
                            toggle_checked(&mut app.ai_advice.expanded_refs, &card_key, !expanded);
                        }
                    }

                    if !s.editor_role.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(&s.editor_role).size(10.5).color(t.text_faint));
                        });
                    }
                });
            }

            // Collapsible Details Drawer (Reason + SFX + AE Templates)
            if has_details && app.ai_advice.expanded_details.contains(&card_key) {
                egui::Frame::NONE.fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(7)).show(
                    ui,
                    |ui| {
                        ui.set_width(ui.available_width());
                        if !s.reason.is_empty() {
                            ui.label(RichText::new(tlf!("Why: {reason}", reason = s.reason)).size(11.0).color(t.text_dim));
                        }
                        if !s.sfx_cue.is_empty() {
                            ui.label(RichText::new(tlf!("SFX: {sfx}", sfx = s.sfx_cue)).size(11.0).color(t.text_dim));
                        }
                        if !s.ae_templates.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(tl!("Templates:")).size(11.0).color(t.text_faint));
                                for (ti, tpl) in s.ae_templates.iter().enumerate() {
                                    let caption = if tpl.source.is_empty() { tpl.name.clone() } else { format!("{} · {}", tpl.name, tpl.source) };
                                    let btn = ui.add(egui::Button::new(RichText::new(&caption).size(11.0).color(t.hot_text)).frame(false));
                                    app.auto.add_response(&format!("aiAdvice.sentence.{}.tpl.{ti}", s.index), &btn, &caption);
                                    if btn.clicked() && !tpl.url.is_empty() {
                                        crate::links::open(app, ctx, &tpl.url);
                                    }
                                }
                            });
                        }
                    },
                );
            }

            // Collapsible Reference Examples Drawer
            if has_refs && app.ai_advice.expanded_refs.contains(&card_key) {
                for (ri, ex) in s.reference_examples.iter().enumerate() {
                    egui::Frame::NONE.fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(7)).show(
                        ui,
                        |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                let heading = if !ex.title.is_empty() { ex.title.as_str() } else { ex.case_id.as_str() };
                                ui.label(RichText::new(heading).font(Tokens::semibold(11.5)).color(t.text));
                                if !ex.time_tc.is_empty() {
                                    ui.label(RichText::new(&ex.time_tc).font(Tokens::mono(10.5)).color(t.text_faint));
                                }
                                if !ex.case_id.is_empty() {
                                    let open = ui.add(
                                        egui::Button::new(RichText::new(tl!("Open Reference Clip")).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                                            .fill(t.accent)
                                            .corner_radius(4.0),
                                    );
                                    app.auto.add_response(&format!("aiAdvice.sentence.{}.ref.{ri}.open", s.index), &open, tl!("Open Reference Clip"));
                                    if open.clicked() {
                                        let url = reference_clip_url(&ex.case_id);
                                        crate::links::open(app, ctx, &url);
                                    }
                                }
                            });
                            if !ex.visual_chain.is_empty() {
                                ui.label(RichText::new(ex.visual_chain.join(" → ")).size(11.0).color(t.text_dim));
                            }
                            if !ex.reason.is_empty() {
                                ui.label(RichText::new(&ex.reason).size(11.0).color(t.text_dim));
                            }
                        },
                    );
                }
            }
        });

    // 3px vertical left color bar for instant technique scanning
    let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.5, frame_resp.response.rect.height()));
    ui.painter().rect_filled(left_bar, 2.0, badge_color);
}

fn short_tc(tc: &str) -> &str {
    // Trim trailing `.000` milliseconds for cleaner display when exact seconds.
    tc.strip_suffix(".000").or_else(|| tc.strip_suffix(",000")).unwrap_or(tc)
}

fn draw_checklists_tab(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, doc: &AnalysisDoc) {
    let base_offset = timeline_offset_tick(app, doc);
    let cl = &doc.editor_checklists;
    let total = checklist_total(cl);
    if total == 0 {
        ui.add_space(8.0);
        ui.label(RichText::new(tl!("No packaging tasks required for this segment.")).size(12.0).color(t.text_dim));
        return;
    }

    let done = app.ai_advice.checked_tasks.len().min(total);
    ui.horizontal(|ui| {
        ui.label(RichText::new(tlf!("Completed {done} / {total}", done = done, total = total)).font(Tokens::semibold(11.5)).color(t.text));
    });
    let (pbar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
    ui.painter().rect_filled(pbar, 2.0, t.separator);
    let frac = done as f32 / total as f32;
    if frac > 0.0 {
        ui.painter().rect_filled(Rect::from_min_size(pbar.min, egui::vec2(pbar.width() * frac, pbar.height())), 2.0, t.accent);
    }
    ui.add_space(4.0);

    draw_media_checklist_group(app, ctx, ui, t, "broll", tl!("B-Roll & Stock Footage"), "#38bdf8", &cl.broll_to_find, base_offset);
    draw_media_checklist_group(app, ctx, ui, t, "news", tl!("Interviews & News Clips"), "#ef4444", &cl.interviews_news_to_find, base_offset);
    draw_media_checklist_group(app, ctx, ui, t, "doc", tl!("Documentary & Film Clips"), "#a855f7", &cl.documentary_film_to_find, base_offset);
    draw_ae_checklist_group(app, ctx, ui, t, &cl.ae_mg_tasks, base_offset);
    draw_punch_checklist_group(app, ui, t, &cl.punch_in_cues, base_offset);
}

fn draw_checklist_group_header(
    app: &mut FilmcraftApp,
    ui: &mut egui::Ui,
    t: &Tokens,
    group_key: &str,
    heading: &str,
    color: Color32,
    (done, total): (usize, usize),
) -> bool {
    let collapsed = app.ai_advice.collapsed_groups.contains(group_key);
    let chevron = if collapsed { "▸" } else { "▾" };
    let resp =
        egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 5)).show(ui, |ui| {
            ui.horizontal(|ui| {
                let toggle = ui.add(egui::Button::new(RichText::new(format!("{chevron} ● {heading}")).font(Tokens::semibold(11.5)).color(color)).frame(false));
                app.auto.add_response(&format!("aiAdvice.checkGroup.{group_key}"), &toggle, heading);
                if toggle.clicked() {
                    toggle_checked(&mut app.ai_advice.collapsed_groups, group_key, !collapsed);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("{done} / {total}")).font(Tokens::mono(10.5)).color(if done == total { color } else { t.text_dim }));
                });
            });
        });
    let _ = resp;
    !app.ai_advice.collapsed_groups.contains(group_key)
}

#[allow(clippy::too_many_arguments)]
fn draw_media_checklist_group(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    group_key: &str,
    heading: &str,
    hex: &str,
    items: &[ChecklistMediaItem],
    base_offset: Tick,
) {
    if items.is_empty() {
        return;
    }
    let color = parse_hex_color(hex).unwrap_or(t.accent);
    let done = (0..items.len()).filter(|i| app.ai_advice.checked_tasks.contains(&format!("{group_key}-{i}"))).count();
    if !draw_checklist_group_header(app, ui, t, group_key, heading, color, (done, items.len())) {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        let task_id = format!("{group_key}-{idx}");
        let mut checked = app.ai_advice.checked_tasks.contains(&task_id);
        let fill = if checked { t.app_bg } else { t.control_surface };
        egui::Frame::NONE.fill(fill).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(7)).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.checkbox(&mut checked, "").changed() {
                    toggle_checked(&mut app.ai_advice.checked_tasks, &task_id, checked);
                }
                draw_timecode_seek(app, ui, t, short_tc(&item.timecode), base_offset, &format!("aiAdvice.check.{task_id}.seek"));
                if !item.action.is_empty() {
                    let mut rt = RichText::new(&item.action).font(Tokens::semibold(11.5)).color(if checked { t.text_faint } else { t.text });
                    if checked {
                        rt = rt.strikethrough();
                    }
                    ui.label(rt);
                }
            });
            if !item.sentence.is_empty() {
                let mut rt = RichText::new(&item.sentence).size(11.0).color(if checked { t.text_faint } else { t.text_dim });
                if checked {
                    rt = rt.strikethrough();
                }
                ui.label(rt);
            }
            if !item.search_terms.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    for (ti, term) in item.search_terms.iter().enumerate() {
                        let b = ui.add(
                            egui::Button::new(RichText::new(term).size(10.5)).fill(t.panel_bg).stroke(Stroke::new(1.0, t.field_border)).corner_radius(10.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.check.{task_id}.term.{ti}"), &b, term);
                        if b.on_hover_text(tl!("Click to copy search term")).clicked() {
                            ctx.copy_text(term.clone());
                            app.ui.status = tlf!("Copied search term: {term}", term = term);
                        }
                    }
                });
            }
        });
    }
}

fn draw_ae_checklist_group(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, items: &[ChecklistAeMgItem], base_offset: Tick) {
    if items.is_empty() {
        return;
    }
    let color = parse_hex_color("#ec4899").unwrap_or(t.accent);
    let done = (0..items.len()).filter(|i| app.ai_advice.checked_tasks.contains(&format!("ae-{i}"))).count();
    if !draw_checklist_group_header(app, ui, t, "ae", tl!("AE / Motion Graphics Tasks"), color, (done, items.len())) {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        let task_id = format!("ae-{idx}");
        let mut checked = app.ai_advice.checked_tasks.contains(&task_id);
        let fill = if checked { t.app_bg } else { t.control_surface };
        egui::Frame::NONE.fill(fill).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(7)).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.checkbox(&mut checked, "").changed() {
                    toggle_checked(&mut app.ai_advice.checked_tasks, &task_id, checked);
                }
                draw_timecode_seek(app, ui, t, short_tc(&item.timecode), base_offset, &format!("aiAdvice.check.{task_id}.seek"));
                if !item.technique.is_empty() {
                    paint_subtle_tag(ui, &item.technique, color);
                }
            });
            if !item.action.is_empty() {
                let mut rt = RichText::new(&item.action).font(Tokens::semibold(11.5)).color(if checked { t.text_faint } else { t.text });
                if checked {
                    rt = rt.strikethrough();
                }
                ui.label(rt);
            }
            if !item.sentence.is_empty() {
                let mut rt = RichText::new(&item.sentence).size(11.0).color(if checked { t.text_faint } else { t.text_dim });
                if checked {
                    rt = rt.strikethrough();
                }
                ui.label(rt);
            }
            if !item.keywords.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for kw in &item.keywords {
                        paint_subtle_tag(ui, kw, Color32::from_rgb(6, 182, 212));
                    }
                });
            }
            if !item.templates.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for (ti, tpl) in item.templates.iter().enumerate() {
                        let btn = ui.add(egui::Button::new(RichText::new(&tpl.name).size(11.0).color(t.hot_text)).frame(false));
                        app.auto.add_response(&format!("aiAdvice.check.{task_id}.tpl.{ti}"), &btn, &tpl.name);
                        if btn.clicked() && !tpl.url.is_empty() {
                            crate::links::open(app, ctx, &tpl.url);
                        }
                    }
                });
            }
        });
    }
}

fn draw_punch_checklist_group(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens, items: &[ChecklistPunchInItem], base_offset: Tick) {
    if items.is_empty() {
        return;
    }
    let color = parse_hex_color("#f59e0b").unwrap_or(t.accent);
    let done = (0..items.len()).filter(|i| app.ai_advice.checked_tasks.contains(&format!("punch-{i}"))).count();
    if !draw_checklist_group_header(app, ui, t, "punch", tl!("Host Punch-In Cues"), color, (done, items.len())) {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        let task_id = format!("punch-{idx}");
        let mut checked = app.ai_advice.checked_tasks.contains(&task_id);
        let fill = if checked { t.app_bg } else { t.control_surface };
        egui::Frame::NONE.fill(fill).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(7)).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.checkbox(&mut checked, "").changed() {
                    toggle_checked(&mut app.ai_advice.checked_tasks, &task_id, checked);
                }
                draw_timecode_seek(app, ui, t, short_tc(&item.timecode), base_offset, &format!("aiAdvice.check.{task_id}.seek"));
                if !item.action.is_empty() {
                    let mut rt = RichText::new(&item.action).font(Tokens::semibold(11.5)).color(if checked { t.text_faint } else { t.text });
                    if checked {
                        rt = rt.strikethrough();
                    }
                    ui.label(rt);
                }
            });
            if !item.sentence.is_empty() {
                let mut rt = RichText::new(&item.sentence).size(11.0).color(if checked { t.text_faint } else { t.text_dim });
                if checked {
                    rt = rt.strikethrough();
                }
                ui.label(rt);
            }
            if !item.sfx_cue.is_empty() {
                ui.label(RichText::new(tlf!("SFX: {sfx}", sfx = item.sfx_cue)).size(10.5).color(t.text_faint));
            }
        });
    }
}

fn draw_timecode_seek(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens, timecode: &str, base_offset: Tick, auto_id: &str) {
    let seek = ui.add(
        egui::Button::new(RichText::new(timecode).font(Tokens::mono(10.5)).color(t.hot_text))
            .fill(t.app_bg)
            .stroke(Stroke::new(1.0, t.separator))
            .corner_radius(3.0),
    );
    app.auto.add_response(auto_id, &seek, timecode);
    if seek.clicked()
        && let Some(ms) = parse_tc_start_ms(timecode)
    {
        app.session.set_playhead(base_offset + ms_to_tick(ms));
    }
}

fn toggle_checked(set: &mut HashSet<String>, key: &str, checked: bool) {
    if checked {
        set.insert(key.to_owned());
    } else {
        set.remove(key);
    }
}

fn paint_badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::NONE.fill(color).corner_radius(3.0).inner_margin(egui::Margin::symmetric(6, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).font(Tokens::semibold(10.5)).color(Color32::WHITE));
    });
}

fn paint_subtle_tag(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 36))
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120)))
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).color(color));
        });
}

fn checklist_total(cl: &EditorChecklists) -> usize {
    cl.broll_to_find.len() + cl.interviews_news_to_find.len() + cl.documentary_film_to_find.len() + cl.ae_mg_tasks.len() + cl.punch_in_cues.len()
}

fn matches_filter(filter: &TechniqueFilter, s: &SentenceAdvice) -> bool {
    match filter {
        TechniqueFilter::All => true,
        TechniqueFilter::ActionOnly => s.needs_action,
        TechniqueFilter::Technique(t) => s.primary_technique == *t,
    }
}

fn timeline_offset_tick(app: &FilmcraftApp, doc: &AnalysisDoc) -> Tick {
    // SRT inputs already carry absolute sequence timestamps; plain-text inputs
    // have analyzer-estimated relative timestamps starting at 00:00:00, so anchor
    // them at the selected In point.
    if doc.input_format == "srt" { Tick::ZERO } else { app.ai_advice.range.map_or(Tick::ZERO, |r| r.start) }
}

fn submit_analysis(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let text = app.ai_advice.input_text.trim().to_owned();
    if text.is_empty() {
        app.ai_advice.error = Some(tl!("Please paste spoken script or SRT captions before starting analysis.").to_owned());
        return;
    }
    let is_srt = app.ai_advice.input_is_srt || looks_like_srt(&text);
    let title = analysis_title(app);
    let payload = json!({
        "title": title,
        "text": text,
        "is_srt": is_srt,
        "save": true,
    });
    app.ai_advice.error = None;
    app.ai_advice.analyzing_audio = false;

    if let Some(hook) = &app.hooks.packaging_analyze {
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        app.ai_advice.pending = Some(rx);
        hook(
            "analyze".to_owned(),
            payload,
            Box::new(move |result| {
                let parsed = result.and_then(|value| {
                    serde_json::from_value::<AnalysisDoc>(value).map_err(|e| tlf!("Invalid AI packaging analyzer response: {error}", error = e.to_string()))
                });
                let _ = tx.send(parsed);
                ctx_clone.request_repaint();
            }),
        );
        return;
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        match std::thread::Builder::new().name("filmcraft-packaging-analyzer".into()).spawn(move || {
            let result = analyze_native(&payload);
            let _ = tx.send(result);
            ctx_clone.request_repaint();
        }) {
            Ok(_) => app.ai_advice.pending = Some(rx),
            Err(e) => app.ai_advice.error = Some(e.to_string()),
        }
    }

    #[cfg(target_arch = "wasm32")]
    {
        app.ai_advice.error = Some(tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned());
    }
}

fn submit_range_analysis(app: &mut FilmcraftApp, ctx: &egui::Context, range: RangeAnchor, segments: Vec<RangeSegment>) {
    let payload = json!({
        "title": analysis_title(app),
        "range_start_ms": tick_to_ms(range.start),
        "range_end_ms": tick_to_ms(range.end),
        "save": true,
        "segments": segments,
    });
    app.ai_advice.error = None;
    app.ai_advice.analyzing_audio = true;
    if let Some(hook) = &app.hooks.packaging_analyze {
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        app.ai_advice.pending = Some(rx);
        hook(
            "analyze-range".to_owned(),
            payload,
            Box::new(move |result| {
                let parsed = result.and_then(|value| {
                    serde_json::from_value::<AnalysisDoc>(value).map_err(|e| tlf!("Invalid AI packaging analyzer response: {error}", error = e.to_string()))
                });
                let _ = tx.send(parsed);
                ctx_clone.request_repaint();
            }),
        );
    }
}

fn draw_assets_loading_state(ui: &mut egui::Ui, t: &Tokens, count: usize) {
    ui.add_space(12.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.add_space(4.0);
            let headline = tlf!("Analyzing {count} selected clip(s) and searching local FilmLibrary…", count = count.max(1));
            ui.label(RichText::new(headline).font(Tokens::semibold(12.5)).color(t.text));
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(tl!("Transcribing spoken dialogue (if needed), generating visual queries, and querying Z:\\FilmLibrary (127.0.0.1:8765)."))
                .size(11.0)
                .color(t.text_dim),
        );
    });
}

fn draw_assets_error_banner(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, error: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 26))
        .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(RichText::new(error).size(12.0).color(t.text));
            let retry = ui.button(RichText::new(tl!("Retry")).size(11.5));
            app.auto.add_response("aiAdvice.assetsRetry", &retry, tl!("Retry"));
            if retry.clicked()
                && let Err(e) = search_assets_for_selected_clips(app, ctx)
            {
                app.ui.status = e;
            }
        });
}

fn draw_assets_empty_state(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    ui.add_space(10.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.label(RichText::new(tl!("Recommended Assets")).font(Tokens::semibold(13.5)).color(t.text));
        ui.add_space(4.0);
        ui.label(
            RichText::new(tl!(
                "Select one or more clips on the timeline, right-click and choose Search Editing Assets to find matching footage in your local FilmLibrary for every selected clip."
            ))
            .size(11.5)
            .color(t.text_dim),
        );
        ui.add_space(8.0);
        let can_search = clip_enabled(&app.session) && app.ai_advice.assets_pending.is_none();
        let count = selected_clip_units(&app.session).len();
        let label = if count > 1 {
            tlf!("Search Editing Assets ({count} clips)", count = count)
        } else {
            tl!("Search Selected Clips").to_owned()
        };
        let btn = ui.add_enabled(
            can_search,
            egui::Button::new(RichText::new(&label).font(Tokens::semibold(12.0)).color(if can_search { Color32::WHITE } else { t.text_dim }))
                .fill(if can_search { t.accent } else { t.field_bg })
                .corner_radius(4.0),
        );
        app.auto.add_response("aiAdvice.emptySearchAssets", &btn, &label);
        if btn.clicked()
            && let Err(e) = search_assets_for_selected_clips(app, ctx)
        {
            app.ui.status = e;
        }
    });
}

fn draw_assets_tab(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, doc: &ClipAssetSearchDoc) {
    // Summary bar
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let summary = tlf!("Searched {clips} clip(s) · {shots} matched shots", clips = doc.total_clips, shots = doc.total_shots);
            ui.label(RichText::new(summary).font(Tokens::semibold(12.0)).color(t.text));
            if doc.film_library_online {
                paint_badge(ui, &tlf!("FilmLibrary ({count})", count = doc.film_library_count), Color32::from_rgb(16, 185, 129));
            } else {
                paint_badge(ui, tl!("FilmLibrary Offline"), Color32::from_rgb(239, 68, 68));
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            let can_rescan = clip_enabled(&app.session) && app.ai_advice.assets_pending.is_none();
            let rescan = ui.add_enabled(
                can_rescan,
                egui::Button::new(RichText::new(tl!("Search Selected Clips")).size(10.5).color(if can_rescan { Color32::WHITE } else { t.text_dim }))
                    .fill(if can_rescan { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.assets.rescan", &rescan, tl!("Search Selected Clips"));
            if rescan.clicked()
                && let Err(e) = search_assets_for_selected_clips(app, ctx)
            {
                app.ui.status = e;
            }
            if !doc.film_library_url.is_empty() {
                let open_lib = ui.add(egui::Button::new(RichText::new(tl!("Open FilmLibrary")).size(10.5).color(t.hot_text)).frame(false));
                app.auto.add_response("aiAdvice.assets.openLibrary", &open_lib, tl!("Open FilmLibrary"));
                if open_lib.clicked() {
                    crate::links::open(app, ctx, &doc.film_library_url);
                }
            }
        });
    });

    for (ci, clip) in doc.clips.iter().enumerate() {
        let group_key = format!("asset-clip-{}", clip.clip_index);
        let heading = format!("{} {}/{} · {}", tl!("Fragment"), clip.clip_index, doc.total_clips.max(1), clip.label);
        let accent = parse_hex_color(TECHNIQUES[ci % TECHNIQUES.len()].2).unwrap_or(t.accent);
        if !draw_checklist_group_header(app, ui, t, &group_key, &heading, accent, (clip.shots.len(), clip.shots.len())) {
            continue;
        }

        // Clip context header card
        let header_resp = egui::Frame::NONE
            .fill(t.control_surface)
            .stroke(Stroke::new(1.0, t.separator))
            .corner_radius(6.0)
            .inner_margin(egui::Margin { left: 12, right: 10, top: 8, bottom: 8 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

                ui.horizontal_wrapped(|ui| {
                    let tc_label = format!("{} – {}", clip.start_tc, clip.end_tc);
                    let jump = ui.add(
                        egui::Button::new(RichText::new(&tc_label).font(Tokens::mono(10.5)).color(t.hot_text))
                            .fill(t.app_bg)
                            .stroke(Stroke::new(1.0, t.separator))
                            .corner_radius(3.0),
                    );
                    app.auto.add_response(&format!("aiAdvice.assetClip.{ci}.jump"), &jump, &tc_label);
                    if jump.on_hover_text(tl!("Jump playhead to this clip")).clicked() {
                        app.session.set_playhead(ms_to_tick(clip.start_ms));
                    }
                    if !clip.topic.is_empty() {
                        paint_badge(ui, &clip.topic, accent);
                    }
                });

                if !clip.spoken_text.is_empty() {
                    let snippet: String = clip.spoken_text.chars().take(120).collect();
                    let shown = if clip.spoken_text.chars().count() > 120 { format!("“{snippet}…”") } else { format!("“{snippet}”") };
                    ui.label(RichText::new(shown).size(11.0).color(t.text_dim));
                }

                if !clip.visual_direction.is_empty() {
                    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 5)).show(
                        ui,
                        |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(&clip.visual_direction).font(Tokens::semibold(11.5)).color(t.text));
                        },
                    );
                }

                if !clip.library_queries.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        ui.label(RichText::new(tl!("Search:")).size(10.5).color(t.text_faint));
                        for (qi, q) in clip.library_queries.iter().enumerate() {
                            let pill = ui.add(
                                egui::Button::new(RichText::new(q).size(10.5).color(t.text))
                                    .fill(t.app_bg)
                                    .stroke(Stroke::new(1.0, t.separator))
                                    .corner_radius(3.0),
                            );
                            app.auto.add_response(&format!("aiAdvice.assetClip.{ci}.q.{qi}"), &pill, q);
                            if pill.on_hover_text(tl!("Click to copy search term")).clicked() {
                                ctx.copy_text(q.clone());
                                app.ui.status = tlf!("Copied search term: {term}", term = q);
                            }
                        }
                    });
                }

                if clip.shots.is_empty() {
                    ui.label(
                        RichText::new(if doc.film_library_online {
                            tl!("No close local FilmLibrary shots matched yet. You can search public videos below to download into FilmLibrary.")
                        } else {
                            tl!("Local FilmLibrary (127.0.0.1:8765) is offline. Start FilmLibrary or search public videos below.")
                        })
                        .size(11.0)
                        .color(t.text_dim),
                    );
                } else {
                    for (si, shot) in clip.shots.iter().enumerate() {
                        draw_library_shot_card(app, ctx, ui, t, (ci, si), clip.start_ms, shot);
                    }
                }

                if let Some(ext_q) = clip.external_queries.first().filter(|s| !s.is_empty()) {
                    ui.horizontal_wrapped(|ui| {
                        let dl_more = ui.add(
                            egui::Button::new(RichText::new(tl!("Search Public Videos to Download")).size(10.5).color(t.hot_text))
                                .fill(t.app_bg)
                                .stroke(Stroke::new(1.0, t.separator))
                                .corner_radius(4.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.assetClip.{ci}.extSearch"), &dl_more, tl!("Search Public Videos to Download"));
                        if dl_more.on_hover_text(ext_q).clicked() {
                            app.ai_advice.quick_media_input = ext_q.clone();
                            app.ai_advice.tab = Tab::Sources;
                            request_media_search(app, ctx, "__quick__", ext_q, 5);
                        }
                    });
                }
            });

        let left_bar = Rect::from_min_size(header_resp.response.rect.min, egui::vec2(3.5, header_resp.response.rect.height()));
        ui.painter().rect_filled(left_bar, 2.0, accent);
    }
}

fn draw_library_shot_card(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (clip_idx, shot_idx): (usize, usize),
    clip_start_ms: u64,
    shot: &LibraryShotHit,
) {
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);

        ui.horizontal_wrapped(|ui| {
            let pct = (shot.score * 100.0).round().clamp(0.0, 100.0) as u32;
            paint_badge(ui, &format!("{pct}%"), Color32::from_rgb(16, 185, 129));
            ui.label(RichText::new(&shot.film).font(Tokens::semibold(11.5)).color(t.text));
            if !shot.timecode.is_empty() {
                let dur_text = format!("{} · {:.1}s", shot.timecode, shot.duration_sec);
                ui.label(RichText::new(dur_text).font(Tokens::mono(10.0)).color(t.text_faint));
            }
        });

        if !shot.description.is_empty() {
            ui.label(RichText::new(&shot.description).size(11.0).color(t.text_dim));
        }
        if !shot.dialogue.is_empty() {
            ui.label(RichText::new(tlf!("Dialogue: {text}", text = shot.dialogue)).size(10.5).color(t.hot_text));
        }

        if !shot.tags.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                for tag in &shot.tags {
                    paint_subtle_tag(ui, tag, t.text_dim);
                }
            });
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            if !shot.clip_url.is_empty() {
                let prev = ui.add(egui::Button::new(RichText::new(tl!("Preview Shot")).size(10.5).color(Color32::WHITE)).fill(t.accent).corner_radius(3.0));
                app.auto.add_response(&format!("aiAdvice.shot.{clip_idx}.{shot_idx}.preview"), &prev, tl!("Preview Shot"));
                if prev.clicked() {
                    crate::links::open(app, ctx, &shot.clip_url);
                }
            }
            if !shot.download_url.is_empty() {
                let dl = ui.add(egui::Button::new(RichText::new(tl!("Download Clip")).size(10.5)).corner_radius(3.0));
                app.auto.add_response(&format!("aiAdvice.shot.{clip_idx}.{shot_idx}.download"), &dl, tl!("Download Clip"));
                if dl.clicked() {
                    crate::links::open(app, ctx, &shot.download_url);
                }
            }
            let jump = ui.add(egui::Button::new(RichText::new(tl!("Jump to Clip")).size(10.5).color(t.hot_text)).frame(false));
            if jump.clicked() {
                app.session.set_playhead(ms_to_tick(clip_start_ms));
            }
        });
    });
}

fn draw_source_loading_state(ui: &mut egui::Ui, t: &Tokens, transcribing: bool) {
    ui.add_space(12.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.add_space(4.0);
            let headline = if transcribing {
                tl!("Transcribing full sequence and recommending sources to download…")
            } else {
                tl!("Generating whole-project download list (movies, documentaries, YouTube & interviews)…")
            };
            ui.label(RichText::new(headline).font(Tokens::semibold(12.5)).color(t.text));
        });
        ui.add_space(4.0);
        ui.label(RichText::new(tl!("Cross-checking against your local FilmLibrary (127.0.0.1:8765).")).size(11.0).color(t.text_dim));
    });
}

fn draw_source_error_banner(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, error: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 26))
        .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(RichText::new(error).size(12.0).color(t.text));
            let retry = ui.button(RichText::new(tl!("Retry")).size(11.5));
            app.auto.add_response("aiAdvice.sourceRetry", &retry, tl!("Retry"));
            if retry.clicked() {
                request_whole_project_source_plan(app, ctx);
            }
        });
}

fn draw_sources_empty_state(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    ui.add_space(10.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.label(RichText::new(tl!("Whole-Film Download List")).font(Tokens::semibold(13.5)).color(t.text));
        ui.add_space(4.0);
        ui.label(
            RichText::new(tl!(
                "Analyze the entire sequence to recommend real movies, documentaries, YouTube videos, and public interviews to download into your local FilmLibrary before searching shots."
            ))
            .size(11.5)
            .color(t.text_dim),
        );
        ui.add_space(8.0);
        let can_plan = app.session.active_sequence().is_some() && app.ai_advice.source_pending.is_none();
        let btn = ui.add_enabled(
            can_plan,
            egui::Button::new(RichText::new(tl!("Generate Whole-Film Source List")).font(Tokens::semibold(12.0)).color(Color32::WHITE))
                .fill(t.accent)
                .corner_radius(4.0),
        );
        app.auto.add_response("aiAdvice.emptyGenerateSourcePlan", &btn, tl!("Generate Whole-Film Source List"));
        if btn.clicked() {
            request_whole_project_source_plan(app, ctx);
        }
    });
}

fn draw_sources_tab(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, plan: &SourcePlanDoc) {
    // Summary & local FilmLibrary status card
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let summary = tlf!(
                "{total} sources · {in_lib} in library · {to_dl} to download",
                total = plan.summary.total_recommended,
                in_lib = plan.summary.in_library_count,
                to_dl = plan.summary.to_download_count
            );
            ui.label(RichText::new(summary).font(Tokens::semibold(12.0)).color(t.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !plan.film_library_url.is_empty() {
                    let open_lib = ui.add(egui::Button::new(RichText::new(tl!("Open FilmLibrary")).size(10.5).color(t.hot_text)).frame(false));
                    app.auto.add_response("aiAdvice.sources.openLibrary", &open_lib, tl!("Open FilmLibrary"));
                    if open_lib.clicked() {
                        crate::links::open(app, ctx, &plan.film_library_url);
                    }
                }
            });
        });

        if !plan.editor_note.is_empty() {
            ui.add_space(2.0);
            ui.label(RichText::new(&plan.editor_note).size(11.5).color(t.text_dim));
        }

        if !plan.core_themes.is_empty() {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                for theme in &plan.core_themes {
                    paint_subtle_tag(ui, theme, t.accent);
                }
            });
        }

        if !plan.film_library_dir.is_empty() {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                let dir_label = tlf!("Save downloads to: {dir}", dir = plan.film_library_dir);
                let copy_dir = ui.add(egui::Button::new(RichText::new(&dir_label).font(Tokens::mono(10.5)).color(t.text_faint)).frame(false));
                if copy_dir.on_hover_text(tl!("Click to copy folder path")).clicked() {
                    ctx.copy_text(plan.film_library_dir.clone());
                    app.ui.status = tlf!("Copied path: {path}", path = plan.film_library_dir);
                }
            });
        }
    });

    draw_source_category_group(app, ctx, ui, t, ("src-movies", tl!("Movies & Series"), "#a855f7"), &plan.movies, &plan.film_library_url);
    draw_source_category_group(app, ctx, ui, t, ("src-docs", tl!("Documentaries & Science"), "#38bdf8"), &plan.documentaries, &plan.film_library_url);
    draw_source_category_group(app, ctx, ui, t, ("src-yt", tl!("YouTube & Public Videos"), "#ef4444"), &plan.youtube_videos, &plan.film_library_url);
    draw_source_category_group(app, ctx, ui, t, ("src-talks", tl!("Interviews, Talks & News"), "#10b981"), &plan.interviews_talks, &plan.film_library_url);
}

fn draw_source_category_group(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (group_key, heading, hex): (&str, &str, &str),
    items: &[SourceRecommendation],
    library_url: &str,
) {
    if items.is_empty() {
        return;
    }
    let color = parse_hex_color(hex).unwrap_or(t.accent);
    let done = items.iter().enumerate().filter(|(i, it)| it.in_local_library || app.ai_advice.downloaded_sources.contains(&format!("{group_key}-{i}"))).count();
    if !draw_checklist_group_header(app, ui, t, group_key, heading, color, (done, items.len())) {
        return;
    }

    for (idx, item) in items.iter().enumerate() {
        let item_key = format!("{group_key}-{idx}");
        let mut downloaded = item.in_local_library || app.ai_advice.downloaded_sources.contains(&item_key);
        let fill = if downloaded { t.app_bg } else { t.control_surface };

        let frame_resp = egui::Frame::NONE
            .fill(fill)
            .stroke(Stroke::new(1.0, t.separator))
            .corner_radius(6.0)
            .inner_margin(egui::Margin { left: 12, right: 10, top: 8, bottom: 8 })
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

                // Row 1: Checkbox + Priority + Local library badge + Title
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!item.in_local_library, egui::Checkbox::without_text(&mut downloaded)).changed() {
                        toggle_checked(&mut app.ai_advice.downloaded_sources, &item_key, downloaded);
                    }
                    if item.priority == "must" {
                        paint_badge(ui, tl!("Must Download"), Color32::from_rgb(217, 119, 6));
                    } else {
                        paint_subtle_tag(ui, tl!("Recommended"), t.text_dim);
                    }
                    if item.in_local_library {
                        paint_badge(ui, tl!("In FilmLibrary"), Color32::from_rgb(16, 185, 129));
                    }
                    let mut title_rt = RichText::new(&item.title).font(Tokens::semibold(12.0)).color(if downloaded { t.text_dim } else { t.text });
                    if downloaded && !item.in_local_library {
                        title_rt = title_rt.strikethrough();
                    }
                    ui.label(title_rt);
                });

                if !item.subtitle.is_empty() {
                    ui.label(RichText::new(&item.subtitle).size(10.5).color(t.text_faint));
                }

                // Row 2: Specific scenes to clip (highlighted callout)
                if !item.scenes_to_clip.is_empty() {
                    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 5)).show(
                        ui,
                        |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(tlf!("Clips to pull: {scenes}", scenes = item.scenes_to_clip)).font(Tokens::semibold(11.5)).color(t.text));
                        },
                    );
                }

                if !item.why.is_empty() {
                    ui.label(RichText::new(&item.why).size(11.0).color(t.text_dim));
                }

                // Row 3: Covered timeline timecodes (click to jump playhead!)
                if !item.covered_timecodes.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        ui.label(RichText::new(tl!("Covers:")).size(10.5).color(t.text_faint));
                        for (ti, tc) in item.covered_timecodes.iter().enumerate() {
                            draw_timecode_seek(app, ui, t, short_tc(tc), Tick::ZERO, &format!("aiAdvice.source.{item_key}.tc.{ti}"));
                        }
                    });
                }

                // Row 4: Quick search / download / copy actions
                let query_owned = if !item.search_query.is_empty() { item.search_query.clone() } else { item.title.clone() };
                let is_trailer_group = group_key == "src-movies" || group_key == "src-docs";
                let dl_category = match group_key {
                    "src-yt" => "youtube",
                    "src-talks" => "interviews",
                    _ => "trailers",
                };
                let search_query = if is_trailer_group { format!("{query_owned} official trailer clip") } else { query_owned.clone() };
                let search_label = if is_trailer_group { tl!("Search Trailer / Clips") } else { tl!("Search & Download") };
                let searching_this = app.ai_advice.media_search_pending.as_ref().is_some_and(|(k, _)| k == &item_key);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                    let can_search = app.hooks.packaging_analyze.is_some() && app.ai_advice.media_search_pending.is_none();
                    let find_btn =
                        ui.add_enabled(
                            can_search,
                            egui::Button::new(
                                RichText::new(if searching_this { tl!("Searching…") } else { search_label })
                                    .font(Tokens::semibold(10.5))
                                    .color(if can_search { Color32::WHITE } else { t.text_dim }),
                            )
                            .fill(if can_search { if is_trailer_group { t.control_surface } else { t.accent } } else { t.field_bg })
                            .stroke(if is_trailer_group { Stroke::new(1.0, t.accent) } else { Stroke::NONE })
                            .corner_radius(4.0),
                        );
                    app.auto.add_response(&format!("aiAdvice.source.{item_key}.findDl"), &find_btn, search_label);
                    if find_btn.clicked() {
                        request_media_search(app, ctx, &item_key, &search_query, 5);
                    }

                    let copy_btn = ui.add(egui::Button::new(RichText::new(tl!("Copy Query")).size(10.5)).corner_radius(4.0));
                    app.auto.add_response(&format!("aiAdvice.source.{item_key}.copy"), &copy_btn, tl!("Copy Query"));
                    if copy_btn.on_hover_text(&query_owned).clicked() {
                        ctx.copy_text(query_owned.clone());
                        app.ui.status = tlf!("Copied search term: {term}", term = query_owned);
                    }

                    let encoded = url_encode_query(&query_owned);
                    let yt_btn = ui.add(egui::Button::new(RichText::new("YouTube").size(10.5).color(t.hot_text)).frame(false));
                    app.auto.add_response(&format!("aiAdvice.source.{item_key}.yt"), &yt_btn, "YouTube");
                    if yt_btn.clicked() {
                        crate::links::open(app, ctx, &format!("https://www.youtube.com/results?search_query={encoded}"));
                    }

                    let bili_btn = ui.add(egui::Button::new(RichText::new(tl!("Bilibili")).size(10.5).color(t.hot_text)).frame(false));
                    app.auto.add_response(&format!("aiAdvice.source.{item_key}.bili"), &bili_btn, tl!("Bilibili"));
                    if bili_btn.clicked() {
                        crate::links::open(app, ctx, &format!("https://search.bilibili.com/all?keyword={encoded}"));
                    }

                    if !library_url.is_empty() {
                        let lib_btn = ui.add(egui::Button::new(RichText::new(tl!("FilmLibrary")).size(10.5).color(t.hot_text)).frame(false));
                        app.auto.add_response(&format!("aiAdvice.source.{item_key}.lib"), &lib_btn, tl!("FilmLibrary"));
                        if lib_btn.clicked() {
                            crate::links::open(app, ctx, library_url);
                        }
                    }
                });

                draw_media_candidates_drawer(app, ctx, ui, t, &item_key, dl_category);
            });

        let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.5, frame_resp.response.rect.height()));
        ui.painter().rect_filled(left_bar, 2.0, color);
    }
}

fn draw_quick_media_downloader(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    if app.hooks.packaging_analyze.is_none() {
        return;
    }
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(tl!("Quick Download to FilmLibrary (YouTube / Talks / Official Trailers / Bilibili)")).font(Tokens::semibold(11.0)).color(t.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ck_label = if app.ai_advice.cookies_configured {
                    if app.ai_advice.cookies_count > 0 {
                        tlf!("Cookie Configured ({count}) ✓", count = app.ai_advice.cookies_count)
                    } else {
                        tl!("Cookie Configured ✓").to_owned()
                    }
                } else {
                    tl!("Configure YouTube Cookie").to_owned()
                };
                let ck_color = if app.ai_advice.cookies_configured { Color32::from_rgb(16, 185, 129) } else { t.hot_text };
                let ck_btn = ui.add(
                    egui::Button::new(RichText::new(&ck_label).size(10.5).color(ck_color))
                        .fill(if app.ai_advice.show_cookie_drawer { t.control_surface } else { Color32::TRANSPARENT })
                        .stroke(Stroke::new(
                            1.0,
                            if app.ai_advice.cookies_configured { Color32::from_rgba_unmultiplied(16, 185, 129, 120) } else { t.separator },
                        ))
                        .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.media.toggleCookieConfig", &ck_btn, &ck_label);
                if ck_btn.clicked() {
                    app.ai_advice.show_cookie_drawer = !app.ai_advice.show_cookie_drawer;
                    app.ai_advice.cookie_error = None;
                }
            });
        });

        if app.ai_advice.show_cookie_drawer {
            draw_youtube_cookie_drawer(app, ctx, ui, t);
        }

        ui.add_space(4.0);
        let edit = crate::widgets::accessible_name(
            ui.add(
                egui::TextEdit::singleline(&mut app.ai_advice.quick_media_input)
                    .id(egui::Id::unique("ai-advice-quick-media-input"))
                    .desired_width(ui.available_width())
                    .hint_text(tl!("Paste public video URL or enter keywords to search…"))
                    .font(Tokens::ui(11.5)),
            ),
            tl!("Public video URL or search keywords"),
        );
        app.auto.add_response("aiAdvice.media.quickInput", &edit, tl!("Public video URL or search keywords"));
        ui.add_space(4.0);
        let input_trimmed = app.ai_advice.quick_media_input.trim().to_owned();
        let is_url = input_trimmed.starts_with("http://") || input_trimmed.starts_with("https://");
        let searching_quick = app.ai_advice.media_search_pending.as_ref().is_some_and(|(k, _)| k == "__quick__");
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            if is_url {
                let can_dl = app.ai_advice.download_submit_pending.is_none();
                let dl_btn = ui.add_enabled(
                    can_dl,
                    egui::Button::new(RichText::new(tl!("Download URL to Library")).font(Tokens::semibold(11.0)).color(Color32::WHITE))
                        .fill(t.accent)
                        .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.media.quickDownloadUrl", &dl_btn, tl!("Download URL to Library"));
                if dl_btn.clicked() {
                    request_media_download(app, ctx, &input_trimmed, "", "");
                    app.ai_advice.quick_media_input.clear();
                }
            } else {
                let can_search = !input_trimmed.is_empty() && app.ai_advice.media_search_pending.is_none();
                let srch_btn = ui.add_enabled(
                    can_search,
                    egui::Button::new(
                        RichText::new(if searching_quick { tl!("Searching…") } else { tl!("Search Public Videos") })
                            .font(Tokens::semibold(11.0))
                            .color(if can_search { Color32::WHITE } else { t.text_dim }),
                    )
                    .fill(if can_search { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.media.quickSearch", &srch_btn, tl!("Search Public Videos"));
                if srch_btn.clicked() || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && can_search) {
                    request_media_search(app, ctx, "__quick__", &input_trimmed, 5);
                }
            }
            ui.label(RichText::new(tl!("Auto-saves MP4 + SRT to Z:\\FilmLibrary\\Films")).size(10.0).color(t.text_faint));
        });
        if let Some(err) = app.ai_advice.download_error.clone() {
            ui.add_space(4.0);
            ui.label(RichText::new(err).size(10.5).color(Color32::from_rgb(239, 68, 68)));
        }
        draw_media_candidates_drawer(app, ctx, ui, t, "__quick__", "youtube");
    });
}

fn draw_media_candidates_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, key: &str, category: &str) {
    let is_searching = app.ai_advice.media_search_pending.as_ref().is_some_and(|(k, _)| k == key);
    let err_msg = app.ai_advice.media_search_error.as_ref().and_then(|(k, e)| (k == key).then(|| e.clone()));
    let candidates = app.ai_advice.media_search_results.get(key).cloned();

    if !is_searching && err_msg.is_none() && candidates.is_none() {
        return;
    }

    ui.add_space(4.0);
    egui::Frame::NONE.fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(6)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if is_searching {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(tl!("Searching public videos via yt-dlp…")).size(11.0).color(t.text_dim));
            });
            return;
        }
        if let Some(err) = err_msg {
            ui.label(RichText::new(err).size(11.0).color(Color32::from_rgb(239, 68, 68)));
            return;
        }
        let Some(list) = candidates else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(tlf!("Candidates ({count})", count = list.len())).font(Tokens::semibold(10.5)).color(t.text_dim));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close = ui.add(egui::Button::new(RichText::new(tl!("Hide")).size(10.0).color(t.text_faint)).frame(false));
                if close.clicked() {
                    app.ai_advice.media_search_results.remove(key);
                }
            });
        });
        if list.is_empty() {
            ui.label(RichText::new(tl!("No matching public videos found.")).size(11.0).color(t.text_dim));
            return;
        }
        for (ci, cand) in list.iter().enumerate() {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0, 3.0);
                let existing_status = app.ai_advice.download_jobs.iter().find(|j| j.url == cand.url).map(|j| j.status.clone());
                let (btn_text, btn_enabled) = match existing_status.as_deref() {
                    Some("queued" | "downloading" | "moving") => (tl!("Downloading…"), false),
                    Some("done") => (tl!("Saved ✓"), false),
                    _ => (tl!("Download to Library"), app.ai_advice.download_submit_pending.is_none()),
                };
                let dl_btn = ui.add_enabled(
                    btn_enabled,
                    egui::Button::new(RichText::new(btn_text).size(10.5).color(if btn_enabled { Color32::WHITE } else { t.text_dim }))
                        .fill(if btn_enabled { t.accent } else { t.field_bg })
                        .corner_radius(3.0),
                );
                app.auto.add_response(&format!("aiAdvice.cand.{key}.{ci}.dl"), &dl_btn, btn_text);
                if dl_btn.clicked() {
                    request_media_download(app, ctx, &cand.url, &cand.title, category);
                    if key != "__quick__" {
                        app.ai_advice.downloaded_sources.insert(key.to_owned());
                    }
                }
                if !cand.duration_tc.is_empty() {
                    paint_subtle_tag(ui, &cand.duration_tc, t.text_dim);
                }
                if !cand.channel.is_empty() {
                    ui.label(RichText::new(&cand.channel).size(10.5).color(t.text_faint));
                }
                let open_btn = ui.add(egui::Button::new(RichText::new(tl!("Preview")).size(10.0).color(t.hot_text)).frame(false));
                if open_btn.clicked() {
                    crate::links::open(app, ctx, &cand.url);
                }
            });
            ui.label(RichText::new(&cand.title).size(11.0).color(t.text));
        }
    });
}

fn draw_download_queue_card(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    if app.ai_advice.download_jobs.is_empty() {
        return;
    }
    let jobs = app.ai_advice.download_jobs.clone();
    let active_count = jobs.iter().filter(|j| matches!(j.status.as_str(), "queued" | "downloading" | "moving")).count();
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let title = if active_count > 0 {
                tlf!("FilmLibrary Downloads ({active} active)", active = active_count)
            } else {
                tlf!("Recent FilmLibrary Downloads ({count})", count = jobs.len())
            };
            ui.label(RichText::new(title).font(Tokens::semibold(11.0)).color(t.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let refresh = ui.add(egui::Button::new(RichText::new(tl!("Refresh")).size(10.0).color(t.hot_text)).frame(false));
                if refresh.clicked() {
                    request_downloads_refresh(app, ctx);
                }
            });
        });

        for (ji, job) in jobs.iter().take(6).enumerate() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let (badge, color) = match job.status.as_str() {
                    "queued" => (tl!("Queued"), Color32::from_rgb(100, 116, 139)),
                    "downloading" => (tl!("Downloading"), Color32::from_rgb(56, 189, 248)),
                    "moving" => (tl!("Indexing"), Color32::from_rgb(168, 85, 247)),
                    "done" => (tl!("In Films/"), Color32::from_rgb(16, 185, 129)),
                    _ => (tl!("Failed"), Color32::from_rgb(239, 68, 68)),
                };
                paint_badge(ui, badge, color);
                ui.label(RichText::new(&job.title).size(11.0).color(t.text));
                if job.status == "downloading" {
                    let meta =
                        if !job.speed.is_empty() { format!("{:.0}% · {} · ETA {}", job.percent, job.speed, job.eta) } else { format!("{:.0}%", job.percent) };
                    ui.label(RichText::new(meta).font(Tokens::mono(10.0)).color(t.text_dim));
                } else if job.status == "failed" {
                    let retry = ui.add(egui::Button::new(RichText::new(tl!("Retry")).size(10.0)).corner_radius(3.0));
                    app.auto.add_response(&format!("aiAdvice.dl.{ji}.retry"), &retry, tl!("Retry"));
                    if retry.clicked() {
                        request_media_download(app, ctx, &job.url, &job.title, &job.category);
                    }
                    if job.error.contains("Cookie") || job.error.contains("cookie") {
                        let open_ck = ui.add(egui::Button::new(RichText::new(tl!("Configure Cookie")).size(10.0).color(t.hot_text)).frame(false));
                        if open_ck.clicked() {
                            app.ai_advice.show_cookie_drawer = true;
                        }
                    }
                }
            });
            if matches!(job.status.as_str(), "downloading" | "moving") {
                let frac = (job.percent / 100.0).clamp(0.0, 1.0);
                let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
                ui.painter().rect_filled(bar_rect, 2.0, t.separator);
                let fill_rect = Rect::from_min_size(bar_rect.min, egui::vec2(bar_rect.width() * frac, bar_rect.height()));
                ui.painter().rect_filled(fill_rect, 2.0, t.accent);
            }
            if job.status == "done" && !job.saved_path.is_empty() {
                ui.label(RichText::new(tlf!("Saved to {path} (auto-indexing in FilmLibrary)", path = job.saved_path)).size(10.0).color(t.text_faint));
            } else if job.status == "failed" && !job.error.is_empty() {
                ui.label(RichText::new(&job.error).size(10.5).color(Color32::from_rgb(239, 68, 68)));
            }
        }
    });
}

fn draw_youtube_cookie_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    ui.add_space(4.0);
    egui::Frame::NONE.fill(t.panel_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(4.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(tl!(
                "Paste YouTube Cookie directly here (supports browser F12 Request Header Cookie string, Netscape cookies.txt, or Cookie-Editor JSON). Saved locally only and cleared from input after saving."
            ))
            .size(10.5)
            .color(t.text_dim),
        );
        ui.add_space(4.0);
        let edit = crate::widgets::accessible_name(
            ui.add(
                egui::TextEdit::multiline(&mut app.ai_advice.cookie_input)
                    .id(egui::Id::unique("ai-advice-youtube-cookie-input"))
                    .desired_rows(3)
                    .desired_width(ui.available_width())
                    .hint_text(tl!("Paste Cookie: VISITOR_INFO1_LIVE=...; SID=... or Netscape cookies.txt…"))
                    .font(Tokens::mono(10.5)),
            ),
            tl!("YouTube Cookie input"),
        );
        app.auto.add_response("aiAdvice.media.cookieInput", &edit, tl!("YouTube Cookie input"));
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            let busy = app.ai_advice.cookie_pending.is_some();
            let can_save = !app.ai_advice.cookie_input.trim().is_empty() && !busy;
            let save_btn = ui.add_enabled(
                can_save,
                egui::Button::new(RichText::new(tl!("Save Cookie")).font(Tokens::semibold(10.5)).color(if can_save { Color32::WHITE } else { t.text_dim }))
                    .fill(if can_save { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.media.saveCookie", &save_btn, tl!("Save Cookie"));
            if save_btn.clicked() {
                let raw = app.ai_advice.cookie_input.clone();
                request_save_cookies(app, ctx, &raw);
            }

            if app.ai_advice.cookies_configured {
                let clear_btn = ui.add_enabled(!busy, egui::Button::new(RichText::new(tl!("Clear Saved")).size(10.5)).corner_radius(4.0));
                app.auto.add_response("aiAdvice.media.clearCookie", &clear_btn, tl!("Clear Saved"));
                if clear_btn.clicked() {
                    request_clear_cookies(app, ctx);
                }
            }

            let close_btn = ui.add(egui::Button::new(RichText::new(tl!("Hide")).size(10.5).color(t.text_dim)).frame(false));
            if close_btn.clicked() {
                app.ai_advice.show_cookie_drawer = false;
                app.ai_advice.cookie_input.clear();
            }
        });
        if let Some(err) = &app.ai_advice.cookie_error {
            ui.add_space(3.0);
            ui.label(RichText::new(err).size(10.5).color(Color32::from_rgb(239, 68, 68)));
        }
    });
}

fn request_save_cookies(app: &mut FilmcraftApp, ctx: &egui::Context, raw_cookies: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.cookie_error = Some(tl!("Public video download requires the MAJI TV web server.").to_owned());
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.cookie_error = None;
    app.ai_advice.cookie_pending = Some(rx);
    hook(
        "media-cookies".to_owned(),
        json!({ "cookies": raw_cookies }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<CookieStatusResponse>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_clear_cookies(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.cookie_error = None;
    app.ai_advice.cookie_pending = Some(rx);
    hook(
        "media-cookies".to_owned(),
        json!({ "action": "clear" }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<CookieStatusResponse>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_media_search(app: &mut FilmcraftApp, ctx: &egui::Context, key: &str, query: &str, limit: usize) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.media_search_error = Some((key.to_owned(), tl!("Public video download requires the MAJI TV web server.").to_owned()));
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.media_search_error = None;
    app.ai_advice.media_search_pending = Some((key.to_owned(), rx));
    hook(
        "media-search".to_owned(),
        json!({ "query": query, "limit": limit }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                serde_json::from_value::<MediaSearchResponse>(value).map_err(|e| tlf!("Invalid video search response: {error}", error = e.to_string()))
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_media_download(app: &mut FilmcraftApp, ctx: &egui::Context, url: &str, title: &str, category: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.download_error = Some(tl!("Public video download requires the MAJI TV web server.").to_owned());
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.download_error = None;
    app.ai_advice.download_submit_pending = Some(rx);
    hook(
        "media-download".to_owned(),
        json!({ "url": url, "title": title, "category": category }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let job_val = value.get("job").cloned().unwrap_or(value);
                serde_json::from_value::<DownloadJob>(job_val).map_err(|e| tlf!("Invalid download response: {error}", error = e.to_string()))
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_downloads_refresh(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.last_downloads_poll_sec = ctx.input(|i| i.time);
    app.ai_advice.downloads_pending = Some(rx);
    hook(
        "media-downloads".to_owned(),
        json!({}),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<DownloadListResponse>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

/// Request a whole-project downloadable source list for the entire active sequence.
pub fn request_whole_project_source_plan(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(seq_end) = active_sequence_end_tick(&app.session) else {
        app.ai_advice.source_error = Some(tl!("Open a sequence with media or captions first.").to_owned());
        return;
    };

    let title = active_title(app);
    // Priority 1: full-sequence captions or transcript.
    let (payload, transcribing) = if let Some((srt, is_srt)) = extract_range_srt(&app.session, Tick::ZERO, seq_end) {
        (json!({ "title": title, "text": srt, "is_srt": is_srt }), false)
    } else if !app.ai_advice.input_text.trim().is_empty() && app.ai_advice.doc.as_ref().is_some_and(|d| d.total_duration_ms as f64 >= seq_end.seconds() * 800.0)
    {
        // Priority 2: already transcribed/analyzed full sequence script in panel memory.
        (json!({ "title": title, "text": app.ai_advice.input_text, "is_srt": app.ai_advice.input_is_srt }), false)
    } else {
        // Priority 3: send whole-sequence server clip timestamps for automatic GPU transcription.
        let server_segments: Vec<RangeSegment> =
            collect_range_segments(&app.session, Tick::ZERO, seq_end).into_iter().filter(|s| !s.file_id.is_empty()).collect();
        if !server_segments.is_empty() {
            (
                json!({
                    "title": title,
                    "range_start_ms": 0,
                    "range_end_ms": tick_to_ms(seq_end),
                    "segments": server_segments,
                }),
                true,
            )
        } else if !app.ai_advice.input_text.trim().is_empty() {
            (json!({ "title": title, "text": app.ai_advice.input_text, "is_srt": app.ai_advice.input_is_srt }), false)
        } else {
            app.ai_advice.show_input = true;
            app.ai_advice.source_error = Some(tl!("No captions or server media found in this sequence. Paste script / SRT first.").to_owned());
            return;
        }
    };

    app.ai_advice.source_error = None;
    app.ai_advice.source_transcribing = transcribing;

    if let Some(hook) = &app.hooks.packaging_analyze {
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        app.ai_advice.source_pending = Some(rx);
        hook(
            "source-plan".to_owned(),
            payload,
            Box::new(move |result| {
                let parsed = result.and_then(|value| {
                    serde_json::from_value::<SourcePlanDoc>(value).map_err(|e| tlf!("Invalid source list response: {error}", error = e.to_string()))
                });
                let _ = tx.send(parsed);
                ctx_clone.request_repaint();
            }),
        );
    } else {
        app.ai_advice.source_error = Some(tl!("Whole-film source recommendations require the MAJI TV web server.").to_owned());
    }
}

fn active_sequence_end_tick(session: &filmcraft_engine::Session) -> Option<Tick> {
    let seq = session.active_sequence()?;
    let end = seq
        .video_tracks
        .iter()
        .chain(seq.audio_tracks.iter())
        .flat_map(|tr| tr.items.iter().filter(|it| it.enabled).map(|it| it.end()))
        .chain(seq.caption_tracks.iter().filter(|tr| tr.enabled).flat_map(|tr| tr.captions.iter().map(|c| c.end())))
        .max()
        .unwrap_or(Tick::ZERO);
    (end > Tick::ZERO).then_some(end)
}

fn source_plan_markdown_url(plan_id: &str) -> String {
    format!("/api/v1/packaging-analyzer/source-plan/{plan_id}.md")
}

fn url_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn resolve_media_path(project: &Project, item: ItemId, depth: usize) -> Option<String> {
    if depth > 16 {
        return None;
    }
    let proj_item = project.item(item)?;
    match &proj_item.kind {
        ItemKind::Media(clip) => match &clip.media {
            MediaRef::File { path } => Some(path.clone()),
            MediaRef::Generator(_) => None,
        },
        ItemKind::Subclip { parent, .. } => resolve_media_path(project, *parent, depth + 1),
        _ => None,
    }
}

fn resolve_media_has_audio(project: &Project, item: ItemId, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(proj_item) = project.item(item) else {
        return false;
    };
    match &proj_item.kind {
        ItemKind::Media(clip) => !clip.info.audio_streams.is_empty(),
        ItemKind::Subclip { parent, .. } => resolve_media_has_audio(project, *parent, depth + 1),
        _ => false,
    }
}

fn parse_server_file_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/server-files/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Collect lightweight file-ID + timestamp slices for clips overlapping `[start, end)`.
///
/// Prefers enabled, unmuted audio tracks; if none overlap `[start, end)`, falls back to
/// enabled video tracks (for video clips with embedded audio). Deduplicates identical
/// source slices across linked tracks so the server only mixes each audio slice once.
pub fn collect_range_segments(session: &filmcraft_engine::Session, start: Tick, end: Tick) -> Vec<RangeSegment> {
    let Some(seq) = session.active_sequence() else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen: HashSet<(String, u64, u64, u64)> = HashSet::new();
    collect_segments_from_tracks(&session.project, &seq.audio_tracks, true, (start, end), &mut out, &mut seen);
    if out.is_empty() {
        collect_segments_from_tracks(&session.project, &seq.video_tracks, false, (start, end), &mut out, &mut seen);
    }
    out.sort_by(|a, b| a.timeline_offset_sec.total_cmp(&b.timeline_offset_sec));
    out
}

/// Collect timestamp-only segments for a single logical `SelectedClipUnit` without mixing
/// unrelated neighboring clips.
pub fn collect_segments_for_clip_unit(session: &filmcraft_engine::Session, unit: &SelectedClipUnit) -> Vec<RangeSegment> {
    let Some(seq) = session.active_sequence() else {
        return Vec::new();
    };
    if unit.end <= unit.start {
        return Vec::new();
    }
    let selected_ids: HashSet<ClipId> = unit.clip_ids.iter().copied().collect();
    let linked_ids: HashSet<u64> = unit.link_ids.iter().copied().collect();
    let matches_unit = |it: &TrackItem| selected_ids.contains(&it.id) || it.link.is_some_and(|l| linked_ids.contains(&l));

    let mut out = Vec::new();
    let mut seen: HashSet<(String, u64, u64, u64)> = HashSet::new();
    collect_filtered_segments(&session.project, &seq.audio_tracks, true, (unit.start, unit.end), &matches_unit, &mut out, &mut seen);
    if out.is_empty() {
        collect_filtered_segments(
            &session.project,
            &seq.video_tracks,
            false,
            (unit.start, unit.end),
            &|it| matches_unit(it) && resolve_media_has_audio(&session.project, it.item, 0),
            &mut out,
            &mut seen,
        );
    }
    if out.is_empty() {
        collect_segments_from_tracks(&session.project, &seq.audio_tracks, true, (unit.start, unit.end), &mut out, &mut seen);
    }
    if out.is_empty() {
        collect_filtered_segments(&session.project, &seq.video_tracks, false, (unit.start, unit.end), &matches_unit, &mut out, &mut seen);
    }
    if out.is_empty() {
        collect_segments_from_tracks(&session.project, &seq.video_tracks, false, (unit.start, unit.end), &mut out, &mut seen);
    }
    out.sort_by(|a, b| a.timeline_offset_sec.total_cmp(&b.timeline_offset_sec));
    out
}

/// Collect timestamp-only segments for the currently selected timeline clip fragment(s)
/// within `[start, end)` without requiring In/Out marks.
///
/// Priority order:
/// 1. Selected clips (and their linked partners) on enabled, unmuted audio tracks.
/// 2. Selected clips (and their linked partners) on enabled video tracks carrying embedded audio.
/// 3. Any overlapping enabled, unmuted audio tracks in `[start, end)` (so right-clicking a
///    silent B-roll or title clip sitting over host dialogue still analyzes the dialogue).
/// 4. Selected clips (and their linked partners) on enabled video tracks, or finally all
///    overlapping video tracks in `[start, end)`.
pub fn collect_selected_clip_segments(session: &filmcraft_engine::Session, start: Tick, end: Tick) -> Vec<RangeSegment> {
    let Some(seq) = session.active_sequence() else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }

    let selected_ids: HashSet<ClipId> = session.state.selection.iter().copied().collect();
    if selected_ids.is_empty() {
        return collect_range_segments(session, start, end);
    }
    let linked_ids: HashSet<u64> = selected_ids.iter().filter_map(|cid| seq.find_item(*cid).and_then(|(_, it)| it.link)).collect();
    let matches_selected = |it: &TrackItem| selected_ids.contains(&it.id) || it.link.is_some_and(|l| linked_ids.contains(&l));

    let mut out = Vec::new();
    let mut seen: HashSet<(String, u64, u64, u64)> = HashSet::new();

    // 1. Selected / linked audio clips
    collect_filtered_segments(&session.project, &seq.audio_tracks, true, (start, end), &matches_selected, &mut out, &mut seen);
    // 2. Selected / linked video clips with embedded audio
    if out.is_empty() {
        collect_filtered_segments(
            &session.project,
            &seq.video_tracks,
            false,
            (start, end),
            &|it| matches_selected(it) && resolve_media_has_audio(&session.project, it.item, 0),
            &mut out,
            &mut seen,
        );
    }
    // 3. Underlying dialogue audio overlapping [start, end) (e.g. silent B-roll / graphic selected)
    if out.is_empty() {
        collect_segments_from_tracks(&session.project, &seq.audio_tracks, true, (start, end), &mut out, &mut seen);
    }
    // 4. Selected / linked video clips regardless of probed audio stream metadata
    if out.is_empty() {
        collect_filtered_segments(&session.project, &seq.video_tracks, false, (start, end), &matches_selected, &mut out, &mut seen);
    }
    // 5. Fallback: any overlapping video clips in [start, end)
    if out.is_empty() {
        collect_segments_from_tracks(&session.project, &seq.video_tracks, false, (start, end), &mut out, &mut seen);
    }

    out.sort_by(|a, b| a.timeline_offset_sec.total_cmp(&b.timeline_offset_sec));
    out
}

fn collect_segments_from_tracks(
    project: &Project,
    tracks: &[filmcraft_project::Track],
    check_muted: bool,
    range: (Tick, Tick),
    out: &mut Vec<RangeSegment>,
    seen: &mut HashSet<(String, u64, u64, u64)>,
) {
    collect_filtered_segments(project, tracks, check_muted, range, &|_| true, out, seen);
}

fn collect_filtered_segments(
    project: &Project,
    tracks: &[filmcraft_project::Track],
    check_muted: bool,
    (start, end): (Tick, Tick),
    predicate: &dyn Fn(&TrackItem) -> bool,
    out: &mut Vec<RangeSegment>,
    seen: &mut HashSet<(String, u64, u64, u64)>,
) {
    for tr in tracks {
        if !tr.enabled || (check_muted && tr.muted) {
            continue;
        }
        for it in &tr.items {
            if !it.enabled || it.reverse || it.frame_hold.is_some() || it.speed <= 0.0 || !predicate(it) {
                continue;
            }
            let it_end = it.end();
            if it_end <= start || it.start >= end {
                continue;
            }
            let Some(media_path) = resolve_media_path(project, it.item, 0) else {
                continue;
            };
            let ov_start = it.start.max(start);
            let ov_end = it_end.min(end);
            let dur = ov_end - ov_start;
            if dur <= Tick::ZERO {
                continue;
            }
            let offset_in_clip = ov_start - it.start;
            let source_in = it.source_in + Tick(((offset_in_clip.0 as f64) * it.speed).round() as i64);
            let timeline_offset = ov_start - start;
            let file_id = parse_server_file_id(&media_path).unwrap_or_default();
            let key =
                (if file_id.is_empty() { media_path.clone() } else { file_id.clone() }, tick_to_ms(source_in), tick_to_ms(dur), tick_to_ms(timeline_offset));
            if !seen.insert(key) {
                continue;
            }
            out.push(RangeSegment {
                file_id,
                media_path,
                source_in_sec: source_in.seconds().max(0.0),
                duration_sec: dur.seconds(),
                timeline_offset_sec: timeline_offset.seconds().max(0.0),
                speed: it.speed,
            });
        }
    }
}

fn active_title(app: &FilmcraftApp) -> String {
    let seq_name = app.session.state.active_sequence.and_then(|id| app.session.project.item(id)).map(|it| it.name.trim()).filter(|s| !s.is_empty());
    let proj_name = app.session.project.name.trim();
    match (proj_name.is_empty(), seq_name) {
        (false, Some(seq)) if seq != proj_name => format!("{proj_name} - {seq}"),
        (false, _) => proj_name.to_owned(),
        (true, Some(seq)) => seq.to_owned(),
        (true, None) => "FilmCraft Sequence".to_owned(),
    }
}

fn analysis_title(app: &FilmcraftApp) -> String {
    let base = active_title(app);
    if let Some(clip_label) = app.ai_advice.target_label.as_deref().filter(|s| !s.is_empty()) { format!("{base} ({clip_label})") } else { base }
}

#[cfg(not(target_arch = "wasm32"))]
fn analyzer_base_url() -> String {
    std::env::var("FILMCRAFT_PACKAGING_ANALYZER_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ANALYZER_URL.to_owned())
}

fn markdown_export_url(analysis_id: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        format!("/api/v1/packaging-analyzer/analyses/{analysis_id}.md")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        format!("{}/api/analyses/{analysis_id}.md", analyzer_base_url())
    }
}

fn reference_clip_url(case_id: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        format!("/api/v1/packaging-analyzer/clip/{case_id}.mp4")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        format!("{}/api/clip/{case_id}.mp4", analyzer_base_url())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn analyze_native(payload: &Value) -> Result<AnalysisDoc, String> {
    let url = format!("{}/api/analyze", analyzer_base_url());
    // Loopback requests must explicitly bypass system HTTP_PROXY / HTTPS_PROXY (API-CONTRACT.md §10).
    let agent: ureq::Agent =
        ureq::Agent::config_builder().proxy(None).timeout_global(Some(Duration::from_secs(45))).max_redirects(0).http_status_as_error(false).build().into();
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let response = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|_| tl!("Could not reach the local AI packaging analyzer (127.0.0.1:8766). Please make sure it is running.").to_owned())?;
    let status = response.status();
    let bytes = response.into_body().with_config().limit(4 * 1024 * 1024).read_to_vec().map_err(|e| e.to_string())?;
    if !status.is_success() {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && let Some(msg) = val.get("detail").or_else(|| val.get("error")).and_then(Value::as_str)
        {
            return Err(msg.to_owned());
        }
        return Err(tlf!("AI packaging analyzer rejected the request (HTTP {status}).", status = status.as_u16()));
    }
    serde_json::from_slice(&bytes).map_err(|e| tlf!("Invalid AI packaging analyzer response: {error}", error = e.to_string()))
}

/// Extract text inside `[start, end)` from the active sequence as millisecond-accurate SRT.
///
/// Priority 1: enabled caption tracks overlapping `[start, end)`.
/// Priority 2: sequence transcript words overlapping `[start, end)`, grouped into sentence blocks.
pub fn extract_range_srt(session: &filmcraft_engine::Session, start: Tick, end: Tick) -> Option<(String, bool)> {
    let seq = session.active_sequence()?;
    if end <= start {
        return None;
    }

    // Priority 1: Enabled caption tracks
    let mut caps: Vec<(Tick, Tick, String)> = Vec::new();
    for track in seq.caption_tracks.iter().filter(|tr| tr.enabled) {
        for c in &track.captions {
            let text = c.text.trim();
            if text.is_empty() {
                continue;
            }
            let c_end = c.end();
            if c_end > start && c.start < end {
                caps.push((c.start.max(start), c_end.min(end), text.to_owned()));
            }
        }
    }
    if !caps.is_empty() {
        caps.sort_by_key(|(s, e, _)| (*s, *e));
        return Some((format_srt_entries(&caps), true));
    }

    // Priority 2: Sequence transcript words
    let words: Vec<_> = filmcraft_edit::transcript::sequence_words(seq, &session.project.transcripts)
        .into_iter()
        .filter(|w| w.end > start && w.start < end && !w.text.trim().is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }

    let pause_gap = Tick::from_seconds_f64(0.6);
    let mut sentences: Vec<(Tick, Tick, String)> = Vec::new();
    let mut cur_start = words[0].start.max(start);
    let mut cur_end = words[0].end.min(end).max(cur_start);
    let mut cur_text = String::new();
    let mut cur_words = 0usize;

    for (i, w) in words.iter().enumerate() {
        let w_start = w.start.max(start);
        let w_end = w.end.min(end).max(w_start);
        let gap = if i > 0 { w_start - cur_end } else { Tick::ZERO };
        let piece = w.text.trim();
        let should_flush_before = !cur_text.is_empty() && (gap >= pause_gap || cur_words >= 18 || cur_text.chars().count() >= 32);
        if should_flush_before {
            sentences.push((cur_start, cur_end, cur_text.trim().to_owned()));
            cur_text.clear();
            cur_words = 0;
            cur_start = w_start;
        }
        if !cur_text.is_empty() && needs_ascii_space(&cur_text, piece) {
            cur_text.push(' ');
        }
        cur_text.push_str(piece);
        cur_end = cur_end.max(w_end);
        cur_words += 1;

        if ends_sentence(piece) {
            sentences.push((cur_start, cur_end, cur_text.trim().to_owned()));
            cur_text.clear();
            cur_words = 0;
            if let Some(next) = words.get(i + 1) {
                cur_start = next.start.max(start);
                cur_end = cur_start;
            }
        }
    }
    if !cur_text.trim().is_empty() {
        sentences.push((cur_start, cur_end, cur_text.trim().to_owned()));
    }
    if sentences.is_empty() { None } else { Some((format_srt_entries(&sentences), true)) }
}

fn format_srt_entries(entries: &[(Tick, Tick, String)]) -> String {
    let mut out = String::new();
    for (idx, (s, e, text)) in entries.iter().enumerate() {
        let s_ms = tick_to_ms(*s);
        let e_ms = tick_to_ms(*e).max(s_ms + 200);
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{}\n{} --> {}\n{}\n", idx + 1, format_srt_timestamp(s_ms), format_srt_timestamp(e_ms), text));
    }
    out
}

/// Format milliseconds as an SRT timestamp (`HH:MM:SS,mmm`).
pub fn format_srt_timestamp(ms: u64) -> String {
    let hours = ms / 3_600_000;
    let minutes = (ms % 3_600_000) / 60_000;
    let seconds = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

fn format_ms_tc(ms: u64) -> String {
    let minutes = ms / 60_000;
    let seconds = (ms % 60_000) / 1_000;
    format!("{minutes:02}:{seconds:02}")
}

fn tick_to_ms(t: Tick) -> u64 {
    if t.0 <= 0 {
        return 0;
    }
    ((t.0 as f64 / TICKS_PER_SECOND as f64) * 1000.0).round().max(0.0) as u64
}

fn ms_to_tick(ms: u64) -> Tick {
    Tick::from_seconds_f64(ms as f64 / 1000.0)
}

fn looks_like_srt(text: &str) -> bool {
    text.contains("-->")
}

fn ends_sentence(s: &str) -> bool {
    s.chars().last().is_some_and(|ch| matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';'))
}

fn needs_ascii_space(prev: &str, next: &str) -> bool {
    let prev_ascii = prev.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
    let next_ascii = next.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    prev_ascii && next_ascii
}

/// Parse `#RRGGBB` into an egui `Color32`.
pub fn parse_hex_color(hex: &str) -> Option<Color32> {
    let s = hex.trim().strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

fn validated_hex_color(hex: &str) -> String {
    if parse_hex_color(hex).is_some() { hex.trim().to_owned() } else { "#3b82f6".to_owned() }
}

/// Parse a start timecode from strings like `"00:12 - 00:18"` or `"00:01:12"` into milliseconds.
fn parse_tc_start_ms(tc: &str) -> Option<u64> {
    let first = tc.split(['-', '–', '—']).next()?.trim();
    let main = first.split([',', '.']).next()?.trim();
    let parts: Vec<u64> = main.split(':').filter_map(|p| p.trim().parse::<u64>().ok()).collect();
    match parts.as_slice() {
        [m, s] => Some((m * 60 + s) * 1000),
        [h, m, s] => Some((h * 3600 + m * 60 + s) * 1000),
        _ => None,
    }
}

fn marker_name_for(s: &SentenceAdvice) -> String {
    let badge = if !s.primary_short.is_empty() { s.primary_short.as_str() } else { s.primary_technique.as_str() };
    let snippet: String = s.text.chars().take(24).collect();
    if snippet.is_empty() { format!("[{badge}]") } else { format!("[{badge}] {snippet}") }
}

fn marker_comment_for(s: &SentenceAdvice) -> String {
    let mut lines = Vec::new();
    if !s.editor_action.is_empty() {
        lines.push(format!("执行动作：{}", s.editor_action));
    }
    if !s.highlight_keywords.is_empty() {
        lines.push(format!("重点词：{}", s.highlight_keywords.join(" / ")));
    }
    if !s.asset_search_terms.is_empty() {
        lines.push(format!("检索词：{}", s.asset_search_terms.join(" | ")));
    }
    if !s.sfx_cue.is_empty() {
        lines.push(format!("音效：{}", s.sfx_cue));
    }
    if !s.reason.is_empty() {
        lines.push(format!("原因：{}", s.reason));
    }
    lines.join("\n")
}

/// Add a single colored marker to the active sequence via registered `markers.add`.
/// Returns `Ok(true)` if added, `Ok(false)` if an identical AI marker already exists.
pub fn add_sentence_marker(session: &mut filmcraft_engine::Session, s: &SentenceAdvice, start_tick: Tick, end_tick: Tick) -> Result<bool, String> {
    let name = marker_name_for(s);
    let (frame_dur, duplicate) = {
        let seq = session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
        let duplicate = seq.markers.iter().any(|m| m.author == MARKER_AUTHOR && m.start == start_tick && m.name == name);
        (seq.settings.frame_rate.frame_duration(), duplicate)
    };
    if duplicate {
        return Ok(false);
    }
    let dur_frames = if frame_dur.0 > 0 { ((end_tick.0 - start_tick.0).max(0) / frame_dur.0).clamp(0, 10_000_000) } else { 0 };
    session
        .execute(
            "markers.add",
            json!({
                "target": "program",
                "time": start_tick.0,
                "name": name,
                "comment": marker_comment_for(s),
                "color": validated_hex_color(&s.primary_color),
                "author": MARKER_AUTHOR,
                "durationFrames": dur_frames,
            }),
        )
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// Batch-sync all `needs_action` sentences as colored timeline markers inside one undo group.
pub fn sync_markers_to_timeline(app: &mut FilmcraftApp, doc: &AnalysisDoc) -> Result<usize, String> {
    let base_offset = timeline_offset_tick(app, doc);
    let mut added = 0usize;
    app.session
        .edit_group("Sync AI Advice Markers", |session| {
            for s in doc.sentences.iter().filter(|s| s.needs_action) {
                let start_tick = base_offset + ms_to_tick(s.start_ms);
                let end_tick = base_offset + ms_to_tick(s.end_ms.max(s.start_ms + 200));
                match add_sentence_marker(session, s, start_tick, end_tick) {
                    Ok(true) => added += 1,
                    Ok(false) => {}
                    Err(e) => return Err(filmcraft_engine::EngineError::Other(e)),
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    Ok(added)
}

/// Apply a 120% host punch-in across `[start_tick, end_tick)` on the top visible video track
/// using only registered engine commands (`timeline.razor` + `effects.setParam`) in one undo group.
pub fn apply_host_punch_in(session: &mut filmcraft_engine::Session, start_tick: Tick, end_tick: Tick) -> Result<(), String> {
    if end_tick <= start_tick {
        return Err(tl!("Invalid sentence time range for punch-in.").to_owned());
    }
    let mid = Tick(start_tick.0 + (end_tick.0 - start_tick.0) / 2);
    let (track_id, initial_clip_id, initial_start, initial_end) = {
        let seq = session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
        seq.video_tracks
            .iter()
            .rev()
            .filter(|tr| tr.enabled && !tr.locked)
            .find_map(|tr| {
                let item = tr
                    .items
                    .iter()
                    .find(|it| it.enabled && it.start <= mid && it.end() > mid)
                    .or_else(|| tr.items.iter().find(|it| it.enabled && it.start < end_tick && it.end() > start_tick))?;
                Some((tr.id, item.id, item.start, item.end()))
            })
            .ok_or_else(|| tl!("No unlocked video clip found at this sentence's time range.").to_owned())?
    };

    session
        .edit_group("Apply Host Punch-In 120%", |session| {
            if start_tick > initial_start && start_tick < initial_end {
                session.execute("timeline.razor", json!({"time": start_tick.0, "track": track_id.0, "clip": initial_clip_id.0}))?;
            }
            let mid_item = {
                let seq = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?;
                let tr = seq.track(track_id).ok_or_else(|| filmcraft_engine::EngineError::Other("video track missing".into()))?;
                tr.items
                    .iter()
                    .find(|it| it.enabled && it.start <= mid && it.end() > mid)
                    .or_else(|| tr.items.iter().find(|it| it.enabled && it.start < end_tick && it.end() > start_tick))
                    .map(|it| (it.id, it.start, it.end()))
                    .ok_or_else(|| filmcraft_engine::EngineError::Other("no video clip after start split".into()))?
            };
            if end_tick > mid_item.1 && end_tick < mid_item.2 {
                session.execute("timeline.razor", json!({"time": end_tick.0, "track": track_id.0, "clip": mid_item.0.0}))?;
            }
            let target_clip = {
                let seq = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?;
                let tr = seq.track(track_id).ok_or_else(|| filmcraft_engine::EngineError::Other("video track missing".into()))?;
                tr.items
                    .iter()
                    .find(|it| it.enabled && it.start <= mid && it.end() > mid)
                    .or_else(|| tr.items.iter().find(|it| it.enabled && it.start < end_tick && it.end() > start_tick))
                    .map(|it| it.id)
                    .ok_or_else(|| filmcraft_engine::EngineError::Other("no video clip after end split".into()))?
            };
            session.execute("effects.setParam", json!({"clip": target_clip.0, "effect": "motion", "param": "scale", "value": 120.0}))?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use filmcraft_engine::{FsServices, Session};
    use filmcraft_project::{Caption, CaptionFormat, CaptionTrack, ClipId, TrackId};

    fn test_session() -> Session {
        Session::new(std::sync::Arc::new(FsServices))
    }

    fn test_caption(id: u64, start_s: f64, dur_s: f64, text: &str) -> Caption {
        Caption {
            id: ClipId(id),
            start: Tick::from_seconds_f64(start_s),
            duration: Tick::from_seconds_f64(dur_s),
            text: text.into(),
            speaker: None,
            cue_id: None,
            settings: String::new(),
        }
    }

    #[test]
    fn srt_timestamp_formats_millisecond_precision() {
        assert_eq!(format_srt_timestamp(0), "00:00:00,000");
        assert_eq!(format_srt_timestamp(3_661_234), "01:01:01,234");
    }

    #[test]
    fn hex_color_parser_accepts_contract_colors_and_rejects_bad_input() {
        assert_eq!(parse_hex_color("#f59e0b"), Some(Color32::from_rgb(0xf5, 0x9e, 0x0b)));
        assert_eq!(parse_hex_color("#3b82f6"), Some(Color32::from_rgb(0x3b, 0x82, 0xf6)));
        assert_eq!(parse_hex_color("invalid"), None);
    }

    #[test]
    fn extracts_srt_from_enabled_captions_overlapping_io_range() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let seq_id = session.state.active_sequence.unwrap();
        {
            let seq = std::sync::Arc::make_mut(&mut session.project).sequence_mut(seq_id).unwrap();
            let mut tr = CaptionTrack::new(TrackId(900), "C1".into(), CaptionFormat::Subtitle);
            tr.captions.push(test_caption(901, 1.0, 2.0, "第一句口播"));
            tr.captions.push(test_caption(902, 5.0, 3.0, "第二句重点"));
            tr.captions.push(test_caption(903, 20.0, 2.0, "超出范围"));
            seq.caption_tracks.push(tr);
        }

        let (srt, is_srt) = extract_range_srt(&session, Tick::from_seconds_f64(0.5), Tick::from_seconds_f64(10.0)).unwrap();
        assert!(is_srt);
        assert!(srt.contains("00:00:01,000 --> 00:00:03,000"));
        assert!(srt.contains("第一句口播"));
        assert!(srt.contains("00:00:05,000 --> 00:00:08,000"));
        assert!(srt.contains("第二句重点"));
        assert!(!srt.contains("超出范围"));
    }

    #[test]
    fn deserializes_api_contract_response_and_adds_colored_markers() {
        let payload = json!({
            "analysis_id": "20260417-demo",
            "title": "Demo",
            "input_format": "srt",
            "total_duration_ms": 12000,
            "total_duration_tc": "00:12",
            "summary": {
                "total_sentences": 2,
                "action_sentences": 1,
                "breather_sentences": 1,
                "action_ratio": 0.5,
                "technique_counts": {"host_punch_in": 1, "none_breather": 1}
            },
            "editor_checklists": {
                "punch_in_cues": [{"timecode": "00:02 - 00:05", "sentence": "重点在这", "action": "推近 120%", "sfx_cue": "whoosh"}]
            },
            "sentences": [
                {
                    "index": 1,
                    "sentence_id": "s1",
                    "start_ms": 2000,
                    "end_ms": 5000,
                    "start_tc": "00:02",
                    "end_tc": "00:05",
                    "duration_sec": 3.0,
                    "text": "重点在这",
                    "needs_action": true,
                    "primary_technique": "host_punch_in",
                    "primary_label": "主播推近放大",
                    "primary_short": "推近放大",
                    "primary_color": "#f59e0b",
                    "editor_role": "剪辑师（粗剪/精剪）",
                    "editor_action": "推近 120%",
                    "asset_search_terms": ["whoosh"]
                },
                {
                    "index": 2,
                    "sentence_id": "s2",
                    "start_ms": 5000,
                    "end_ms": 9000,
                    "start_tc": "00:05",
                    "end_tc": "00:09",
                    "text": "自然过渡",
                    "needs_action": false,
                    "primary_technique": "none_breather",
                    "primary_short": "留白呼吸",
                    "primary_color": "#6b7280"
                }
            ]
        });
        let doc: AnalysisDoc = serde_json::from_value(payload).unwrap();
        assert_eq!(doc.sentences.len(), 2);
        assert_eq!(doc.editor_checklists.punch_in_cues.len(), 1);

        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let added = add_sentence_marker(&mut session, &doc.sentences[0], ms_to_tick(2000), ms_to_tick(5000)).unwrap();
        assert!(added);
        // Re-adding the same AI marker at the same timestamp skips duplicates.
        let added_again = add_sentence_marker(&mut session, &doc.sentences[0], ms_to_tick(2000), ms_to_tick(5000)).unwrap();
        assert!(!added_again);
        let seq = session.active_sequence().unwrap();
        assert_eq!(seq.markers.len(), 1);
        assert_eq!(seq.markers[0].author, MARKER_AUTHOR);
        assert_eq!(seq.markers[0].custom_color.map(|c| c.hex()), Some("#F59E0B".to_owned()));
        assert!(seq.markers[0].duration > Tick::ZERO);
    }

    #[test]
    fn apply_host_punch_in_splits_clip_sets_scale_120_and_undoes_cleanly() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let matte = session.execute("file.newColorMatte", json!({"name": "Host", "color": "#223344"})).unwrap()["item"].as_u64().unwrap();
        session.execute("timeline.place", json!({"item": matte, "track": "V1", "time": 0, "duration": Tick::from_seconds_f64(10.0).0})).unwrap();

        apply_host_punch_in(&mut session, Tick::from_seconds_f64(2.0), Tick::from_seconds_f64(5.0)).unwrap();
        let seq = session.active_sequence().unwrap();
        let items = &seq.video_tracks[0].items;
        assert_eq!(items.len(), 3, "clip should split into before, punch-in segment, and after");
        let mid_clip = &items[1];
        let scale = mid_clip.effects.iter().find(|e| e.effect == "motion").and_then(|e| e.param("scale")).map(|p| p.value.clone());
        assert_eq!(scale, Some(filmcraft_project::ParamValue::Float(120.0)));

        // Single undo reverts both cuts and scale.
        assert!(session.undo().is_some());
        let seq_after_undo = session.active_sequence().unwrap();
        assert_eq!(seq_after_undo.video_tracks[0].items.len(), 1);
    }

    #[test]
    fn collects_timestamp_only_segments_for_server_files_in_io_range() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let seq_id = session.state.active_sequence.unwrap();
        let matte_id = session.execute("file.newColorMatte", json!({"name": "host.mp4", "color": "#223344"})).unwrap()["item"].as_u64().unwrap();
        session
            .execute(
                "timeline.place",
                json!({"item": matte_id, "track": "V1", "time": Tick::from_seconds_f64(10.0).0, "duration": Tick::from_seconds_f64(30.0).0}),
            )
            .unwrap();
        {
            let proj = std::sync::Arc::make_mut(&mut session.project);
            if let Some(item) = proj.items.get_mut(&ItemId(matte_id))
                && let ItemKind::Media(clip) = &mut item.kind
            {
                clip.media = MediaRef::File { path: "/server-files/20261207-120000-abcdef01/host.mp4".into() };
            }
            let seq = proj.sequence_mut(seq_id).unwrap();
            let clip = &mut seq.video_tracks[0].items[0];
            clip.start = Tick::from_seconds_f64(10.0);
            clip.duration = Tick::from_seconds_f64(30.0);
            clip.source_in = Tick::from_seconds_f64(5.0);
        }

        // Select [15s, 25s] inside the [10s, 40s] clip -> source_in = 5 + (15 - 10) = 10s, duration = 10s, offset = 0s
        let segs = collect_range_segments(&session, Tick::from_seconds_f64(15.0), Tick::from_seconds_f64(25.0));
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].file_id, "20261207-120000-abcdef01");
        assert!((segs[0].source_in_sec - 10.0).abs() < 1e-3);
        assert!((segs[0].duration_sec - 10.0).abs() < 1e-3);
        assert!((segs[0].timeline_offset_sec - 0.0).abs() < 1e-3);
    }

    #[test]
    fn deserializes_live_api_contract_aliases() {
        let payload = json!({
            "analysis_id": "20261207-live",
            "title": "Live",
            "input_format": "srt",
            "transcribed_srt": "1\n00:00:10,000 --> 00:00:14,000\n你好世界\n",
            "editor_checklists": {
                "broll_to_find": [{"sentence_id": "S0001", "start_tc": "00:00:10.000", "text": "你好世界", "search_terms": ["city skyline"]}],
                "ae_mg_tasks": [{"sentence_id": "S0001", "start_tc": "00:00:10.000", "technique": "AE 特效字幕", "keywords": ["世界"], "action": "弹出字卡"}],
                "punch_in_cues": [{"sentence_id": "S0002", "start_tc": "00:00:15.000", "text": "重点"}]
            },
            "sentences": [{
                "index": 1,
                "sentence_id": "S0001",
                "start_ms": 10000,
                "end_ms": 14000,
                "start_tc": "00:00:10.000",
                "end_tc": "00:00:14.000",
                "text": "你好世界",
                "needs_action": true,
                "primary_technique": "ae_kinetic_text",
                "primary_short": "AE花字",
                "primary_color": "#ec4899",
                "secondary_techniques": [{"code": "pip_overlay_card", "label": "侧边资料浮窗", "color": "#10b981"}],
                "ae_templates": [{"id": "sb-1", "title": "Kinetic Type", "purpose": "大字卡", "url": "https://example.com"}],
                "reference_examples": [{"case_id": "C01", "pattern_name": "开篇大字", "time_tc": "00:00:02–00:00:05", "clip_url": "/api/clip/C01.mp4", "visual_chain": ["中景", "大字"]}]
            }]
        });
        let doc: AnalysisDoc = serde_json::from_value(payload).unwrap();
        assert!(doc.transcribed_srt.contains("你好世界"));
        assert_eq!(doc.editor_checklists.broll_to_find[0].timecode, "00:00:10.000");
        assert_eq!(doc.editor_checklists.broll_to_find[0].sentence, "你好世界");
        assert_eq!(doc.sentences[0].secondary_techniques[0].technique, "pip_overlay_card");
        assert_eq!(doc.sentences[0].ae_templates[0].name, "Kinetic Type");
        assert_eq!(doc.sentences[0].reference_examples[0].title, "开篇大字");
        assert_eq!(doc.sentences[0].reference_examples[0].visual_chain.len(), 2);
    }

    #[test]
    fn deserializes_source_plan_and_encodes_utf8_search_queries() {
        let payload = json!({
            "plan_id": "20261207-abc123",
            "title": "AI永生",
            "film_library_online": true,
            "film_library_url": "http://127.0.0.1:8765",
            "film_library_dir": "Z:\\FilmLibrary\\Films",
            "core_themes": ["细胞衰老", "AI 医疗"],
            "editor_note": "优先下载 BBC 纪录片",
            "summary": {"total_recommended": 2, "in_library_count": 1, "to_download_count": 1},
            "movies": [{"title": "《超体》(Lucy)", "priority": "must", "covered_timecodes": ["00:00:00"], "scenes_to_clip": "细胞分裂", "search_query": "Lucy 2014", "in_local_library": false}],
            "documentaries": [{"title": "《细胞》(The Cell)", "priority": "must", "in_local_library": true, "matched_local_film": "The.Cell.mp4"}]
        });
        let plan: SourcePlanDoc = serde_json::from_value(payload).unwrap();
        assert_eq!(plan.summary.total_recommended, 2);
        assert_eq!(plan.movies.len(), 1);
        assert!(plan.documentaries[0].in_local_library);
        assert_eq!(url_encode_query("BBC 细胞"), "BBC+%E7%BB%86%E8%83%9E");
    }

    #[test]
    fn selected_clips_range_and_segments_isolate_cut_fragment_without_io() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let host_id = session.execute("file.newColorMatte", json!({"name": "host.mp4", "color": "#223344"})).unwrap()["item"].as_u64().unwrap();
        session.execute("timeline.place", json!({"item": host_id, "track": "V1", "time": 0, "duration": Tick::from_seconds_f64(30.0).0})).unwrap();
        {
            let proj = std::sync::Arc::make_mut(&mut session.project);
            if let Some(item) = proj.items.get_mut(&ItemId(host_id))
                && let ItemKind::Media(clip) = &mut item.kind
            {
                clip.media = MediaRef::File { path: "/server-files/20261207-120000-clipfrag/host.mp4".into() };
            }
        }
        let v1_id = session.active_sequence().unwrap().video_tracks[0].id;
        let first_clip = session.active_sequence().unwrap().video_tracks[0].items[0].id;
        // Cut the 30s clip into three 10s fragments: [0..10s], [10..20s], [20..30s], with NO I/O marks.
        session.execute("timeline.razor", json!({"time": Tick::from_seconds_f64(10.0).0, "track": v1_id.0, "clip": first_clip.0})).unwrap();
        let second_clip = session.active_sequence().unwrap().video_tracks[0].items[1].id;
        session.execute("timeline.razor", json!({"time": Tick::from_seconds_f64(20.0).0, "track": v1_id.0, "clip": second_clip.0})).unwrap();

        let middle_clip = session.active_sequence().unwrap().video_tracks[0].items[1].id;
        session.execute("timeline.select", json!({"clips": [middle_clip.0]})).unwrap();

        assert!(!enabled(&session), "no I/O points are marked");
        assert!(clip_enabled(&session), "a cut fragment is selected");
        let (start, end, label) = selected_clips_range(&session).unwrap();
        assert!((start.seconds() - 10.0).abs() < 1e-3);
        assert!((end.seconds() - 20.0).abs() < 1e-3);
        assert_eq!(label, "host.mp4");

        let segs = collect_selected_clip_segments(&session, start, end);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].file_id, "20261207-120000-clipfrag");
        assert!((segs[0].source_in_sec - 10.0).abs() < 1e-3);
        assert!((segs[0].duration_sec - 10.0).abs() < 1e-3);
        assert!((segs[0].timeline_offset_sec - 0.0).abs() < 1e-3);
    }

    #[test]
    fn deserializes_media_search_and_download_queue_responses() {
        let search: MediaSearchResponse = serde_json::from_value(json!({
            "query": "Kurzgesagt aging",
            "count": 1,
            "cookies_configured": false,
            "results": [{
                "id": "MjdpR-TY6QU",
                "title": "How to Cure Aging",
                "channel": "Kurzgesagt",
                "duration_sec": 441,
                "duration_tc": "07:21",
                "url": "https://www.youtube.com/watch?v=MjdpR-TY6QU",
                "source": "youtube"
            }]
        }))
        .unwrap();
        assert_eq!(search.results.len(), 1);
        assert_eq!(search.results[0].duration_tc, "07:21");

        let queue: DownloadListResponse = serde_json::from_value(json!({
            "has_active": true,
            "films_dir": "Z:\\FilmLibrary\\Films",
            "jobs": [{
                "job_id": "20261207-abc123",
                "url": "https://www.youtube.com/watch?v=MjdpR-TY6QU",
                "title": "How to Cure Aging",
                "category": "youtube",
                "folder": "YouTube",
                "status": "downloading",
                "percent": 42.5,
                "speed": "5.2MiB/s",
                "eta": "00:12"
            }]
        }))
        .unwrap();
        assert!(queue.has_active);
        assert_eq!(queue.jobs[0].status, "downloading");
    }

    #[test]
    fn selected_clip_units_keeps_non_contiguous_multi_selection_separate() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let host_id = session.execute("file.newColorMatte", json!({"name": "host.mp4", "color": "#223344"})).unwrap()["item"].as_u64().unwrap();
        session.execute("timeline.place", json!({"item": host_id, "track": "V1", "time": 0, "duration": Tick::from_seconds_f64(30.0).0})).unwrap();
        {
            let proj = std::sync::Arc::make_mut(&mut session.project);
            if let Some(item) = proj.items.get_mut(&ItemId(host_id))
                && let ItemKind::Media(clip) = &mut item.kind
            {
                clip.media = MediaRef::File { path: "/server-files/20261208-000000-multi/host.mp4".into() };
            }
        }
        let v1_id = session.active_sequence().unwrap().video_tracks[0].id;
        let c0 = session.active_sequence().unwrap().video_tracks[0].items[0].id;
        session.execute("timeline.razor", json!({"time": Tick::from_seconds_f64(10.0).0, "track": v1_id.0, "clip": c0.0})).unwrap();
        let c1 = session.active_sequence().unwrap().video_tracks[0].items[1].id;
        session.execute("timeline.razor", json!({"time": Tick::from_seconds_f64(20.0).0, "track": v1_id.0, "clip": c1.0})).unwrap();

        let items = &session.active_sequence().unwrap().video_tracks[0].items;
        let first_id = items[0].id;
        let (first_start, first_end) = (items[0].start, items[0].end());
        let third_id = items[2].id;
        let (third_start, third_end) = (items[2].start, items[2].end());
        // Multi-select fragment #1 [0..10s] and fragment #3 [20..end], intentionally skipping #2 [10..20s].
        session.execute("timeline.select", json!({"clips": [third_id.0, first_id.0]})).unwrap();

        let units = selected_clip_units(&session);
        assert_eq!(units.len(), 2, "two non-contiguous selected fragments must remain separate");
        assert_eq!((units[0].start, units[0].end), (first_start, first_end));
        assert_eq!((units[1].start, units[1].end), (third_start, third_end));
        assert!(units[1].start > units[0].end, "unselected middle fragment must not be merged");

        let segs0 = collect_segments_for_clip_unit(&session, &units[0]);
        let segs1 = collect_segments_for_clip_unit(&session, &units[1]);
        assert_eq!(segs0.len(), 1);
        assert_eq!(segs1.len(), 1);
        assert!((segs0[0].source_in_sec - first_start.seconds()).abs() < 1e-2);
        assert!((segs0[0].duration_sec - (first_end - first_start).seconds()).abs() < 1e-2);
        assert!((segs1[0].source_in_sec - third_start.seconds()).abs() < 1e-2);
        assert!((segs1[0].duration_sec - (third_end - third_start).seconds()).abs() < 1e-2);

        let doc: ClipAssetSearchDoc = serde_json::from_value(json!({
            "title": "Demo",
            "film_library_online": true,
            "film_library_url": "http://127.0.0.1:8765",
            "film_library_count": 31,
            "total_clips": 2,
            "total_shots": 1,
            "clips": [{
                "clip_index": 1,
                "label": "host.mp4",
                "start_ms": 0,
                "end_ms": 10000,
                "start_tc": "00:00:00:00",
                "end_tc": "00:00:10:00",
                "topic": "细胞分裂",
                "shots": [{
                    "shot_id": "s1",
                    "film": "BBC Cell",
                    "timecode": "00:10 – 00:16",
                    "duration_sec": 6.0,
                    "score": 0.91
                }]
            }]
        }))
        .unwrap();
        assert_eq!(doc.total_clips, 2);
        assert_eq!(doc.clips[0].shots[0].film, "BBC Cell");
    }
}
