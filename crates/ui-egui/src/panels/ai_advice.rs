//! AI Editing & Packaging Advice panel (`PanelKind::AiAdvice`).
//!
//! Connects FilmCraft's active timeline In/Out range to the local
//! `ai-editing-packaging-analyzer` service (`http://127.0.0.1:8766`, proxied on
//! Web through same-origin `/api/v1/packaging-analyzer/*`), displaying
//! per-sentence packaging advice and role-based editor checklists, and writing
//! colored timeline markers (`markers.add`) or 120% host punch-in edits
//! (`timeline.razor` + `effects.setParam`) back to the sequence through
//! registered engine commands.

use std::collections::{BTreeMap, HashSet, VecDeque};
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
enum TopTab {
    #[default]
    IoAnalysis,
    RecommendedSources,
    AgentHub,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Sentences,
    Checklists,
    Assets,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SourceCategoryTab {
    #[default]
    Youtube,
    Documentaries,
    Movies,
    PublicMaterials,
    BrollVideos,
}

impl SourceCategoryTab {
    const ALL: [Self; 5] = [Self::Youtube, Self::Documentaries, Self::Movies, Self::PublicMaterials, Self::BrollVideos];

    fn id(self) -> &'static str {
        match self {
            Self::Youtube => "youtube_videos",
            Self::Documentaries => "documentaries",
            Self::Movies => "movies",
            Self::PublicMaterials => "public_materials",
            Self::BrollVideos => "broll_videos",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Youtube => "YouTube Videos",
            Self::Documentaries => "Documentaries",
            Self::Movies => "Movies",
            Self::PublicMaterials => "Public Materials",
            Self::BrollVideos => "B-Roll Videos",
        }
    }

    fn color_hex(self) -> &'static str {
        match self {
            Self::Youtube => "#ef4444",
            Self::Documentaries => "#38bdf8",
            Self::Movies => "#a855f7",
            Self::PublicMaterials => "#10b981",
            Self::BrollVideos => "#f59e0b",
        }
    }

    fn items(self, plan: &SourcePlanDoc) -> &[SourceRecommendation] {
        match self {
            Self::Youtube => &plan.youtube_videos,
            Self::Documentaries => &plan.documentaries,
            Self::Movies => &plan.movies,
            Self::PublicMaterials => {
                if !plan.public_materials.is_empty() {
                    &plan.public_materials
                } else {
                    &plan.interviews_talks
                }
            }
            Self::BrollVideos => &plan.broll_videos,
        }
    }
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
    top_tab: TopTab,
    tab: Tab,
    source_cat_tab: SourceCategoryTab,
    filter: TechniqueFilter,
    doc: Option<AnalysisDoc>,
    pending: Option<Receiver<Result<AnalysisDoc, String>>>,
    error: Option<String>,
    source_plan: Option<SourcePlanDoc>,
    source_pending: Option<Receiver<Result<SourcePlanDoc, String>>>,
    source_load_pending: Option<Receiver<Result<Option<SourcePlanDoc>, String>>>,
    loaded_project_key: Option<String>,
    source_error: Option<String>,
    source_transcribing: bool,
    source_appending: bool,
    candidates_open_card: Option<String>,
    candidates_by_card: BTreeMap<String, Vec<VideoCandidate>>,
    candidates_loading_card: Option<String>,
    candidates_pending: Option<(String, Receiver<Result<Vec<VideoCandidate>, String>>)>,
    candidates_error: Option<(String, String)>,
    custom_url_input: String,
    ingest_jobs: Vec<SourceIngestJob>,
    ingest_start_pending: Option<(String, Receiver<Result<SourceIngestJob, String>>)>,
    ingest_batch_pending: Option<Receiver<Result<Vec<SourceIngestJob>, String>>>,
    ingest_poll_pending: Option<Receiver<Result<Vec<SourceIngestJob>, String>>>,
    ingest_last_poll_secs: f64,
    imported_job_ids: HashSet<String>,
    synced_bin_paths: HashSet<String>,
    pending_project_imports: VecDeque<PendingProjectImport>,
    project_import_pending: Option<(String, PostImportAction, Receiver<Result<u64, String>>)>,
    promote_pending: Option<(String, Receiver<Result<String, String>>)>,
    locate_pending: Option<(String, Receiver<Result<Vec<HighlightCue>, String>>)>,
    rough_cut_open: bool,
    rough_cut_regions: Vec<RoughCutRegion>,
    rough_cut_pending: Option<Receiver<Result<Vec<RoughCutRegion>, String>>>,
    rough_cut_error: Option<String>,
    sfx_pending: Option<(Tick, Receiver<Result<crate::hooks::ServerMediaImport, String>>)>,
    auto_broll_pending: Option<Receiver<Result<AutoBrollResponse, String>>>,
    auto_broll_queue: Vec<AutoBrollPlacement>,
    auto_broll_import_pending: Option<(String, Receiver<Result<u64, String>>)>,
    auto_broll_failed_paths: HashSet<String>,
    auto_broll_results: Vec<AutoBrollPlacement>,
    auto_broll_results_open: bool,
    auto_broll_error: Option<String>,
    pkg_style: PackagingStylePreset,
    auto_pkg_pending: Option<Receiver<Result<AutoPackageResponse, String>>>,
    auto_pkg_queue: Vec<AutoPackagePlacement>,
    auto_pkg_import_pending: Option<(String, Receiver<Result<u64, String>>)>,
    auto_pkg_failed_paths: HashSet<String>,
    auto_pkg_results: Vec<AutoPackagePlacement>,
    auto_pkg_results_open: bool,
    auto_pkg_error: Option<String>,
    cookie_drawer_card: Option<String>,
    cookie_input: String,
    cookie_save_pending: Option<(String, String, Receiver<Result<usize, String>>)>,
    ia_open_card: Option<String>,
    ia_by_card: BTreeMap<String, Vec<VideoCandidate>>,
    ia_loading_card: Option<String>,
    ia_pending: Option<(String, Receiver<Result<Vec<VideoCandidate>, String>>)>,
    ia_error: Option<(String, String)>,
    watch_status: Option<WatchFolderStatus>,
    watch_pending: Option<Receiver<Result<WatchFolderStatus, String>>>,
    watch_last_poll_secs: f64,
    watch_imported_ids: HashSet<String>,
    watch_initialized: bool,
    lib_open_card: Option<String>,
    lib_shots_by_card: BTreeMap<String, Vec<LibraryShotHit>>,
    lib_loading_card: Option<String>,
    lib_search_pending: Option<(String, Receiver<Result<Vec<LibraryShotHit>, String>>)>,
    lib_search_error: Option<(String, String)>,
    lib_shot_ingest_busy: Option<String>,
    lib_shot_ingest_pending: Option<(String, bool, Option<Tick>, Receiver<Result<LibraryShotIngestResult, String>>)>,
    agent_hub_initialized: bool,
    mcp_servers: Vec<McpServerInfo>,
    mcp_config_found: bool,
    mcp_servers_pending: Option<Receiver<Result<(Vec<McpServerInfo>, bool), String>>>,
    mcp_selected_server: String,
    mcp_tools_by_server: BTreeMap<String, Vec<McpToolInfo>>,
    mcp_tools_loading: Option<String>,
    mcp_tools_pending: Option<(String, Receiver<Result<Vec<McpToolInfo>, String>>)>,
    mcp_selected_tool: String,
    mcp_query_input: String,
    mcp_call_pending: Option<Receiver<Result<McpCallResult, String>>>,
    mcp_last_result: Option<McpCallResult>,
    mcp_error: Option<String>,
    agent_selected: String,
    agent_skip_context: bool,
    agent_prompt_input: String,
    agent_available: AgentAvailability,
    agent_tasks: Vec<AgentTask>,
    agent_dispatch_pending: Option<Receiver<Result<AgentTask, String>>>,
    agent_poll_pending: Option<Receiver<Result<AgentTasksResponse, String>>>,
    agent_last_poll_secs: f64,
    agent_error: Option<String>,
    torrent_open_card: Option<String>,
    torrent_by_card: BTreeMap<String, Vec<TorrentHit>>,
    torrent_loading_card: Option<String>,
    torrent_pending: Option<(String, Receiver<Result<Vec<TorrentHit>, String>>)>,
    torrent_error: Option<(String, String)>,
    manual_magnet_input: String,
    openlist_initialized: bool,
    openlist_status: Option<OpenListStatus>,
    openlist_status_pending: Option<Receiver<Result<OpenListStatus, String>>>,
    openlist_last_poll_secs: f64,
    openlist_config_open: bool,
    openlist_url_input: String,
    openlist_user_input: String,
    openlist_pass_input: String,
    openlist_path_input: String,
    openlist_tool_input: String,
    openlist_config_pending: Option<Receiver<Result<OpenListStatus, String>>>,
    openlist_browser_open: bool,
    openlist_browser_path: String,
    openlist_files: Vec<OpenListEntry>,
    openlist_list_pending: Option<Receiver<Result<(String, Vec<OpenListEntry>), String>>>,
    openlist_pull_pending: Option<Receiver<Result<OpenListPullJob, String>>>,
    openlist_imported_pull_ids: HashSet<String>,
    openlist_error: Option<String>,
    assets_doc: Option<ClipAssetSearchDoc>,
    assets_pending: Option<Receiver<Result<ClipAssetSearchDoc, String>>>,
    assets_error: Option<String>,
    assets_searching_count: usize,
    checked_tasks: HashSet<String>,
    expanded_refs: HashSet<String>,
    expanded_details: HashSet<String>,
    expanded_source_cards: HashSet<String>,
    collapsed_groups: HashSet<String>,
}

/// Whole-project downloadable source recommendation list (`POST /api/v1/packaging-analyzer/source-plan`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourcePlanDoc {
    pub plan_id: String,
    pub project_id: String,
    pub analysis_rounds: usize,
    pub title: String,
    pub provider: String,
    pub film_library_online: bool,
    pub film_library_url: String,
    pub film_library_dir: String,
    pub film_library_count: usize,
    pub core_themes: Vec<String>,
    pub editor_note: String,
    pub summary: SourcePlanSummary,
    pub youtube_videos: Vec<SourceRecommendation>,
    pub documentaries: Vec<SourceRecommendation>,
    pub movies: Vec<SourceRecommendation>,
    pub public_materials: Vec<SourceRecommendation>,
    pub broll_videos: Vec<SourceRecommendation>,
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
pub struct HighlightCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub timecode: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RoughCutRegion {
    pub id: String,
    pub start_sec: f64,
    pub end_sec: f64,
    pub duration_sec: f64,
    pub timecode: String,
    pub kind: String,
    pub label: String,
    pub text: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AutoBrollPlacement {
    pub slot_index: usize,
    pub timeline_start_sec: f64,
    pub duration_sec: f64,
    pub timecode: String,
    pub spoken_text: String,
    pub visual_query: String,
    pub source_kind: String,
    pub source_title: String,
    pub shot_label: String,
    pub source_in_sec: f64,
    pub virtual_path: String,
    pub file_url: String,
    pub bytes: u64,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
    pub bin_category: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AutoBrollResponse {
    pub start_sec: f64,
    pub end_sec: f64,
    pub count: usize,
    pub project_asset_count: usize,
    pub film_library_count: usize,
    pub placements: Vec<AutoBrollPlacement>,
}

/// Resolved timeline placement descriptor for atomic batch V2 insertion.
#[derive(Clone, Copy, Debug)]
pub struct AutoBrollPlacementSpec {
    pub item_id: ItemId,
    pub source_in: Tick,
    pub duration: Tick,
    pub timeline_start: Tick,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum PackagingStylePreset {
    #[default]
    XiaolinDark,
    EditorialPaper,
    TechSlate,
}

impl PackagingStylePreset {
    const fn id(self) -> &'static str {
        match self {
            Self::XiaolinDark => "xiaolin_dark",
            Self::EditorialPaper => "editorial_paper",
            Self::TechSlate => "tech_slate",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::XiaolinDark => tl!("Style: Xiaolin Dark"),
            Self::EditorialPaper => tl!("Style: Paper Contrast"),
            Self::TechSlate => tl!("Style: Tech Slate"),
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::XiaolinDark => Self::EditorialPaper,
            Self::EditorialPaper => Self::TechSlate,
            Self::TechSlate => Self::XiaolinDark,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AutoPackagePlacement {
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub template: String,
    #[serde(default)]
    pub template_label: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub timeline_start_sec: f64,
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub layout_mode: String,
    #[serde(default)]
    pub pos_x: f64,
    #[serde(default)]
    pub pos_y: f64,
    #[serde(default)]
    pub enter_x: f64,
    #[serde(default)]
    pub enter_y: f64,
    #[serde(default)]
    pub virtual_path: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sfx_preset: String,
    #[serde(default)]
    pub sfx_virtual_path: String,
    #[serde(default)]
    pub sfx_url: String,
    #[serde(default)]
    pub reference_shot_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AutoPackageResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub placements: Vec<AutoPackagePlacement>,
}

#[derive(Debug, Clone)]
pub struct AutoPackagePlacementSpec {
    pub item_id: ItemId,
    pub timeline_start: Tick,
    pub duration: Tick,
    pub floating: bool,
    pub pos_x: f64,
    pub pos_y: f64,
    pub enter_x: f64,
    pub enter_y: f64,
    pub sfx_item_id: Option<ItemId>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug)]
enum PostImportAction {
    None,
    OpenInSource(Option<f64>),
    PlaceOnV2(Option<Tick>),
    PlaceRangeOnV2 { source_in: Option<Tick>, duration: Option<Tick>, target_tick: Option<Tick> },
    PlaceAudioOnA2(Tick),
}

struct PendingProjectImport {
    card_key: String,
    req: crate::hooks::ServerMediaImport,
    post_action: PostImportAction,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct VideoCandidate {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration_sec: u64,
    pub duration_tc: String,
    pub view_count: u64,
    pub size_mb: f64,
    pub url: String,
    pub page_url: String,
    pub source: String,
    pub already_downloaded: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct WatchFolderItem {
    pub watch_id: String,
    pub project_id: String,
    pub file_id: String,
    pub name: String,
    pub virtual_path: String,
    pub file_url: String,
    pub bytes: u64,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
    pub ingested_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct WatchFolderStatus {
    pub enabled: bool,
    pub folder: String,
    pub project_id: String,
    pub ingested_count: usize,
    pub items: Vec<WatchFolderItem>,
    pub last_error: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LibraryShotIngestResult {
    pub shot_id: String,
    pub reused_cache: bool,
    pub file_id: String,
    pub name: String,
    pub virtual_path: String,
    pub file_url: String,
    pub bytes: u64,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct McpServerInfo {
    pub name: String,
    pub transport: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub param_names: Vec<String>,
    pub required_params: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct McpCallResult {
    pub ok: bool,
    pub server: String,
    pub tool: String,
    pub is_error: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AgentAvailability {
    pub agy: bool,
    pub codex: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AgentTask {
    pub task_id: String,
    pub project_id: String,
    pub agent: String,
    pub prompt: String,
    pub status: String,
    pub elapsed_sec: f64,
    pub output: String,
    pub error: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AgentTasksResponse {
    pub tasks: Vec<AgentTask>,
    pub has_active: bool,
    pub available_agents: AgentAvailability,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct TorrentHit {
    pub id: String,
    pub filename: String,
    pub size: String,
    pub seeders: u64,
    pub leechers: u64,
    pub source: String,
    pub date: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenListConfigView {
    pub url: String,
    pub username: String,
    pub target_path: String,
    pub tool: String,
    pub has_credentials: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenListOfflineTask {
    pub id: String,
    pub name: String,
    pub state: String,
    pub status: String,
    pub progress: f32,
    pub error: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenListPullJob {
    pub job_id: String,
    pub ol_path: String,
    pub name: String,
    pub destination: String,
    pub status: String,
    pub stage_label: String,
    pub percent: f32,
    pub saved_path: String,
    pub virtual_path: String,
    pub file_url: String,
    pub bytes: u64,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
    pub error: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenListStatus {
    pub online: bool,
    pub version: String,
    pub site_title: String,
    pub authenticated: bool,
    pub auth_error: String,
    pub tools: Vec<String>,
    pub recommended_tool: String,
    pub mounts: Vec<String>,
    pub offline_tasks: Vec<OpenListOfflineTask>,
    pub pull_jobs: Vec<OpenListPullJob>,
    pub config: OpenListConfigView,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenListEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub size_mb: f64,
    pub modified: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourceIngestJob {
    pub job_id: String,
    pub project_id: String,
    pub card_key: String,
    pub category: String,
    pub url: String,
    pub title: String,
    pub status: String,
    pub stage_label: String,
    pub percent: f32,
    pub speed: String,
    pub eta: String,
    pub file_id: String,
    pub name: String,
    pub virtual_path: String,
    pub file_url: String,
    pub bytes: u64,
    pub proxy_status: String,
    pub proxy_path: String,
    pub proxy_url: String,
    pub proxy_bytes: u64,
    pub highlight_cues: Vec<HighlightCue>,
    pub reused_cache: bool,
    pub needs_cookies: bool,
    pub error: String,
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
    pub round: usize,
    pub imported_file_id: String,
    pub imported_name: String,
    pub imported_virtual_path: String,
    pub imported_file_url: String,
    pub imported_bytes: u64,
    pub imported_source_url: String,
    pub imported_proxy_path: String,
    pub imported_proxy_url: String,
    pub imported_proxy_bytes: u64,
    pub highlight_cues: Vec<HighlightCue>,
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

/// Draw the `AI Editing Advice` (`分析包装方案`) button inside a timeline context menu
/// (ruler or gap) for the active In/Out range or selected clip(s).
pub fn menu_item(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, auto_id: &str) {
    let has_io = enabled(&app.session);
    let has_clip = clip_enabled(&app.session);
    let label = tl!("AI Editing Advice");
    let ok = has_io || has_clip;
    let mut r = ui.add_enabled(ok, egui::Button::new(label));
    if !ok {
        r = r.on_disabled_hover_text(tl!("Mark In/Out (I / O) or select a clip on the timeline first."));
    }
    app.auto.add(auto_id, r.rect, label);
    if r.clicked() {
        let res = if has_io { open_for_current_range(app, ctx) } else { open_for_selected_clips(app, ctx) };
        if let Err(error) = res {
            app.ui.status = error;
        }
        ui.close();
    }
}

/// Draw `AI Editing Advice` (`分析包装方案`) menu entries inside a timeline clip right-click menu.
///
/// - When no In/Out range is marked, shows a single `分析包装方案` button that
///   analyzes the clicked/selected clip fragment directly with 2号AI包装系统.
/// - When an In/Out range IS also marked, offers both `分析包装方案（I/O 区间）`
///   and `分析包装方案（当前片段）` so there is no ambiguity.
pub fn clip_menu_items(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let has_io = enabled(&app.session);
    let has_clip = clip_enabled(&app.session);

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
    app.ai_advice.top_tab = TopTab::IoAnalysis;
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
    app.ai_advice.top_tab = TopTab::IoAnalysis;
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
    app.ai_advice.top_tab = TopTab::IoAnalysis;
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

/// Poll any in-flight packaging analysis, cached project source-plan load, or background
/// source-plan generation; called once per frame so background jobs never block editing.
pub fn poll(app: &mut FilmcraftApp, ctx: &egui::Context) {
    sync_project_source_plan_cache(app, ctx);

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

    if let Some(rx) = &app.ai_advice.source_load_pending {
        match rx.try_recv() {
            Ok(Ok(Some(plan))) => {
                app.ai_advice.source_load_pending = None;
                if app.ai_advice.source_plan.is_none() {
                    if !plan.transcribed_srt.trim().is_empty() && app.ai_advice.input_text.trim().is_empty() {
                        app.ai_advice.input_text = plan.transcribed_srt.clone();
                        app.ai_advice.input_is_srt = true;
                    }
                    app.ai_advice.source_plan = Some(plan);
                }
                ctx.request_repaint();
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                app.ai_advice.source_load_pending = None;
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
    }

    if let Some(rx) = &app.ai_advice.source_pending {
        match rx.try_recv() {
            Ok(Ok(plan)) => {
                let was_append = app.ai_advice.source_appending;
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                app.ai_advice.source_appending = false;
                app.ai_advice.source_error = None;
                if !plan.transcribed_srt.trim().is_empty() && app.ai_advice.input_text.trim().is_empty() {
                    app.ai_advice.input_text = plan.transcribed_srt.clone();
                    app.ai_advice.input_is_srt = true;
                }
                let total = plan.summary.total_recommended;
                let rounds = plan.analysis_rounds.max(1);
                app.ai_advice.source_plan = Some(plan);
                app.ui.status = if was_append {
                    tlf!("Appended recommended film list: {total} items total (round {rounds}).", total = total, rounds = rounds)
                } else {
                    tlf!("Recommended film list ready: {total} items.", total = total)
                };
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                app.ai_advice.source_appending = false;
                app.ai_advice.source_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.source_pending = None;
                app.ai_advice.source_transcribing = false;
                app.ai_advice.source_appending = false;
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

    if let Some(rx) = &app.ai_advice.assets_pending {
        match rx.try_recv() {
            Ok(Ok(doc)) => {
                app.ai_advice.assets_pending = None;
                app.ai_advice.assets_error = None;
                let clips = doc.total_clips;
                let shots = doc.total_shots;
                app.ai_advice.assets_doc = Some(doc);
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

    poll_source_ingest_tasks(app, ctx);
    poll_integrations_and_agents(app, ctx);
    poll_rough_cut_and_sfx(app, ctx);
    poll_auto_broll(app, ctx);
    poll_auto_package(app, ctx);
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
    child.set_clip_rect(inner);
    child.spacing_mut().item_spacing = egui::vec2(6.0, 8.0);

    draw_top_tabs_bar(app, &mut child, &t);

    if app.ai_advice.top_tab == TopTab::RecommendedSources {
        draw_recommended_sources_view(app, &ctx, &mut child, &t);
        return;
    }
    if app.ai_advice.top_tab == TopTab::AgentHub {
        draw_agent_hub_view(app, &ctx, &mut child, &t);
        return;
    }

    draw_toolbar(app, &ctx, &mut child, &t);
    draw_auto_broll_status(app, &mut child, &t);
    draw_auto_package_status(app, &mut child, &t);
    draw_rough_cut_drawer(app, &ctx, &mut child, &t);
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
            Tab::Assets => {}
        }
    });
}

fn draw_top_tabs_bar(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let source_total = app.ai_advice.source_plan.as_ref().map_or(0, |p| p.summary.total_recommended);
    let source_busy = app.ai_advice.source_pending.is_some();
    let agent_busy = app.ai_advice.agent_tasks.iter().any(|tk| matches!(tk.status.as_str(), "queued" | "running")) || app.ai_advice.mcp_call_pending.is_some();

    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(7.0).inner_margin(egui::Margin::same(3)).show(ui, |ui| {
        let avail_w = ui.available_width();
        let seg_w = ((avail_w - 8.0) / 3.0).max(52.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let src_label = if source_busy {
                tl!("Film List · …").to_owned()
            } else if source_total > 0 {
                tlf!("Film List ({count})", count = source_total)
            } else {
                tl!("Film List").to_owned()
            };
            let agent_label = if agent_busy { tl!("Agent Dispatch · …").to_owned() } else { tl!("Agent Dispatch").to_owned() };
            let tabs = [
                (TopTab::IoAnalysis, "aiAdvice.topTab.io", tl!("Analyze I/O").to_owned()),
                (TopTab::RecommendedSources, "aiAdvice.topTab.sources", src_label),
                (TopTab::AgentHub, "aiAdvice.topTab.agents", agent_label),
            ];
            for (kind, auto_id, label) in tabs {
                let active = app.ai_advice.top_tab == kind;
                let btn = ui.add_sized(
                    egui::vec2(seg_w, 27.0),
                    egui::Button::new(RichText::new(&label).font(if active { Tokens::semibold(11.0) } else { Tokens::ui(11.0) }).color(if active {
                        t.text
                    } else {
                        t.text_dim
                    }))
                    .fill(if active { t.control_surface } else { Color32::TRANSPARENT })
                    .stroke(if active { Stroke::new(1.0, t.field_border) } else { Stroke::NONE })
                    .corner_radius(5.0),
                );
                app.auto.add_response(auto_id, &btn, &label);
                if btn.clicked() {
                    app.ai_advice.top_tab = kind;
                }
            }
        });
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

        let broll_busy = app.ai_advice.auto_broll_pending.is_some() || !app.ai_advice.auto_broll_queue.is_empty();
        let can_broll = (has_io || has_clip) && !broll_busy;
        let broll_label = if broll_busy { tl!("Populating V2…") } else { tl!("Auto-Populate V2") };
        let broll_btn = ui
            .add_enabled(
                can_broll,
                egui::Button::new(RichText::new(broll_label).font(Tokens::semibold(11.5)).color(if can_broll { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(if can_broll { Color32::from_rgb(16, 185, 129) } else { t.field_bg })
                    .corner_radius(4.0),
            )
            .on_hover_text(tl!("Auto-match shots from Project AI Assets + FilmLibrary and place onto V2 across I/O (Ctrl+Z to undo)"))
            .on_disabled_hover_text(tl!("Mark In/Out (I / O) or select a clip on the timeline first."));
        app.auto.add_response("aiAdvice.autoPopulateV2", &broll_btn, broll_label);
        if broll_btn.clicked() {
            request_auto_broll_for_io(app, ctx);
        }

        let pkg_busy = app.ai_advice.auto_pkg_pending.is_some() || !app.ai_advice.auto_pkg_queue.is_empty();
        let can_pkg = (has_io || has_clip) && !pkg_busy;
        let pkg_label = if pkg_busy { tl!("Packaging V3…") } else { tl!("Auto-Package V3") };
        let pkg_btn = ui
            .add_enabled(
                can_pkg,
                egui::Button::new(RichText::new(pkg_label).font(Tokens::semibold(11.5)).color(if can_pkg { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(if can_pkg { Color32::from_rgb(139, 92, 246) } else { t.field_bg })
                    .corner_radius(4.0),
            )
            .on_hover_text(tl!("Analyze Xiaolin-style packaging, render motion graphics onto V3 with Motion keyframes + A2 SFX (Ctrl+Z to undo)"))
            .on_disabled_hover_text(tl!("Mark In/Out (I / O) or select a clip on the timeline first."));
        app.auto.add_response("aiAdvice.autoPackageV3", &pkg_btn, pkg_label);
        if pkg_btn.clicked() {
            request_auto_package_for_io(app, ctx);
        }

        let style_lbl = app.ai_advice.pkg_style.label();
        let style_btn = ui
            .add(
                egui::Button::new(RichText::new(style_lbl).size(10.5).color(t.text_dim))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(t.field_bg)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(4.0),
            )
            .on_hover_text(tl!("Switch unified Xiaolin packaging visual style"));
        app.auto.add_response("aiAdvice.pkgStyle", &style_btn, style_lbl);
        if style_btn.clicked() {
            app.ai_advice.pkg_style = app.ai_advice.pkg_style.next();
        }

        if let Some(doc) = app.ai_advice.doc.clone() {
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

        let open_v2 = ui
            .add(egui::Button::new(RichText::new(tl!("Open System v2")).size(11.0)).corner_radius(4.0))
            .on_hover_text(tl!("Open 2号 AI Packaging System web workspace (http://127.0.0.1:8770)"));
        app.auto.add_response("aiAdvice.openSystemV2", &open_v2, tl!("Open System v2"));
        if open_v2.clicked() {
            crate::links::open(app, ctx, "http://127.0.0.1:8770/");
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
            ui.label(RichText::new(tl!("AI Assistant")).font(Tokens::semibold(13.5)).color(t.text));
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
            .wrap_mode(egui::TextWrapMode::Extend)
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

                    let title_btn = ui
                        .add(egui::Button::new(RichText::new(tl!("+ Title")).size(10.5).color(t.text)).corner_radius(4.0))
                        .on_hover_text(tl!("Insert styled title card graphic on V3 (Ctrl+Z to undo)"));
                    app.auto.add_response(&format!("aiAdvice.sentence.{}.addTitle", s.index), &title_btn, tl!("+ Title"));
                    if title_btn.clicked() {
                        let copy = suggest_title_card_copy(s);
                        match apply_title_card_clip(&mut app.session, &copy, start_tick, end_tick) {
                            Ok(_) => {
                                app.session.set_playhead(start_tick);
                                app.ui.status = tlf!("Added title card at {tc} (Ctrl+Z to undo).", tc = s.start_tc);
                            }
                            Err(e) => app.ui.status = e,
                        }
                    }

                    let sfx_busy = app.ai_advice.sfx_pending.is_some();
                    let sfx_btn = ui
                        .add_enabled(!sfx_busy, egui::Button::new(RichText::new(tl!("+ SFX")).size(10.5).color(t.text)).corner_radius(4.0))
                        .on_hover_text(tl!("Generate & place subtle transition SFX on A2 (Ctrl+Z to undo)"));
                    app.auto.add_response(&format!("aiAdvice.sentence.{}.addSfx", s.index), &sfx_btn, tl!("+ SFX"));
                    if sfx_btn.clicked() {
                        let preset = choose_sfx_preset(s);
                        request_sfx_on_a2(app, ctx, preset, start_tick);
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
                        let label = if expanded { tl!("Hide Details -") } else { tl!("Details +") };
                        let btn = ui.add(egui::Button::new(RichText::new(label).size(10.5).color(t.text_dim)).frame(false));
                        app.auto.add_response(&format!("aiAdvice.sentence.{}.details", s.index), &btn, label);
                        if btn.clicked() {
                            toggle_checked(&mut app.ai_advice.expanded_details, &card_key, !expanded);
                        }
                    }

                    if has_refs {
                        let expanded = app.ai_advice.expanded_refs.contains(&card_key);
                        let label = if expanded {
                            tlf!("Hide References ({count}) -", count = s.reference_examples.len())
                        } else {
                            tlf!("References ({count}) +", count = s.reference_examples.len())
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
    let chevron = if collapsed { "+" } else { "-" };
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
            .wrap_mode(egui::TextWrapMode::Extend)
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

struct PillStyle {
    font: egui::FontId,
    fg: Color32,
    fill: Color32,
    stroke: Stroke,
    pad: egui::Vec2,
    radius: f32,
}

fn paint_pill(ui: &mut egui::Ui, text: &str, style: PillStyle) {
    // Measure intrinsic width up-front so `horizontal_wrapped` moves the whole pill to a new row
    // instead of squeezing text into a narrow single-character vertical column.
    let single = ui.painter().layout_no_wrap(text.to_owned(), style.font.clone(), style.fg);
    let max_text_w = (ui.max_rect().width() - style.pad.x * 2.0).max(72.0);
    let galley = if single.size().x <= max_text_w { single } else { ui.painter().layout(text.to_owned(), style.font, style.fg, max_text_w) };
    let desired = galley.size() + style.pad * 2.0;
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(rect, style.radius, style.fill, style.stroke, egui::StrokeKind::Inside);
        ui.painter().galley(rect.min + style.pad, galley, style.fg);
    }
}

fn paint_badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    paint_pill(
        ui,
        text,
        PillStyle { font: Tokens::semibold(10.5), fg: Color32::WHITE, fill: color, stroke: Stroke::NONE, pad: egui::vec2(6.0, 2.0), radius: 3.0 },
    );
}

fn paint_subtle_tag(ui: &mut egui::Ui, text: &str, color: Color32) {
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32);
    let stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 110));
    paint_pill(ui, text, PillStyle { font: Tokens::ui(10.5), fg: color, fill, stroke, pad: egui::vec2(6.0, 2.0), radius: 4.0 });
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
                        let copy_ext = ui.add(
                            egui::Button::new(RichText::new(tl!("Copy Query")).size(10.5).color(t.hot_text))
                                .fill(t.app_bg)
                                .stroke(Stroke::new(1.0, t.separator))
                                .corner_radius(4.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.assetClip.{ci}.extSearch"), &copy_ext, tl!("Copy Query"));
                        if copy_ext.on_hover_text(ext_q).clicked() {
                            ctx.copy_text(ext_q.clone());
                            app.ui.status = tlf!("Copied search term: {term}", term = ext_q);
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
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            let shot_busy = app.ai_advice.lib_shot_ingest_busy.as_deref() == Some(shot.shot_id.as_str());
            let any_shot_busy = app.ai_advice.lib_shot_ingest_pending.is_some();
            let place_label = if shot_busy { tl!("Importing…") } else { tl!("Place on V2") };
            let place_btn = ui.add_enabled(
                !any_shot_busy && app.session.active_sequence().is_some(),
                egui::Button::new(RichText::new(place_label).font(Tokens::semibold(10.5)).color(if any_shot_busy { t.text_dim } else { Color32::WHITE }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(if any_shot_busy { t.field_bg } else { t.accent })
                    .corner_radius(3.0),
            );
            app.auto.add_response(&format!("aiAdvice.shot.{clip_idx}.{shot_idx}.placeV2"), &place_btn, place_label);
            if place_btn.clicked() {
                request_library_shot_ingest(app, ctx, shot, true, Some(ms_to_tick(clip_start_ms)));
            }

            let imp_btn = ui.add_enabled(
                !any_shot_busy,
                egui::Button::new(RichText::new(tl!("Import to Bin")).size(10.5).color(t.text))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(t.control_surface)
                    .stroke(Stroke::new(1.0, t.field_border))
                    .corner_radius(3.0),
            );
            app.auto.add_response(&format!("aiAdvice.shot.{clip_idx}.{shot_idx}.importBin"), &imp_btn, tl!("Import to Bin"));
            if imp_btn.clicked() {
                request_library_shot_ingest(app, ctx, shot, false, None);
            }

            if !shot.clip_url.is_empty() {
                let prev = ui.add(
                    egui::Button::new(RichText::new(tl!("Preview Shot")).size(10.5).color(t.text_dim))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(3.0),
                );
                app.auto.add_response(&format!("aiAdvice.shot.{clip_idx}.{shot_idx}.preview"), &prev, tl!("Preview Shot"));
                if prev.clicked() {
                    crate::links::open(app, ctx, &shot.clip_url);
                }
            }
            let jump = ui.add(egui::Button::new(RichText::new(tl!("Jump to Clip")).size(10.5).color(t.hot_text)).frame(false));
            if jump.clicked() {
                app.session.set_playhead(ms_to_tick(clip_start_ms));
            }
        });
    });
}

fn draw_recommended_sources_view(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    let has_plan = app.ai_advice.source_plan.is_some();
    let is_busy = app.ai_advice.source_pending.is_some();
    let can_run = app.session.active_sequence().is_some() && !is_busy;

    // Slim non-overlapping action bar: never steals vertical height from the card list.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
        if has_plan {
            let append = ui.add_enabled(
                can_run,
                egui::Button::new(RichText::new(tl!("Append Analysis")).font(Tokens::semibold(11.0)).color(if can_run { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 25.0))
                    .fill(if can_run { t.accent } else { t.field_bg })
                    .corner_radius(5.0),
            );
            app.auto.add_response("aiAdvice.sources.append", &append, tl!("Append Analysis"));
            if append.clicked() {
                request_whole_project_source_plan(app, ctx, true);
            }

            let rerun = ui.add_enabled(
                can_run,
                egui::Button::new(RichText::new(tl!("Re-analyze")).size(11.0).color(if can_run { t.text } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 25.0))
                    .fill(t.control_surface)
                    .stroke(Stroke::new(1.0, t.field_border))
                    .corner_radius(5.0),
            );
            app.auto.add_response("aiAdvice.sources.reanalyze", &rerun, tl!("Re-analyze"));
            if rerun.clicked() {
                request_whole_project_source_plan(app, ctx, false);
            }

            if let Some(plan) = &app.ai_advice.source_plan {
                let total = plan.summary.total_recommended;
                let rounds = plan.analysis_rounds.max(1);
                let meta = if plan.summary.in_library_count > 0 {
                    format!(
                        "{} · {} · {}",
                        tlf!("{total} recommendations", total = total),
                        tlf!("Round {rounds}", rounds = rounds),
                        tlf!("{count} in library", count = plan.summary.in_library_count)
                    )
                } else {
                    format!("{} · {}", tlf!("{total} recommendations", total = total), tlf!("Round {rounds}", rounds = rounds))
                };
                ui.add(egui::Label::new(RichText::new(meta).size(11.0).color(t.text_dim)).extend());
            }
        } else {
            let analyze = ui.add_enabled(
                can_run,
                egui::Button::new(RichText::new(tl!("Analyze")).font(Tokens::semibold(11.5)).color(if can_run { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(72.0, 26.0))
                    .fill(if can_run { t.accent } else { t.field_bg })
                    .corner_radius(5.0),
            );
            app.auto.add_response("aiAdvice.sources.analyze", &analyze, tl!("Analyze"));
            if analyze.clicked() {
                request_whole_project_source_plan(app, ctx, false);
            }
            ui.add(egui::Label::new(RichText::new(tl!("Whole-Film Recommendations")).size(11.5).color(t.text_dim)).extend());
        }
    });

    // Non-blocking inline progress banner: existing cards & timeline remain 100% interactive.
    if is_busy {
        egui::Frame::NONE
            .fill(Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 24))
            .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 120)))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add_space(4.0);
                    let msg = if app.ai_advice.source_appending {
                        tl!("Appending fresh recommendations in the background… You can keep editing freely.")
                    } else if app.ai_advice.source_transcribing {
                        tl!("Transcribing sequence & analyzing film list in the background… You can keep editing freely.")
                    } else {
                        tl!("Analyzing whole-film recommendation list in the background… You can keep editing freely.")
                    };
                    ui.add(egui::Label::new(RichText::new(msg).font(Tokens::semibold(11.0)).color(t.text)).wrap());
                });
            });
    }

    if let Some(error) = app.ai_advice.source_error.clone() {
        draw_source_error_banner(app, ctx, ui, t, &error);
    }

    let Some(plan) = app.ai_advice.source_plan.clone() else {
        if !is_busy {
            draw_sources_empty_state(app, ctx, ui, t);
        }
        return;
    };

    // Secondary category tabs (YouTube / Documentaries / Movies / Public Materials / B-Roll)
    draw_source_category_tabs(app, ui, t, &plan);

    let active_cat = app.ai_advice.source_cat_tab;
    let items = active_cat.items(&plan);
    let accent = parse_hex_color(active_cat.color_hex()).unwrap_or(t.accent);
    let latest_round = plan.analysis_rounds.max(1);

    // 1-click batch download strip for YouTube Videos / Public Materials
    if matches!(active_cat, SourceCategoryTab::Youtube | SourceCategoryTab::PublicMaterials) && !items.is_empty() {
        draw_category_batch_download_bar(app, ctx, ui, t, active_cat.id(), items);
    }

    // Storyblocks / Browser Downloads auto-ingest watch bar for B-Roll Videos
    if active_cat == SourceCategoryTab::BrollVideos {
        draw_broll_watch_folder_bar(app, ctx, ui, t);
    }

    // OpenList (115 / Quark) 1-click batch import & minimal status bar for Movies & Documentaries
    if matches!(active_cat, SourceCategoryTab::Movies | SourceCategoryTab::Documentaries) {
        draw_openlist_strip(app, ctx, ui, t, active_cat.id(), items);
    }

    let scroll_h = ui.available_height().max(80.0);
    egui::ScrollArea::vertical()
        .id_salt(("ai-advice-sources-cards-scroll", active_cat.id()))
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 12.0).max(120.0));
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
            if items.is_empty() {
                ui.add_space(6.0);
                egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(tl!("No recommendations in this category yet. Click Append More below to discover more."))
                                .size(11.0)
                                .color(t.text_dim),
                        )
                        .wrap(),
                    );
                });
            } else {
                for (idx, item) in items.iter().enumerate() {
                    draw_source_recommendation_card(app, ctx, ui, t, (active_cat.id(), idx), (accent, latest_round), item);
                }
            }

            ui.add_space(2.0);
            let cat_name = crate::i18n::t(active_cat.label());
            let more_label = tlf!("+ Append More {category}", category = cat_name);
            let more_btn = ui.add_enabled(
                can_run,
                egui::Button::new(RichText::new(&more_label).font(Tokens::semibold(11.0)).color(if can_run { t.text } else { t.text_dim }))
                    .min_size(egui::vec2(ui.available_width(), 27.0))
                    .fill(t.app_bg)
                    .stroke(Stroke::new(1.0, if can_run { t.field_border } else { t.separator }))
                    .corner_radius(5.0),
            );
            app.auto.add_response(&format!("aiAdvice.sources.appendCat.{}", active_cat.id()), &more_btn, &more_label);
            if more_btn.clicked() {
                request_whole_project_source_plan_focused(app, ctx, true, Some(active_cat.id()));
            }
            ui.add_space(6.0);
        });
}

fn draw_source_category_tabs(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens, plan: &SourcePlanDoc) {
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(6.0).inner_margin(egui::Margin::symmetric(5, 4)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            for cat in SourceCategoryTab::ALL {
                let active = app.ai_advice.source_cat_tab == cat;
                let count = cat.items(plan).len();
                let dot_color = parse_hex_color(cat.color_hex()).unwrap_or(t.accent);
                let label = format!("● {} {}", crate::i18n::t(cat.label()), count);
                let fill = if active { Color32::from_rgba_unmultiplied(dot_color.r(), dot_color.g(), dot_color.b(), 42) } else { t.control_surface };
                let stroke = if active { Stroke::new(1.0, dot_color) } else { Stroke::new(1.0, t.separator) };
                let text_color = if active { t.text } else { t.text_dim };
                let btn = ui.add(
                    egui::Button::new(RichText::new(&label).font(if active { Tokens::semibold(10.5) } else { Tokens::ui(10.5) }).color(text_color))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(11.0),
                );
                app.auto.add_response(&format!("aiAdvice.sources.cat.{}", cat.id()), &btn, &label);
                if btn.clicked() {
                    app.ai_advice.source_cat_tab = cat;
                }
            }
        });
    });
}

struct SourceCardMeta<'a> {
    card_key: &'a str,
    cat_id: &'a str,
    idx: usize,
    accent: Color32,
    is_imported: bool,
    job_active: bool,
    import_busy: bool,
    query: &'a str,
}

fn draw_source_recommendation_card(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (cat_id, idx): (&str, usize),
    (accent, latest_round): (Color32, usize),
    item: &SourceRecommendation,
) {
    let card_key = format!("{cat_id}:{idx}");
    let latest_job = app.ai_advice.ingest_jobs.iter().find(|j| j.card_key == card_key).cloned();
    let is_imported = !item.imported_virtual_path.is_empty();
    let job_active = latest_job.as_ref().is_some_and(|j| matches!(j.status.as_str(), "queued" | "downloading" | "ingesting" | "proxying" | "analyzing_cues"));
    let import_busy = app.ai_advice.project_import_pending.as_ref().is_some_and(|(ck, _, _)| ck == &card_key);
    let is_expanded = app.ai_advice.expanded_source_cards.contains(&card_key);
    let is_new = latest_round > 1 && item.round >= latest_round;
    let query = if !item.search_query.is_empty() { item.search_query.as_str() } else { item.title.as_str() };
    let meta = SourceCardMeta { card_key: &card_key, cat_id, idx, accent, is_imported, job_active, import_busy, query };

    let frame_resp = egui::Frame::NONE
        .fill(t.control_surface)
        .stroke(Stroke::new(1.0, if is_expanded { t.field_border } else { t.separator }))
        .corner_radius(6.0)
        .inner_margin(egui::Margin { left: 10, right: 8, top: 6, bottom: 6 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);

            // Compact default-collapsed header row: chevron + title + status tag + 1-click primary action
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    draw_source_card_quick_action(app, ctx, ui, t, &meta, item);
                    if is_imported {
                        paint_subtle_tag(ui, tl!("In Project ✓"), Color32::from_rgb(34, 197, 94));
                    } else if item.in_local_library {
                        paint_subtle_tag(ui, tl!("In Library ✓"), Color32::from_rgb(16, 185, 129));
                    } else if is_new {
                        paint_subtle_tag(ui, tl!("New"), Color32::from_rgb(56, 189, 248));
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let chevron = if is_expanded { "-" } else { "+" };
                        let head_label = format!("{chevron} {}", item.title);
                        let toggle = ui.add(egui::Button::new(RichText::new(&head_label).font(Tokens::semibold(11.5)).color(t.text)).frame(false).truncate());
                        app.auto.add_response(&format!("aiAdvice.src.{cat_id}.{idx}.toggle"), &toggle, &item.title);
                        if toggle.on_hover_text(&item.title).clicked() {
                            toggle_checked(&mut app.ai_advice.expanded_source_cards, &card_key, !is_expanded);
                        }
                    });
                });
            });

            // Active progress or failure stays visible even while collapsed
            if let Some(job) = &latest_job
                && (job_active || job.status == "failed")
            {
                draw_card_ingest_status(app, ctx, ui, t, (&card_key, cat_id), item, job);
            } else if import_busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tl!("Importing media & 720p proxy into project bin…")).size(10.5).color(t.text));
                });
            }

            if is_expanded {
                draw_source_card_expanded_body(app, ctx, ui, t, &meta, item);
            }
        });

    let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.0, frame_resp.response.rect.height()));
    ui.painter().rect_filled(left_bar, 2.0, accent);
}

fn draw_source_card_quick_action(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    m: &SourceCardMeta<'_>,
    item: &SourceRecommendation,
) {
    if m.cat_id == "broll_videos" {
        let btn = ui.add(
            egui::Button::new(RichText::new(tl!("Go Search")).font(Tokens::semibold(10.0)).color(Color32::WHITE))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(egui::vec2(0.0, 21.0))
                .fill(Color32::from_rgb(217, 119, 6))
                .corner_radius(4.0),
        );
        app.auto.add_response(&format!("aiAdvice.src.{}.{}.storyblocks", m.cat_id, m.idx), &btn, tl!("Go Search"));
        if btn.on_hover_text(m.query).clicked() {
            let url = storyblocks_search_url(m.query);
            crate::links::open(app, ctx, &url);
        }
        return;
    }

    if m.is_imported {
        let open_src = ui.add_enabled(
            !m.import_busy,
            egui::Button::new(RichText::new(tl!("Open")).font(Tokens::semibold(10.0)).color(Color32::WHITE))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(egui::vec2(0.0, 21.0))
                .fill(t.accent)
                .corner_radius(4.0),
        );
        app.auto.add_response(&format!("aiAdvice.src.{}.{}.openSource", m.cat_id, m.idx), &open_src, tl!("Open"));
        if open_src.clicked() {
            open_imported_item_in_source(app, ctx, m.card_key, item, None);
        }
        return;
    }

    let is_film_cat = matches!(m.cat_id, "movies" | "documentaries");
    let label = if is_film_cat { tl!("One-Click Import") } else { tl!("One-Click Download") };
    let auto_id =
        if is_film_cat { format!("aiAdvice.src.{}.{}.oneClickImport", m.cat_id, m.idx) } else { format!("aiAdvice.src.{}.{}.quickDownload", m.cat_id, m.idx) };
    let btn = ui.add_enabled(
        !m.job_active,
        egui::Button::new(RichText::new(label).font(Tokens::semibold(10.0)).color(if m.job_active { t.text_dim } else { Color32::WHITE }))
            .wrap_mode(egui::TextWrapMode::Extend)
            .min_size(egui::vec2(0.0, 21.0))
            .fill(if m.job_active { t.field_bg } else { t.accent })
            .corner_radius(4.0),
    );
    app.auto.add_response(&auto_id, &btn, label);
    if btn.clicked() {
        app.ai_advice.candidates_open_card = None;
        app.ai_advice.ia_open_card = None;
        app.ai_advice.torrent_open_card = None;
        if is_film_cat {
            start_openlist_auto_ingest(app, ctx, (m.card_key, m.cat_id), (m.query, &item.title), ("", ""));
        } else {
            start_source_ingest(app, ctx, (m.card_key, m.cat_id), ("", m.query), &item.title, &item.scenes_to_clip);
        }
    }
}

fn draw_source_card_expanded_body(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    m: &SourceCardMeta<'_>,
    item: &SourceRecommendation,
) {
    let is_core = item.priority == "must";
    if is_core || !item.subtitle.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 3.0);
            if is_core {
                paint_subtle_tag(ui, tl!("Core Pick"), Color32::from_rgb(245, 158, 11));
            }
            if !item.subtitle.is_empty() {
                ui.label(RichText::new(&item.subtitle).size(10.5).color(t.text_faint));
            }
        });
    }

    if !item.scenes_to_clip.is_empty() {
        egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(tl!("Suggested Shots")).font(Tokens::semibold(10.0)).color(m.accent));
            ui.add(egui::Label::new(RichText::new(&item.scenes_to_clip).size(11.0).color(t.text)).wrap());
        });
    }

    if !item.why.is_empty() {
        ui.add(egui::Label::new(RichText::new(&item.why).size(10.5).color(t.text_dim)).wrap());
    }

    if m.is_imported && !item.highlight_cues.is_empty() {
        draw_card_highlight_cues(app, ctx, ui, t, m.card_key, item);
    } else if m.is_imported && !item.imported_file_id.is_empty() {
        let locating = app.ai_advice.locate_pending.as_ref().is_some_and(|(ck, _)| ck == m.card_key);
        let btn_lbl = if locating { tl!("Locating Clips…") } else { tl!("Locate Clippable Scenes") };
        let btn = ui.add_enabled(
            !locating,
            egui::Button::new(RichText::new(btn_lbl).font(Tokens::semibold(10.5)).color(Color32::from_rgb(34, 197, 94)))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(egui::vec2(0.0, 22.0))
                .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 18))
                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(34, 197, 94, 110)))
                .corner_radius(4.0),
        );
        app.auto.add_response(&format!("aiAdvice.src.{}.{}.locateClips", m.cat_id, m.idx), &btn, btn_lbl);
        if btn.clicked() {
            request_locate_clips(app, ctx, m.card_key, item);
        }
    }

    if !item.covered_timecodes.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            ui.label(RichText::new(tl!("Covers:")).size(10.0).color(t.text_faint));
            for (ti, tc) in item.covered_timecodes.iter().enumerate() {
                draw_timecode_seek(app, ui, t, short_tc(tc), Tick::ZERO, &format!("aiAdvice.src.{}.{}.tc.{ti}", m.cat_id, m.idx));
            }
        });
    }

    let (sep_rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(sep_rect, 0.0, t.separator);
    draw_source_card_secondary_actions(app, ctx, ui, t, m, item);
}

fn draw_source_card_secondary_actions(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    m: &SourceCardMeta<'_>,
    item: &SourceRecommendation,
) {
    let promote_busy = app.ai_advice.promote_pending.as_ref().is_some_and(|(ck, _)| ck == m.card_key);

    if matches!(m.cat_id, "youtube_videos" | "public_materials") {
        let picker_open = app.ai_advice.candidates_open_card.as_deref() == Some(m.card_key);
        let ia_open = app.ai_advice.ia_open_card.as_deref() == Some(m.card_key);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            if m.is_imported && !item.in_local_library && !item.imported_file_id.is_empty() {
                let label = if promote_busy { tl!("Saving…") } else { tl!("Save to Library") };
                let promote = ui.add_enabled(
                    !promote_busy,
                    egui::Button::new(RichText::new(label).size(10.5).color(t.text))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.field_border))
                        .corner_radius(4.0),
                );
                if promote.clicked() {
                    request_promote_to_library(app, ctx, m.card_key, m.cat_id, &item.imported_file_id);
                }
            }

            let btn_label = if picker_open {
                tl!("Close Picker")
            } else if m.is_imported {
                tl!("Change Video")
            } else {
                tl!("Pick Candidate")
            };
            let get_btn = ui.add_enabled(
                !m.job_active,
                egui::Button::new(RichText::new(btn_label).size(10.5).color(t.text_dim))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 22.0))
                    .fill(t.app_bg)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(4.0),
            );
            app.auto.add_response(&format!("aiAdvice.src.{}.{}.getVideo", m.cat_id, m.idx), &get_btn, btn_label);
            if get_btn.clicked() {
                app.ai_advice.ia_open_card = None;
                toggle_candidate_picker(app, ctx, m.card_key, m.query);
            }

            if m.cat_id == "public_materials" {
                let ia_label = if ia_open { tl!("Close IA") } else { tl!("Search IA Archive") };
                let ia_btn = ui.add_enabled(
                    !m.job_active,
                    egui::Button::new(RichText::new(ia_label).size(10.5).color(Color32::from_rgb(16, 185, 129)))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(16, 185, 129, 120)))
                        .corner_radius(4.0),
                );
                app.auto.add_response(&format!("aiAdvice.src.{}.{}.iaSearch", m.cat_id, m.idx), &ia_btn, ia_label);
                if ia_btn.clicked() {
                    app.ai_advice.candidates_open_card = None;
                    toggle_ia_drawer(app, ctx, m.card_key, m.query);
                }
            }

            if !m.query.is_empty() {
                let copy_btn = ui.add(
                    egui::Button::new(RichText::new(tl!("Copy Query")).size(10.5).color(t.text_dim))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(4.0),
                );
                if copy_btn.on_hover_text(m.query).clicked() {
                    ctx.copy_text(m.query.to_owned());
                    app.ui.status = tlf!("Copied search term: {term}", term = m.query);
                }
            }
        });

        if picker_open {
            draw_card_candidate_drawer(app, ctx, ui, t, (m.card_key, m.cat_id), item);
        }
        if ia_open {
            draw_card_ia_drawer(app, ctx, ui, t, m.card_key, item);
        }
    } else if m.cat_id == "broll_videos" {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            let ai_btn = ui.add(
                egui::Button::new(RichText::new(tl!("AI Gen B-Roll")).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 22.0))
                    .fill(Color32::from_rgb(124, 58, 237))
                    .corner_radius(4.0),
            );
            app.auto.add_response(&format!("aiAdvice.src.{}.{}.aiGenBroll", m.cat_id, m.idx), &ai_btn, tl!("AI Gen B-Roll"));
            if ai_btn.on_hover_text(tl!("Open AI Video generator pre-filled with this shot description")).clicked() {
                let prompt = if !item.scenes_to_clip.trim().is_empty() { format!("{} — {}", item.title, item.scenes_to_clip) } else { item.title.clone() };
                let target_tick = item.covered_timecodes.first().and_then(|tc| parse_tc_start_ms(tc)).map(ms_to_tick);
                if let Err(e) = crate::range_ai::open_video_with_prompt(app, &prompt, target_tick, 5.0) {
                    app.ui.status = e;
                }
            }
            if !m.query.is_empty() {
                let copy_btn = ui.add(
                    egui::Button::new(RichText::new(tl!("Copy Query")).size(10.5).color(t.text_dim))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(4.0),
                );
                if copy_btn.on_hover_text(m.query).clicked() {
                    ctx.copy_text(m.query.to_owned());
                    app.ui.status = tlf!("Copied search term: {term}", term = m.query);
                }
                ui.label(RichText::new(m.query).font(Tokens::mono(10.0)).color(t.text_faint));
            }
        });
    } else if matches!(m.cat_id, "movies" | "documentaries") {
        let lib_open = app.ai_advice.lib_open_card.as_deref() == Some(m.card_key);
        let tor_open = app.ai_advice.torrent_open_card.as_deref() == Some(m.card_key);
        let lib_query = if !item.scenes_to_clip.trim().is_empty() { item.scenes_to_clip.as_str() } else { m.query };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            if m.is_imported && !item.in_local_library && !item.imported_file_id.is_empty() {
                let label = if promote_busy { tl!("Saving…") } else { tl!("Save to Library") };
                let promote = ui.add_enabled(
                    !promote_busy,
                    egui::Button::new(RichText::new(label).size(10.5).color(t.text))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 22.0))
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.field_border))
                        .corner_radius(4.0),
                );
                if promote.clicked() {
                    request_promote_to_library(app, ctx, m.card_key, m.cat_id, &item.imported_file_id);
                }
            }

            let tor_label = if tor_open {
                tl!("Close Sources")
            } else if m.is_imported {
                tl!("Change Source")
            } else {
                tl!("Pick Source")
            };
            let tor_btn = ui.add_enabled(
                !m.job_active,
                egui::Button::new(RichText::new(tor_label).size(10.5).color(t.text_dim))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 22.0))
                    .fill(t.app_bg)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(4.0),
            );
            app.auto.add_response(&format!("aiAdvice.src.{}.{}.magnetSearch", m.cat_id, m.idx), &tor_btn, tor_label);
            if tor_btn.clicked() {
                app.ai_advice.lib_open_card = None;
                toggle_torrent_drawer(app, ctx, m.card_key, m.query, &item.title);
            }

            let lib_label = if lib_open { tl!("Close FilmLibrary") } else { tl!("Search FilmLibrary") };
            let lib_btn = ui.add(
                egui::Button::new(
                    RichText::new(lib_label)
                        .font(if item.in_local_library { Tokens::semibold(10.5) } else { Tokens::ui(10.5) })
                        .color(if item.in_local_library { Color32::WHITE } else { t.text_dim }),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(egui::vec2(0.0, 22.0))
                .fill(if item.in_local_library { Color32::from_rgb(16, 185, 129) } else { t.app_bg })
                .stroke(if item.in_local_library { Stroke::NONE } else { Stroke::new(1.0, t.separator) })
                .corner_radius(4.0),
            );
            app.auto.add_response(&format!("aiAdvice.src.{}.{}.libSearch", m.cat_id, m.idx), &lib_btn, lib_label);
            if lib_btn.clicked() {
                app.ai_advice.torrent_open_card = None;
                toggle_library_shots_drawer(app, ctx, m.card_key, lib_query, &item.matched_local_film);
            }
        });

        if lib_open {
            let target_tick = item.covered_timecodes.first().and_then(|tc| parse_tc_start_ms(tc)).map(ms_to_tick);
            draw_card_library_shots_drawer(app, ctx, ui, t, m.card_key, target_tick);
        }
        if tor_open {
            draw_card_torrent_drawer(app, ctx, ui, t, (m.card_key, m.cat_id), item);
        }
    }
}

fn draw_card_highlight_cues(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, card_key: &str, item: &SourceRecommendation) {
    let target_tc_label = item.covered_timecodes.first().map(|tc| short_tc(tc));
    let target_tick = item.covered_timecodes.first().and_then(|tc| parse_tc_start_ms(tc)).map(ms_to_tick);
    let locating = app.ai_advice.locate_pending.as_ref().is_some_and(|(ck, _)| ck == card_key);
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 18))
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(34, 197, 94, 85)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(tl!("Clippable Highlight Scenes")).font(Tokens::semibold(10.0)).color(Color32::from_rgb(34, 197, 94)));
                if !item.imported_file_id.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let reloc_lbl = if locating { tl!("Locating…") } else { tl!("Re-locate") };
                        let reloc = ui.add_enabled(
                            !locating,
                            egui::Button::new(RichText::new(reloc_lbl).size(9.5).color(t.text_dim))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .fill(t.app_bg)
                                .stroke(Stroke::new(1.0, t.separator))
                                .corner_radius(3.0),
                        );
                        if reloc.clicked() {
                            request_locate_clips(app, ctx, card_key, item);
                        }
                    });
                }
            });
            for (ci, cue) in item.highlight_cues.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let v2_label = match target_tc_label {
                        Some(tc) => tlf!("Place {tc} (V2)", tc = tc),
                        None => tl!("Place V2").to_owned(),
                    };
                    let place_btn = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let b = ui.add(
                            egui::Button::new(RichText::new(&v2_label).font(Tokens::semibold(9.5)).color(Color32::WHITE))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .min_size(egui::vec2(0.0, 20.0))
                                .fill(t.accent)
                                .corner_radius(4.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.src.{card_key}.cue.{ci}.v2"), &b, &v2_label);
                        let clicked = b.on_hover_text(tl!("Place this exact clip slice on V2 (video-only, Ctrl+Z to undo)")).clicked();
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let caption = format!("▶ {} {}", cue.timecode, cue.label);
                            let btn = ui.add(
                                egui::Button::new(RichText::new(&caption).size(10.0).color(t.text))
                                    .truncate()
                                    .fill(t.app_bg)
                                    .stroke(Stroke::new(1.0, t.separator))
                                    .corner_radius(4.0),
                            );
                            app.auto.add_response(&format!("aiAdvice.src.{card_key}.cue.{ci}"), &btn, &caption);
                            if btn.on_hover_text(tl!("Open clip in Source Monitor and jump to this timestamp")).clicked() {
                                open_imported_item_in_source(app, ctx, card_key, item, Some(cue.start_sec));
                            }
                        });
                        clicked
                    });
                    if place_btn.inner {
                        place_imported_cue_on_v2(app, ctx, card_key, item, cue, target_tick);
                    }
                });
            }
        });
}

fn draw_card_ingest_status(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (card_key, cat_id): (&str, &str),
    item: &SourceRecommendation,
    job: &SourceIngestJob,
) {
    if job.status == "failed" {
        egui::Frame::NONE
            .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 22))
            .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(9, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
                ui.add(egui::Label::new(RichText::new(&job.error).size(11.0).color(t.text)).wrap());
                ui.horizontal_wrapped(|ui| {
                    let retry = ui.add(
                        egui::Button::new(RichText::new(tl!("Retry")).size(10.5).color(Color32::WHITE))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .fill(t.accent)
                            .corner_radius(4.0),
                    );
                    if retry.clicked() {
                        let fallback_q = if !item.search_query.is_empty() { item.search_query.as_str() } else { item.title.as_str() };
                        if matches!(cat_id, "movies" | "documentaries") {
                            start_openlist_auto_ingest(app, ctx, (card_key, cat_id), (fallback_q, &item.title), ("", &job.url));
                        } else {
                            start_source_ingest(app, ctx, (card_key, cat_id), (&job.url, fallback_q), &item.title, &item.scenes_to_clip);
                        }
                    }
                    if job.needs_cookies {
                        let ck_open = app.ai_advice.cookie_drawer_card.as_deref() == Some(card_key);
                        let ck_btn = ui.add(
                            egui::Button::new(RichText::new(tl!("Configure YouTube Cookie")).size(10.5).color(t.text))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .fill(t.app_bg)
                                .stroke(Stroke::new(1.0, t.field_border))
                                .corner_radius(4.0),
                        );
                        if ck_btn.clicked() {
                            app.ai_advice.cookie_drawer_card = if ck_open { None } else { Some(card_key.to_owned()) };
                        }
                    }
                });

                if app.ai_advice.cookie_drawer_card.as_deref() == Some(card_key) {
                    ui.add(
                        egui::Label::new(
                            RichText::new(tl!("Paste browser Cookie header (F12 -> Network -> Cookie), cookies.txt, or Cookie-Editor JSON:"))
                                .size(10.5)
                                .color(t.text_dim),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut app.ai_advice.cookie_input)
                            .id(egui::Id::unique(("ai-advice-cookie-paste", card_key)))
                            .desired_rows(3)
                            .desired_width(ui.available_width())
                            .hint_text(tl!("Paste YouTube cookies here…"))
                            .font(Tokens::mono(10.5)),
                    );
                    let saving = app.ai_advice.cookie_save_pending.is_some();
                    let can_save = !saving && !app.ai_advice.cookie_input.trim().is_empty();
                    let save_btn = ui.add_enabled(
                        can_save,
                        egui::Button::new(RichText::new(tl!("Save Cookie & Retry")).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .fill(if can_save { t.accent } else { t.field_bg })
                            .corner_radius(4.0),
                    );
                    if save_btn.clicked() {
                        save_youtube_cookies_and_retry(app, ctx, (card_key, cat_id), &job.url, item);
                    }
                }
            });
        return;
    }

    // Active non-blocking download / proxy / cue extraction progress strip
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 20))
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 100)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(9, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                let mut status_text = if job.stage_label.is_empty() { tl!("Downloading…").to_owned() } else { job.stage_label.clone() };
                if !job.speed.is_empty() {
                    status_text.push_str(&format!(" · {}", job.speed));
                }
                if !job.eta.is_empty() {
                    status_text.push_str(&format!(" · ETA {}", job.eta));
                }
                ui.add(egui::Label::new(RichText::new(status_text).font(Tokens::semibold(10.5)).color(t.text)).wrap());
            });
            let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
            ui.painter().rect_filled(bar, 2.0, t.separator);
            let frac = (job.percent / 100.0).clamp(0.02, 1.0);
            ui.painter().rect_filled(Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height())), 2.0, t.accent);
        });
}

fn draw_card_candidate_drawer(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (card_key, cat_id): (&str, &str),
    item: &SourceRecommendation,
) {
    let loading = app.ai_advice.candidates_loading_card.as_deref() == Some(card_key);
    let err = app.ai_advice.candidates_error.as_ref().filter(|(ck, _)| ck == card_key).map(|(_, e)| e.clone());
    let candidates = app.ai_advice.candidates_by_card.get(card_key).cloned().unwrap_or_default();

    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.field_border)).corner_radius(6.0).inner_margin(egui::Margin::symmetric(9, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 6.0);
        ui.label(RichText::new(tl!("Select a candidate to download (1080p) & import into project")).font(Tokens::semibold(10.5)).color(t.text));

        if loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(tl!("Searching YouTube candidates…")).size(11.0).color(t.text_dim));
            });
        } else if let Some(msg) = err {
            ui.add(egui::Label::new(RichText::new(msg).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
        } else if candidates.is_empty() {
            ui.label(RichText::new(tl!("No matches found. Paste a video URL below to import directly.")).size(10.5).color(t.text_dim));
        } else {
            for (ci, cand) in candidates.iter().enumerate() {
                egui::Frame::NONE
                    .fill(t.control_surface)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                        ui.add(egui::Label::new(RichText::new(&cand.title).font(Tokens::semibold(11.0)).color(t.text)).wrap());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0, 3.0);
                            let mut meta = cand.channel.clone();
                            if !cand.duration_tc.is_empty() {
                                if !meta.is_empty() {
                                    meta.push_str(" · ");
                                }
                                meta.push_str(&cand.duration_tc);
                            }
                            if !meta.is_empty() {
                                ui.label(RichText::new(meta).size(10.0).color(t.text_faint));
                            }
                            if cand.already_downloaded {
                                paint_subtle_tag(ui, tl!("Cached Locally"), Color32::from_rgb(34, 197, 94));
                            }
                        });
                        let dl_label = if cand.already_downloaded { tl!("Reuse & Import") } else { tl!("Download & Import") };
                        let dl_btn = ui.add(
                            egui::Button::new(RichText::new(dl_label).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .min_size(egui::vec2(0.0, 22.0))
                                .fill(t.accent)
                                .corner_radius(4.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.src.{card_key}.cand.{ci}.download"), &dl_btn, dl_label);
                        if dl_btn.clicked() {
                            app.ai_advice.candidates_open_card = None;
                            start_source_ingest(app, ctx, (card_key, cat_id), (&cand.url, ""), &cand.title, &item.scenes_to_clip);
                        }
                    });
            }
        }

        // Paste custom video URL fallback
        ui.horizontal(|ui| {
            let edit_w = (ui.available_width() - 74.0).max(90.0);
            ui.add(
                egui::TextEdit::singleline(&mut app.ai_advice.custom_url_input)
                    .id(egui::Id::unique(("ai-advice-custom-url", card_key)))
                    .desired_width(edit_w)
                    .hint_text(tl!("Or paste YouTube / Bilibili URL…"))
                    .font(Tokens::ui(10.5)),
            );
            let url_trimmed = app.ai_advice.custom_url_input.trim().to_owned();
            let can_go = url_trimmed.starts_with("http://") || url_trimmed.starts_with("https://");
            let go = ui.add_enabled(
                can_go,
                egui::Button::new(RichText::new(tl!("Import URL")).size(10.5).color(if can_go { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(64.0, 22.0))
                    .fill(if can_go { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
            );
            if go.clicked() {
                app.ai_advice.custom_url_input.clear();
                app.ai_advice.candidates_open_card = None;
                start_source_ingest(app, ctx, (card_key, cat_id), (&url_trimmed, ""), &item.title, &item.scenes_to_clip);
            }
        });
    });
}

fn draw_source_error_banner(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, error: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 26))
        .stroke(Stroke::new(1.0, Color32::from_rgb(239, 68, 68)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(error).size(11.5).color(t.text));
            let retry = ui.button(RichText::new(tl!("Retry")).size(11.0));
            app.auto.add_response("aiAdvice.sourceRetry", &retry, tl!("Retry"));
            if retry.clicked() {
                request_whole_project_source_plan(app, ctx, app.ai_advice.source_appending);
            }
        });
}

fn draw_sources_empty_state(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    ui.add_space(10.0);
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(7.0).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(tl!("Recommended Film List")).font(Tokens::semibold(13.5)).color(t.text));
        ui.add_space(6.0);
        ui.label(
            RichText::new(tl!(
                "Click Analyze to generate categorized editing reference sources (YouTube Videos, Documentaries, Movies, Public Materials, and B-Roll Videos) for the entire project. Results are cached with this project."
            ))
            .size(11.5)
            .color(t.text_dim),
        );
        ui.add_space(10.0);
        let can_plan = app.session.active_sequence().is_some() && app.ai_advice.source_pending.is_none();
        let btn = ui.add_enabled(
            can_plan,
            egui::Button::new(RichText::new(tl!("Analyze")).font(Tokens::semibold(12.0)).color(if can_plan { Color32::WHITE } else { t.text_dim }))
                .min_size(egui::vec2(96.0, 30.0))
                .fill(if can_plan { t.accent } else { t.field_bg })
                .corner_radius(5.0),
        );
        app.auto.add_response("aiAdvice.emptyGenerateSourcePlan", &btn, tl!("Analyze"));
        if btn.clicked() {
            request_whole_project_source_plan(app, ctx, false);
        }
    });
}

/// Extract the MAJI TV server project ID from `session.path` (`/server-projects/<id>/...`).
pub fn active_server_project_id(session: &filmcraft_engine::Session) -> Option<String> {
    let raw = session.path.as_deref()?;
    let rest = raw.strip_prefix("/server-projects/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then(|| id.to_owned())
}

fn sync_project_source_plan_cache(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let project_id = active_server_project_id(&app.session);
    let cache_key = project_id.as_ref().map(|pid| format!("{}:{pid}", app.session.document_epoch));
    if app.ai_advice.loaded_project_key == cache_key {
        return;
    }
    app.ai_advice.loaded_project_key = cache_key;
    app.ai_advice.source_plan = None;
    app.ai_advice.source_error = None;
    app.ai_advice.source_pending = None;
    app.ai_advice.source_load_pending = None;
    app.ai_advice.source_transcribing = false;
    app.ai_advice.source_appending = false;
    app.ai_advice.candidates_open_card = None;
    app.ai_advice.candidates_by_card.clear();
    app.ai_advice.candidates_loading_card = None;
    app.ai_advice.candidates_pending = None;
    app.ai_advice.candidates_error = None;
    app.ai_advice.ingest_jobs.clear();
    app.ai_advice.ingest_start_pending = None;
    app.ai_advice.ingest_batch_pending = None;
    app.ai_advice.ingest_poll_pending = None;
    app.ai_advice.imported_job_ids.clear();
    app.ai_advice.synced_bin_paths.clear();
    app.ai_advice.pending_project_imports.clear();
    app.ai_advice.project_import_pending = None;
    app.ai_advice.promote_pending = None;
    app.ai_advice.locate_pending = None;
    app.ai_advice.rough_cut_regions.clear();
    app.ai_advice.rough_cut_pending = None;
    app.ai_advice.rough_cut_error = None;
    app.ai_advice.sfx_pending = None;
    app.ai_advice.auto_broll_pending = None;
    app.ai_advice.auto_broll_queue.clear();
    app.ai_advice.auto_broll_import_pending = None;
    app.ai_advice.auto_broll_failed_paths.clear();
    app.ai_advice.auto_broll_results.clear();
    app.ai_advice.auto_broll_error = None;
    app.ai_advice.auto_pkg_pending = None;
    app.ai_advice.auto_pkg_queue.clear();
    app.ai_advice.auto_pkg_import_pending = None;
    app.ai_advice.auto_pkg_failed_paths.clear();
    app.ai_advice.auto_pkg_results.clear();
    app.ai_advice.auto_pkg_error = None;
    app.ai_advice.cookie_drawer_card = None;
    app.ai_advice.ia_open_card = None;
    app.ai_advice.ia_by_card.clear();
    app.ai_advice.ia_loading_card = None;
    app.ai_advice.ia_pending = None;
    app.ai_advice.ia_error = None;
    app.ai_advice.lib_open_card = None;
    app.ai_advice.lib_shots_by_card.clear();
    app.ai_advice.lib_loading_card = None;
    app.ai_advice.lib_search_pending = None;
    app.ai_advice.lib_search_error = None;
    app.ai_advice.watch_initialized = false;
    app.ai_advice.watch_imported_ids.clear();
    app.ai_advice.torrent_open_card = None;
    app.ai_advice.torrent_by_card.clear();
    app.ai_advice.torrent_loading_card = None;
    app.ai_advice.torrent_pending = None;
    app.ai_advice.torrent_error = None;
    app.ai_advice.expanded_source_cards.clear();

    let Some(pid) = project_id else {
        return;
    };
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.source_load_pending = Some(rx);
    hook(
        "source-plan-load".to_owned(),
        json!({ "project_id": pid }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                if !value.get("found").and_then(serde_json::Value::as_bool).unwrap_or(false) {
                    return Ok(None);
                }
                let plan_val = value.get("plan").cloned().unwrap_or(value);
                serde_json::from_value::<SourcePlanDoc>(plan_val).map(Some).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
    request_ingest_jobs_poll(app, ctx);
}

fn toggle_candidate_picker(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str) {
    if app.ai_advice.candidates_open_card.as_deref() == Some(card_key) {
        app.ai_advice.candidates_open_card = None;
        return;
    }
    app.ai_advice.candidates_open_card = Some(card_key.to_owned());
    app.ai_advice.custom_url_input.clear();
    if !app.ai_advice.candidates_by_card.contains_key(card_key) && !query.trim().is_empty() {
        request_source_candidates(app, ctx, card_key, query);
    }
}

fn request_source_candidates(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.candidates_error = Some((card_key.to_owned(), tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned()));
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.candidates_loading_card = Some(card_key.to_owned());
    app.ai_advice.candidates_error = None;
    app.ai_advice.candidates_pending = Some((card_key.to_owned(), rx));
    hook(
        "source-candidates".to_owned(),
        json!({ "query": query, "limit": 3 }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("results").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<VideoCandidate>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_category_batch_download_bar(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, cat_id: &str, items: &[SourceRecommendation]) {
    let mut pending_items: Vec<(usize, &SourceRecommendation)> = Vec::new();
    let mut active_count = 0usize;
    let mut imported_count = 0usize;

    for (idx, item) in items.iter().enumerate() {
        let card_key = format!("{cat_id}:{idx}");
        let is_active = app
            .ai_advice
            .ingest_jobs
            .iter()
            .any(|j| j.card_key == card_key && matches!(j.status.as_str(), "queued" | "downloading" | "ingesting" | "proxying" | "analyzing_cues"));
        if is_active {
            active_count += 1;
        } else if !item.imported_virtual_path.is_empty() {
            imported_count += 1;
        } else {
            pending_items.push((idx, item));
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        let batch_busy = app.ai_advice.ingest_batch_pending.is_some();
        if !pending_items.is_empty() {
            let label = tlf!("Download All ({count})", count = pending_items.len());
            let btn = ui.add_enabled(
                !batch_busy,
                egui::Button::new(RichText::new(&label).font(Tokens::semibold(11.0)).color(if batch_busy { t.text_dim } else { Color32::WHITE }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 24.0))
                    .fill(if batch_busy { t.field_bg } else { t.accent })
                    .corner_radius(5.0),
            );
            app.auto.add_response(&format!("aiAdvice.sources.downloadAll.{cat_id}"), &btn, &label);
            if btn.clicked() {
                start_batch_source_ingest(app, ctx, cat_id, &pending_items);
            }
        }
        if active_count > 0 {
            ui.spinner();
            ui.label(
                RichText::new(tlf!(
                    "Downloading {active} in background ({done}/{total} imported)",
                    active = active_count,
                    done = imported_count,
                    total = items.len()
                ))
                .size(10.5)
                .color(t.text_dim),
            );
        } else if pending_items.is_empty() && imported_count == items.len() {
            paint_subtle_tag(ui, tl!("All Imported ✓"), Color32::from_rgb(34, 197, 94));
        }
    });
}

fn start_source_ingest(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    (card_key, cat_id): (&str, &str),
    (url, query): (&str, &str),
    title: &str,
    scenes_to_clip: &str,
) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ingest_start_pending = Some((card_key.to_owned(), rx));
    app.ai_advice.cookie_drawer_card = None;
    hook(
        "source-ingest".to_owned(),
        json!({
            "project_id": project_id,
            "card_key": card_key,
            "category": cat_id,
            "url": url,
            "query": query,
            "title": title,
            "scenes_to_clip": scenes_to_clip,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let job_val = value.get("job").cloned().unwrap_or(value);
                serde_json::from_value::<SourceIngestJob>(job_val).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn start_batch_source_ingest(app: &mut FilmcraftApp, ctx: &egui::Context, cat_id: &str, pending_items: &[(usize, &SourceRecommendation)]) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let entries: Vec<serde_json::Value> = pending_items
        .iter()
        .map(|(idx, item)| {
            let q = if !item.search_query.is_empty() { item.search_query.as_str() } else { item.title.as_str() };
            json!({
                "card_key": format!("{cat_id}:{idx}"),
                "category": cat_id,
                "query": q,
                "title": item.title,
                "scenes_to_clip": item.scenes_to_clip,
            })
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ingest_batch_pending = Some(rx);
    app.ai_advice.candidates_open_card = None;
    hook(
        "source-ingest-batch".to_owned(),
        json!({ "project_id": project_id, "items": entries }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("jobs").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<SourceIngestJob>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_ingest_jobs_poll(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if app.ai_advice.ingest_poll_pending.is_some() {
        return;
    }
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ingest_last_poll_secs = ctx.input(|i| i.time);
    app.ai_advice.ingest_poll_pending = Some(rx);
    hook(
        "source-ingest-status".to_owned(),
        json!({ "project_id": project_id }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("jobs").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<SourceIngestJob>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn apply_ingest_job_to_plan(plan: &mut SourcePlanDoc, job: &SourceIngestJob) {
    let Some((cat_id, idx_str)) = job.card_key.split_once(':') else {
        return;
    };
    let Ok(idx) = idx_str.parse::<usize>() else {
        return;
    };
    let list = match cat_id {
        "youtube_videos" => &mut plan.youtube_videos,
        "documentaries" => &mut plan.documentaries,
        "movies" => &mut plan.movies,
        "public_materials" => &mut plan.public_materials,
        "broll_videos" => &mut plan.broll_videos,
        _ => return,
    };
    if let Some(item) = list.get_mut(idx) {
        item.imported_file_id = job.file_id.clone();
        item.imported_name = job.name.clone();
        item.imported_virtual_path = job.virtual_path.clone();
        item.imported_file_url = job.file_url.clone();
        item.imported_bytes = job.bytes;
        item.imported_source_url = job.url.clone();
        item.imported_proxy_path = job.proxy_path.clone();
        item.imported_proxy_url = job.proxy_url.clone();
        item.imported_proxy_bytes = job.proxy_bytes;
        item.highlight_cues = job.highlight_cues.clone();
    }
}

fn apply_promote_to_plan(plan: &mut SourcePlanDoc, card_key: &str, matched_local_film: &str) {
    let Some((cat_id, idx_str)) = card_key.split_once(':') else {
        return;
    };
    let Ok(idx) = idx_str.parse::<usize>() else {
        return;
    };
    let list = match cat_id {
        "youtube_videos" => &mut plan.youtube_videos,
        "documentaries" => &mut plan.documentaries,
        "movies" => &mut plan.movies,
        "public_materials" => &mut plan.public_materials,
        "broll_videos" => &mut plan.broll_videos,
        _ => return,
    };
    if let Some(item) = list.get_mut(idx) {
        if !item.in_local_library {
            plan.summary.in_library_count += 1;
            plan.summary.to_download_count = plan.summary.to_download_count.saturating_sub(1);
        }
        item.in_local_library = true;
        item.matched_local_film = matched_local_film.to_owned();
    }
}

fn apply_located_cues_to_plan(plan: &mut SourcePlanDoc, card_key: &str, cues: Vec<HighlightCue>) {
    let Some((cat_id, idx_str)) = card_key.split_once(':') else {
        return;
    };
    let Ok(idx) = idx_str.parse::<usize>() else {
        return;
    };
    let list = match cat_id {
        "youtube_videos" => &mut plan.youtube_videos,
        "documentaries" => &mut plan.documentaries,
        "movies" => &mut plan.movies,
        "public_materials" => &mut plan.public_materials,
        "broll_videos" => &mut plan.broll_videos,
        _ => return,
    };
    if let Some(item) = list.get_mut(idx) {
        item.highlight_cues = cues;
    }
}

fn find_project_item_by_path(session: &filmcraft_engine::Session, virtual_path: &str) -> Option<ItemId> {
    if virtual_path.is_empty() {
        return None;
    }
    session.project.items.values().find_map(|it| match &it.kind {
        ItemKind::Media(clip) => match &clip.media {
            MediaRef::File { path } if path == virtual_path => Some(it.id),
            _ => None,
        },
        _ => None,
    })
}

fn bin_path_for_category(cat_id: &str) -> Vec<String> {
    let sub = match cat_id {
        "public_materials" => tl!("Public Materials"),
        "broll_videos" => tl!("B-Roll Videos"),
        "movies" => tl!("Movies"),
        "documentaries" => tl!("Documentaries"),
        "film_library" => tl!("FilmLibrary"),
        "openlist" => tl!("OpenList Cloud"),
        _ => tl!("YouTube Videos"),
    };
    vec![tl!("AI Assets").to_owned(), sub.to_owned()]
}

fn trigger_project_media_import(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    card_key: &str,
    req: crate::hooks::ServerMediaImport,
    post_action: PostImportAction,
) {
    let Some(hook) = &app.hooks.import_server_media else {
        app.ui.status = tl!("Server media import hook is unavailable in this build.").to_owned();
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.project_import_pending = Some((card_key.to_owned(), post_action, rx));
    hook(
        req,
        Box::new(move |result| {
            let _ = tx.send(result);
            ctx_clone.request_repaint();
        }),
    );
}

fn open_item_in_source_at(app: &mut FilmcraftApp, item_id: ItemId, seek_sec: Option<f64>) -> Result<(), String> {
    app.session.execute("source.open", json!({ "item": item_id.0 })).map_err(|e| e.to_string())?;
    app.show_panel(PanelKind::Source);
    if let Some(sec) = seek_sec {
        let _ = app.session.execute("source.setPlayhead", json!({ "seconds": sec.max(0.0) }));
    }
    Ok(())
}

fn open_imported_item_in_source(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, item: &SourceRecommendation, seek_sec: Option<f64>) {
    if let Some(id) = find_project_item_by_path(&app.session, &item.imported_virtual_path) {
        if let Err(e) = open_item_in_source_at(app, id, seek_sec) {
            app.ui.status = e;
        }
        return;
    }
    // Self-heal: file exists on server from a prior session, re-import into bin and then open in Source Monitor.
    if !item.imported_virtual_path.is_empty() && !item.imported_file_url.is_empty() && item.imported_bytes > 0 {
        let cat_id = card_key.split(':').next().unwrap_or("youtube_videos");
        let req = crate::hooks::ServerMediaImport {
            virtual_path: item.imported_virtual_path.clone(),
            file_url: item.imported_file_url.clone(),
            bytes: item.imported_bytes,
            proxy_path: (!item.imported_proxy_path.is_empty()).then(|| item.imported_proxy_path.clone()),
            proxy_url: (!item.imported_proxy_url.is_empty()).then(|| item.imported_proxy_url.clone()),
            proxy_bytes: item.imported_proxy_bytes,
            bin_path: bin_path_for_category(cat_id),
        };
        trigger_project_media_import(app, ctx, card_key, req, PostImportAction::OpenInSource(Some(seek_sec.unwrap_or(0.0))));
    }
}

fn request_locate_clips(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, item: &SourceRecommendation) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    if item.imported_file_id.is_empty() {
        return;
    }
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.locate_pending = Some((card_key.to_owned(), rx));
    hook(
        "source-locate-clips".to_owned(),
        json!({
            "project_id": project_id,
            "card_key": card_key,
            "file_id": item.imported_file_id,
            "title": item.title,
            "scenes_to_clip": item.scenes_to_clip,
            "why": item.why,
            "max_cues": 5,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("highlight_cues").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<HighlightCue>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn place_imported_cue_on_v2(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    card_key: &str,
    item: &SourceRecommendation,
    cue: &HighlightCue,
    target_tick: Option<Tick>,
) {
    let source_in = Some(Tick::from_seconds_f64(cue.start_sec.max(0.0)));
    let raw_dur = cue.end_sec - cue.start_sec;
    let duration = Some(Tick::from_seconds_f64(if raw_dur >= 1.0 { raw_dur.min(30.0) } else { 8.0 }));
    if let Some(id) = find_project_item_by_path(&app.session, &item.imported_virtual_path) {
        match place_item_range_on_v2(&mut app.session, id, source_in, duration, target_tick) {
            Ok(at) => {
                app.session.set_playhead(at);
                app.ui.status = tl!("Placed clip slice on V2 track (video-only, Ctrl+Z to undo).").to_owned();
            }
            Err(e) => {
                app.ui.status = e;
            }
        }
        return;
    }
    if !item.imported_virtual_path.is_empty() && !item.imported_file_url.is_empty() && item.imported_bytes > 0 {
        let cat_id = card_key.split(':').next().unwrap_or("youtube_videos");
        let req = crate::hooks::ServerMediaImport {
            virtual_path: item.imported_virtual_path.clone(),
            file_url: item.imported_file_url.clone(),
            bytes: item.imported_bytes,
            proxy_path: (!item.imported_proxy_path.is_empty()).then(|| item.imported_proxy_path.clone()),
            proxy_url: (!item.imported_proxy_url.is_empty()).then(|| item.imported_proxy_url.clone()),
            proxy_bytes: item.imported_proxy_bytes,
            bin_path: bin_path_for_category(cat_id),
        };
        trigger_project_media_import(app, ctx, card_key, req, PostImportAction::PlaceRangeOnV2 { source_in, duration, target_tick });
    }
}

fn request_promote_to_library(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, cat_id: &str, file_id: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.promote_pending = Some((card_key.to_owned(), rx));
    hook(
        "source-promote-library".to_owned(),
        json!({
            "project_id": project_id,
            "card_key": card_key,
            "file_id": file_id,
            "category": cat_id,
        }),
        Box::new(move |result| {
            let parsed = result.map(|value| value.get("matched_local_film").and_then(serde_json::Value::as_str).unwrap_or("").to_owned());
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn save_youtube_cookies_and_retry(app: &mut FilmcraftApp, ctx: &egui::Context, (card_key, cat_id): (&str, &str), retry_url: &str, item: &SourceRecommendation) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let raw = std::mem::take(&mut app.ai_advice.cookie_input);
    if raw.trim().is_empty() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    // Encode retry metadata cleanly inside the pending tuple: `"card_key|cat_id|title|scenes"` -> wait, keep simple!
    app.ai_advice.cookie_save_pending = Some((format!("{card_key}|{cat_id}|{}", item.title), retry_url.to_owned(), rx));
    hook(
        "media-cookies".to_owned(),
        json!({ "cookies": raw }),
        Box::new(move |result| {
            let parsed = result.map(|v| v.get("entry_count").and_then(serde_json::Value::as_u64).unwrap_or(0) as usize);
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn poll_source_ingest_tasks(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some((card_key, rx)) = app.ai_advice.candidates_pending.take() {
        match rx.try_recv() {
            Ok(Ok(list)) => {
                app.ai_advice.candidates_loading_card = None;
                app.ai_advice.candidates_error = None;
                app.ai_advice.candidates_by_card.insert(card_key, list);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.candidates_loading_card = None;
                app.ai_advice.candidates_error = Some((card_key, error));
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.candidates_loading_card = None;
                app.ai_advice.candidates_error = Some((card_key, tl!("Candidate search stopped unexpectedly.").to_owned()));
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.candidates_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((card_key, rx)) = app.ai_advice.ingest_start_pending.take() {
        match rx.try_recv() {
            Ok(Ok(job)) => {
                app.ai_advice.ingest_jobs.retain(|j| j.job_id != job.job_id);
                app.ai_advice.ingest_jobs.insert(0, job);
                request_ingest_jobs_poll(app, ctx);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                let _ = card_key;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ui.status = tl!("Download request stopped unexpectedly.").to_owned();
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.ingest_start_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.ingest_batch_pending.take() {
        match rx.try_recv() {
            Ok(Ok(jobs)) => {
                let count = jobs.len();
                for job in jobs {
                    app.ai_advice.ingest_jobs.retain(|j| j.job_id != job.job_id);
                    app.ai_advice.ingest_jobs.insert(0, job);
                }
                app.ui.status = tlf!("Queued {count} video(s) to download & import in the background.", count = count);
                request_ingest_jobs_poll(app, ctx);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ui.status = tl!("Download request stopped unexpectedly.").to_owned();
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.ingest_batch_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.ingest_poll_pending.take() {
        match rx.try_recv() {
            Ok(Ok(jobs)) => {
                for job in &jobs {
                    if job.status == "done" && !job.virtual_path.is_empty() && !app.ai_advice.imported_job_ids.contains(&job.job_id) {
                        app.ai_advice.imported_job_ids.insert(job.job_id.clone());
                        if let Some(plan) = app.ai_advice.source_plan.as_mut() {
                            apply_ingest_job_to_plan(plan, job);
                        }
                        if find_project_item_by_path(&app.session, &job.virtual_path).is_none() {
                            app.ai_advice.pending_project_imports.push_back(PendingProjectImport {
                                card_key: job.card_key.clone(),
                                req: crate::hooks::ServerMediaImport {
                                    virtual_path: job.virtual_path.clone(),
                                    file_url: job.file_url.clone(),
                                    bytes: job.bytes,
                                    proxy_path: (!job.proxy_path.is_empty()).then(|| job.proxy_path.clone()),
                                    proxy_url: (!job.proxy_url.is_empty()).then(|| job.proxy_url.clone()),
                                    proxy_bytes: job.proxy_bytes,
                                    bin_path: bin_path_for_category(&job.category),
                                },
                                post_action: PostImportAction::None,
                            });
                        }
                    }
                }
                app.ai_advice.ingest_jobs = jobs;
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.ingest_poll_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
    }

    // Drain completed downloads / watch-folder hits / FilmLibrary clips into the active project's Media Bin one by one.
    if app.ai_advice.project_import_pending.is_none()
        && let Some(item) = app.ai_advice.pending_project_imports.pop_front()
    {
        trigger_project_media_import(app, ctx, &item.card_key, item.req, item.post_action);
    }

    let has_active_ingest =
        app.ai_advice.ingest_jobs.iter().any(|j| matches!(j.status.as_str(), "queued" | "downloading" | "ingesting" | "proxying" | "analyzing_cues"));
    if has_active_ingest && app.ai_advice.ingest_poll_pending.is_none() {
        let now = ctx.input(|i| i.time);
        if now - app.ai_advice.ingest_last_poll_secs >= 0.85 {
            request_ingest_jobs_poll(app, ctx);
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    poll_project_import_and_locate(app, ctx);
    reconcile_source_plan_bins(app);
}

/// Find cards marked imported in `source_plan.json` whose media file is not yet present in the
/// active project's Media Bin (e.g. finished across reloads or after server-side remux).
pub fn missing_imported_cards_for_bin_sync(
    session: &filmcraft_engine::Session,
    plan: &SourcePlanDoc,
    already_attempted: &HashSet<String>,
) -> Vec<(String, crate::hooks::ServerMediaImport)> {
    let categories: [(&str, &[SourceRecommendation]); 5] = [
        ("youtube_videos", &plan.youtube_videos),
        ("documentaries", &plan.documentaries),
        ("movies", &plan.movies),
        ("public_materials", &plan.public_materials),
        ("broll_videos", &plan.broll_videos),
    ];
    let mut missing = Vec::new();
    for (cat_id, items) in categories {
        for (idx, item) in items.iter().enumerate() {
            if item.imported_virtual_path.is_empty() || item.imported_file_url.is_empty() || item.imported_bytes == 0 {
                continue;
            }
            if already_attempted.contains(&item.imported_virtual_path) {
                continue;
            }
            let in_bin = find_project_item_by_path(session, &item.imported_virtual_path).is_some()
                || (!item.imported_proxy_path.is_empty() && find_project_item_by_path(session, &item.imported_proxy_path).is_some());
            if in_bin {
                continue;
            }
            missing.push((
                format!("{cat_id}:{idx}"),
                crate::hooks::ServerMediaImport {
                    virtual_path: item.imported_virtual_path.clone(),
                    file_url: item.imported_file_url.clone(),
                    bytes: item.imported_bytes,
                    proxy_path: (!item.imported_proxy_path.is_empty()).then(|| item.imported_proxy_path.clone()),
                    proxy_url: (!item.imported_proxy_url.is_empty()).then(|| item.imported_proxy_url.clone()),
                    proxy_bytes: item.imported_proxy_bytes,
                    bin_path: bin_path_for_category(cat_id),
                },
            ));
        }
    }
    missing
}

fn reconcile_source_plan_bins(app: &mut FilmcraftApp) {
    if app.hooks.import_server_media.is_none() {
        return;
    }
    let Some(plan) = app.ai_advice.source_plan.as_ref() else {
        return;
    };
    let missing = missing_imported_cards_for_bin_sync(&app.session, plan, &app.ai_advice.synced_bin_paths);
    for (card_key, req) in missing {
        app.ai_advice.synced_bin_paths.insert(req.virtual_path.clone());
        app.ai_advice.pending_project_imports.push_back(PendingProjectImport { card_key, req, post_action: PostImportAction::None });
    }
}

fn poll_project_import_and_locate(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some((card_key, post_action, rx)) = app.ai_advice.project_import_pending.take() {
        match rx.try_recv() {
            Ok(Ok(item_id)) => {
                match post_action {
                    PostImportAction::None => {
                        app.ui.status = tl!("Imported video into project Media Bin (AI Assets).").to_owned();
                    }
                    PostImportAction::OpenInSource(seek) => {
                        app.ui.status = tl!("Imported video into project Media Bin (AI Assets).").to_owned();
                        let _ = open_item_in_source_at(app, ItemId(item_id), seek);
                    }
                    PostImportAction::PlaceOnV2(target_tick) => match place_item_on_v2(&mut app.session, ItemId(item_id), target_tick) {
                        Ok(at) => {
                            app.session.set_playhead(at);
                            app.ui.status = tl!("Placed shot on V2 track (video-only, Ctrl+Z to undo).").to_owned();
                        }
                        Err(e) => {
                            app.ui.status = e;
                        }
                    },
                    PostImportAction::PlaceRangeOnV2 { source_in, duration, target_tick } => {
                        match place_item_range_on_v2(&mut app.session, ItemId(item_id), source_in, duration, target_tick) {
                            Ok(at) => {
                                app.session.set_playhead(at);
                                app.ui.status = tl!("Placed clip slice on V2 track (video-only, Ctrl+Z to undo).").to_owned();
                            }
                            Err(e) => {
                                app.ui.status = e;
                            }
                        }
                    }
                    PostImportAction::PlaceAudioOnA2(target_tick) => match place_audio_sfx_on_a2(&mut app.session, ItemId(item_id), target_tick) {
                        Ok(at) => {
                            app.session.set_playhead(at);
                            app.ui.status = tl!("Placed SFX clip on A2 track (Ctrl+Z to undo).").to_owned();
                        }
                        Err(e) => {
                            app.ui.status = e;
                        }
                    },
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                let _ = card_key;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.project_import_pending = Some((card_key, post_action, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((card_key, rx)) = app.ai_advice.promote_pending.take() {
        match rx.try_recv() {
            Ok(Ok(matched)) => {
                if let Some(plan) = app.ai_advice.source_plan.as_mut() {
                    apply_promote_to_plan(plan, &card_key, &matched);
                }
                app.ui.status = tl!("Saved video to local FilmLibrary (Z:\\FilmLibrary\\Films).").to_owned();
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.promote_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((card_key, rx)) = app.ai_advice.locate_pending.take() {
        match rx.try_recv() {
            Ok(Ok(cues)) => {
                let count = cues.len();
                if let Some(plan) = app.ai_advice.source_plan.as_mut() {
                    apply_located_cues_to_plan(plan, &card_key, cues);
                }
                app.ui.status = tlf!("Located {count} clippable scenes.", count = count);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.locate_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((meta, retry_url, rx)) = app.ai_advice.cookie_save_pending.take() {
        match rx.try_recv() {
            Ok(Ok(count)) => {
                app.ai_advice.cookie_drawer_card = None;
                app.ui.status = tlf!("Saved YouTube cookies ({count} entries). Retrying download…", count = count);
                let mut parts = meta.splitn(3, '|');
                let ck = parts.next().unwrap_or("");
                let cat = parts.next().unwrap_or("youtube_videos");
                let title = parts.next().unwrap_or("");
                if !ck.is_empty() {
                    start_source_ingest(app, ctx, (ck, cat), (&retry_url, title), title, "");
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.cookie_save_pending = Some((meta, retry_url, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// MAJI-41: Internet Archive, Storyblocks Watch-Folder, FilmLibrary V2 Bridge,
// Direct Local MCP Client & Non-blocking AGY/Codex Agent Dispatch
// ---------------------------------------------------------------------------

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else if *b == b' ' {
            out.push_str("%20");
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn storyblocks_search_url(query: &str) -> String {
    let clean = query.trim();
    if clean.is_empty() {
        "https://www.storyblocks.com/video".to_owned()
    } else {
        format!("https://www.storyblocks.com/video/search/{}", url_encode_component(clean))
    }
}

/// Place an imported project item (or a specific `[source_in, source_in + duration)` slice of it)
/// onto track `V2` (creating a new video track if the active sequence has fewer than 2 video tracks)
/// with video-only (`audio: false`) so it never overwrites host audio.
pub fn place_item_range_on_v2(
    session: &mut filmcraft_engine::Session,
    item_id: ItemId,
    source_in: Option<Tick>,
    duration: Option<Tick>,
    target_tick: Option<Tick>,
) -> Result<Tick, String> {
    let (track_arg, at) = {
        let seq = session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
        let track = if seq.video_tracks.len() >= 2 { json!(seq.video_tracks[1].id.0) } else { json!("new") };
        let tick = target_tick.unwrap_or_else(|| session.playhead());
        (track, tick.max(Tick::ZERO))
    };
    let mut params = json!({
        "item": item_id.0,
        "track": track_arg,
        "time": at.0,
        "video": true,
        "audio": false,
    });
    if let Some(obj) = params.as_object_mut() {
        if let Some(sin) = source_in {
            obj.insert("sourceIn".into(), json!(sin.max(Tick::ZERO).0));
        }
        if let Some(dur) = duration.filter(|d| *d > Tick::ZERO) {
            obj.insert("duration".into(), json!(dur.0));
        }
    }
    session.execute("timeline.place", params).map_err(|e| e.to_string())?;
    Ok(at)
}

/// Place an imported project item onto track `V2` with video-only (`audio: false`).
pub fn place_item_on_v2(session: &mut filmcraft_engine::Session, item_id: ItemId, target_tick: Option<Tick>) -> Result<Tick, String> {
    place_item_range_on_v2(session, item_id, None, None, target_tick)
}

fn toggle_ia_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str) {
    if app.ai_advice.ia_open_card.as_deref() == Some(card_key) {
        app.ai_advice.ia_open_card = None;
        return;
    }
    app.ai_advice.ia_open_card = Some(card_key.to_owned());
    if !app.ai_advice.ia_by_card.contains_key(card_key) && !query.trim().is_empty() {
        request_ia_search(app, ctx, card_key, query);
    }
}

fn request_ia_search(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.ia_error = Some((card_key.to_owned(), tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned()));
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ia_loading_card = Some(card_key.to_owned());
    app.ai_advice.ia_error = None;
    app.ai_advice.ia_pending = Some((card_key.to_owned(), rx));
    hook(
        "ia-search".to_owned(),
        json!({ "query": query, "limit": 3 }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("results").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<VideoCandidate>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn start_ia_ingest(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, cand: &VideoCandidate) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ingest_start_pending = Some((card_key.to_owned(), rx));
    hook(
        "ia-ingest".to_owned(),
        json!({
            "project_id": project_id,
            "card_key": card_key,
            "identifier": cand.id,
            "url": cand.url,
            "title": cand.title,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let job_val = value.get("job").cloned().unwrap_or(value);
                serde_json::from_value::<SourceIngestJob>(job_val).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_card_ia_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, card_key: &str, item: &SourceRecommendation) {
    let loading = app.ai_advice.ia_loading_card.as_deref() == Some(card_key);
    let err = app.ai_advice.ia_error.as_ref().filter(|(ck, _)| ck == card_key).map(|(_, e)| e.clone());
    let list = app.ai_advice.ia_by_card.get(card_key).cloned().unwrap_or_default();

    egui::Frame::NONE
        .fill(t.app_bg)
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(16, 185, 129, 110)))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(9, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 6.0);
            ui.label(
                RichText::new(tl!("Internet Archive Public Domain Footage (archive.org)")).font(Tokens::semibold(10.5)).color(Color32::from_rgb(16, 185, 129)),
            );
            if loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tl!("Searching Internet Archive…")).size(11.0).color(t.text_dim));
                });
            } else if let Some(msg) = err {
                ui.add(egui::Label::new(RichText::new(msg).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
            } else if list.is_empty() {
                ui.label(RichText::new(tl!("No playable MP4 archives found for this query on archive.org.")).size(10.5).color(t.text_dim));
            } else {
                for (ci, cand) in list.iter().enumerate() {
                    egui::Frame::NONE
                        .fill(t.control_surface)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                            ui.add(egui::Label::new(RichText::new(&cand.title).font(Tokens::semibold(11.0)).color(t.text)).wrap());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 3.0);
                                let mut meta = cand.channel.clone();
                                if !cand.duration_tc.is_empty() {
                                    if !meta.is_empty() {
                                        meta.push_str(" · ");
                                    }
                                    meta.push_str(&cand.duration_tc);
                                }
                                if cand.size_mb > 0.0 {
                                    if !meta.is_empty() {
                                        meta.push_str(" · ");
                                    }
                                    meta.push_str(&format!("{:.1} MB", cand.size_mb));
                                }
                                if !meta.is_empty() {
                                    ui.label(RichText::new(meta).size(10.0).color(t.text_faint));
                                }
                                if cand.already_downloaded {
                                    paint_subtle_tag(ui, tl!("Cached Locally"), Color32::from_rgb(34, 197, 94));
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                let dl_label = if cand.already_downloaded { tl!("Reuse & Import") } else { tl!("Download & Import") };
                                let dl_btn = ui.add(
                                    egui::Button::new(RichText::new(dl_label).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .min_size(egui::vec2(0.0, 22.0))
                                        .fill(Color32::from_rgb(16, 185, 129))
                                        .corner_radius(4.0),
                                );
                                app.auto.add_response(&format!("aiAdvice.src.{card_key}.ia.{ci}.download"), &dl_btn, dl_label);
                                if dl_btn.clicked() {
                                    app.ai_advice.ia_open_card = None;
                                    start_ia_ingest(app, ctx, card_key, cand);
                                }
                                if !cand.page_url.is_empty() {
                                    let open_btn = ui.add(egui::Button::new(RichText::new(tl!("Open Page")).size(10.5).color(t.hot_text)).frame(false));
                                    if open_btn.clicked() {
                                        crate::links::open(app, ctx, &cand.page_url);
                                    }
                                }
                            });
                        });
                }
            }
            let _ = item;
        });
}

fn request_watch_folder(app: &mut FilmcraftApp, ctx: &egui::Context, action: &str) {
    if app.ai_advice.watch_pending.is_some() && action == "status" {
        return;
    }
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.watch_last_poll_secs = ctx.input(|i| i.time);
    app.ai_advice.watch_pending = Some(rx);
    hook(
        "watch-folder".to_owned(),
        json!({ "action": action, "project_id": project_id }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<WatchFolderStatus>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_broll_watch_folder_bar(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    if !app.ai_advice.watch_initialized {
        app.ai_advice.watch_initialized = true;
        request_watch_folder(app, ctx, "status");
    }
    let status = app.ai_advice.watch_status.clone();
    let enabled = status.as_ref().is_some_and(|s| s.enabled);
    let folder = status.as_ref().map(|s| s.folder.as_str()).filter(|s| !s.is_empty()).unwrap_or("Downloads");
    let count = status.as_ref().map_or(0, |s| s.ingested_count);
    let busy = app.ai_advice.watch_pending.is_some();

    let border = if enabled { Color32::from_rgb(34, 197, 94) } else { t.separator };
    let bg = if enabled { Color32::from_rgba_unmultiplied(34, 197, 94, 18) } else { t.app_bg };
    egui::Frame::NONE.fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(6.0).inner_margin(egui::Margin::symmetric(9, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        ui.horizontal_wrapped(|ui| {
            let toggle_label = if enabled { tlf!("Watching Downloads ● ({count})", count = count) } else { tl!("Enable Auto-Ingest Downloads").to_owned() };
            let btn = ui.add_enabled(
                !busy,
                egui::Button::new(RichText::new(&toggle_label).font(Tokens::semibold(10.5)).color(if enabled { Color32::WHITE } else { t.text }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 23.0))
                    .fill(if enabled { Color32::from_rgb(22, 163, 74) } else { t.control_surface })
                    .stroke(if enabled { Stroke::NONE } else { Stroke::new(1.0, t.field_border) })
                    .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.broll.watchToggle", &btn, &toggle_label);
            if btn.clicked() {
                request_watch_folder(app, ctx, if enabled { "stop" } else { "start" });
            }
            ui.label(RichText::new(folder).font(Tokens::mono(10.0)).color(t.text_dim));
        });
        ui.add(
            egui::Label::new(
                RichText::new(tl!("Click Search on Storyblocks below and download any 4K MP4 — new files auto-import into AI Assets / B-Roll Videos."))
                    .size(10.5)
                    .color(t.text_faint),
            )
            .wrap(),
        );
        if let Some(err) = status.as_ref().map(|s| s.last_error.as_str()).filter(|e| !e.is_empty()) {
            ui.add(egui::Label::new(RichText::new(err).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
        }
    });
}

fn toggle_library_shots_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str, matched_film: &str) {
    if app.ai_advice.lib_open_card.as_deref() == Some(card_key) {
        app.ai_advice.lib_open_card = None;
        return;
    }
    app.ai_advice.lib_open_card = Some(card_key.to_owned());
    if !app.ai_advice.lib_shots_by_card.contains_key(card_key) {
        request_library_shots_search(app, ctx, card_key, query, matched_film);
    }
}

fn request_library_shots_search(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str, matched_film: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.lib_search_error = Some((card_key.to_owned(), tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned()));
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.lib_loading_card = Some(card_key.to_owned());
    app.ai_advice.lib_search_error = None;
    app.ai_advice.lib_search_pending = Some((card_key.to_owned(), rx));
    hook(
        "library-shots-search".to_owned(),
        json!({ "query": query, "film": matched_film, "limit": 5 }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("shots").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<LibraryShotHit>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_library_shot_ingest(app: &mut FilmcraftApp, ctx: &egui::Context, shot: &LibraryShotHit, place_on_v2: bool, target_tick: Option<Tick>) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.lib_shot_ingest_busy = Some(shot.shot_id.clone());
    app.ai_advice.lib_shot_ingest_pending = Some((shot.shot_id.clone(), place_on_v2, target_tick, rx));
    app.ui.status = tl!("Fetching source MP4 shot from local FilmLibrary…").to_owned();
    hook(
        "library-shot-ingest".to_owned(),
        json!({
            "shot_id": shot.shot_id,
            "film": shot.film,
            "timecode": shot.timecode,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<LibraryShotIngestResult>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_card_library_shots_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, card_key: &str, target_tick: Option<Tick>) {
    let loading = app.ai_advice.lib_loading_card.as_deref() == Some(card_key);
    let err = app.ai_advice.lib_search_error.as_ref().filter(|(ck, _)| ck == card_key).map(|(_, e)| e.clone());
    let shots = app.ai_advice.lib_shots_by_card.get(card_key).cloned().unwrap_or_default();

    egui::Frame::NONE
        .fill(t.app_bg)
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(16, 185, 129, 110)))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(9, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 6.0);
            ui.label(
                RichText::new(tl!("Matched Shots from Local FilmLibrary (127.0.0.1:8765)")).font(Tokens::semibold(10.5)).color(Color32::from_rgb(16, 185, 129)),
            );
            if loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tl!("Searching local FilmLibrary shots…")).size(11.0).color(t.text_dim));
                });
            } else if let Some(msg) = err {
                ui.add(egui::Label::new(RichText::new(msg).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
            } else if shots.is_empty() {
                ui.label(
                    RichText::new(tl!("No matching shots in local FilmLibrary yet. You can search torrents via Agent Dispatch -> MCP."))
                        .size(10.5)
                        .color(t.text_dim),
                );
            } else {
                let any_shot_busy = app.ai_advice.lib_shot_ingest_pending.is_some();
                for (si, shot) in shots.iter().enumerate() {
                    let shot_busy = app.ai_advice.lib_shot_ingest_busy.as_deref() == Some(shot.shot_id.as_str());
                    egui::Frame::NONE
                        .fill(t.control_surface)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                            ui.horizontal_wrapped(|ui| {
                                let pct = (shot.score * 100.0).round().clamp(0.0, 100.0) as u32;
                                paint_badge(ui, &format!("{pct}%"), Color32::from_rgb(16, 185, 129));
                                ui.label(RichText::new(&shot.film).font(Tokens::semibold(11.0)).color(t.text));
                                if !shot.timecode.is_empty() {
                                    ui.label(
                                        RichText::new(format!("{} · {:.1}s", shot.timecode, shot.duration_sec)).font(Tokens::mono(10.0)).color(t.text_faint),
                                    );
                                }
                            });
                            if !shot.description.is_empty() {
                                ui.add(egui::Label::new(RichText::new(&shot.description).size(10.5).color(t.text_dim)).wrap());
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                                let v2_label = if shot_busy { tl!("Importing…") } else { tl!("Place on V2") };
                                let v2_btn = ui.add_enabled(
                                    !any_shot_busy && app.session.active_sequence().is_some(),
                                    egui::Button::new(RichText::new(v2_label).font(Tokens::semibold(10.5)).color(if any_shot_busy {
                                        t.text_dim
                                    } else {
                                        Color32::WHITE
                                    }))
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .min_size(egui::vec2(0.0, 22.0))
                                    .fill(if any_shot_busy { t.field_bg } else { t.accent })
                                    .corner_radius(4.0),
                                );
                                app.auto.add_response(&format!("aiAdvice.src.{card_key}.lib.{si}.placeV2"), &v2_btn, v2_label);
                                if v2_btn.clicked() {
                                    request_library_shot_ingest(app, ctx, shot, true, target_tick);
                                }

                                let bin_btn = ui.add_enabled(
                                    !any_shot_busy,
                                    egui::Button::new(RichText::new(tl!("Import to Bin")).size(10.5).color(t.text))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .min_size(egui::vec2(0.0, 22.0))
                                        .fill(t.app_bg)
                                        .stroke(Stroke::new(1.0, t.field_border))
                                        .corner_radius(4.0),
                                );
                                app.auto.add_response(&format!("aiAdvice.src.{card_key}.lib.{si}.importBin"), &bin_btn, tl!("Import to Bin"));
                                if bin_btn.clicked() {
                                    request_library_shot_ingest(app, ctx, shot, false, None);
                                }

                                if !shot.clip_url.is_empty() {
                                    let prev = ui.add(egui::Button::new(RichText::new(tl!("Preview Shot")).size(10.5).color(t.hot_text)).frame(false));
                                    if prev.clicked() {
                                        crate::links::open(app, ctx, &shot.clip_url);
                                    }
                                }
                            });
                        });
                }
            }
        });
}

fn build_mcp_arguments(tool: Option<&McpToolInfo>, raw_input: &str) -> Result<serde_json::Value, String> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    if trimmed.starts_with('{') {
        let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| tlf!("Invalid JSON arguments: {error}", error = e.to_string()))?;
        if !val.is_object() {
            return Err(tl!("MCP arguments JSON must be an object ({...}).").to_owned());
        }
        return Ok(val);
    }
    let param_key = tool.and_then(|t| t.required_params.first().or_else(|| t.param_names.first())).map(String::as_str).unwrap_or("query");
    let mut map = serde_json::Map::new();
    map.insert(param_key.to_owned(), serde_json::Value::String(trimmed.to_owned()));
    Ok(serde_json::Value::Object(map))
}

fn request_mcp_servers(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.mcp_servers_pending = Some(rx);
    app.ai_advice.mcp_error = None;
    hook(
        "mcp-servers".to_owned(),
        json!({}),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let servers =
                    serde_json::from_value::<Vec<McpServerInfo>>(value.get("servers").cloned().unwrap_or_else(|| json!([]))).map_err(|e| e.to_string())?;
                let found = value.get("config_found").and_then(serde_json::Value::as_bool).unwrap_or(false);
                Ok((servers, found))
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_mcp_tools(app: &mut FilmcraftApp, ctx: &egui::Context, server: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.mcp_tools_loading = Some(server.to_owned());
    app.ai_advice.mcp_error = None;
    app.ai_advice.mcp_tools_pending = Some((server.to_owned(), rx));
    hook(
        "mcp-tools".to_owned(),
        json!({ "server": server }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("tools").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<McpToolInfo>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_mcp_call(app: &mut FilmcraftApp, ctx: &egui::Context, server: &str, tool: &str, args: serde_json::Value) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.mcp_error = None;
    app.ai_advice.mcp_call_pending = Some(rx);
    hook(
        "mcp-call".to_owned(),
        json!({ "server": server, "tool": tool, "arguments": args }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<McpCallResult>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn build_project_agent_context(app: &FilmcraftApp) -> String {
    let title = active_title(app);
    let mut lines = vec![format!("工程名称：{title}")];
    if let Some(pid) = active_server_project_id(&app.session) {
        lines.push(format!("工程 ID：{pid}"));
    }
    if let Some(seq) = app.session.active_sequence() {
        let rate = seq.settings.frame_rate;
        let df = seq.settings.drop_frame;
        let ph = format_time(app.session.playhead(), rate, df, TimeDisplay::Timecode, 48_000);
        lines.push(format!("当前播放头：{ph}（视频轨数：{}）", seq.video_tracks.len()));
        if let Some(end) = active_sequence_end_tick(&app.session) {
            let dur = format_time(end, rate, df, TimeDisplay::Timecode, 48_000);
            lines.push(format!("序列总时长：{dur}"));
        }
    }
    if let Some(plan) = &app.ai_advice.source_plan
        && !plan.core_themes.is_empty()
    {
        lines.push(format!("核心主题：{}", plan.core_themes.join(" / ")));
    }
    lines.join("\n")
}

fn request_agent_tasks(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if app.ai_advice.agent_poll_pending.is_some() {
        return;
    }
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.agent_last_poll_secs = ctx.input(|i| i.time);
    app.ai_advice.agent_poll_pending = Some(rx);
    hook(
        "agent-tasks".to_owned(),
        json!({ "project_id": project_id }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<AgentTasksResponse>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_agent_dispatch(app: &mut FilmcraftApp, ctx: &egui::Context, agent: &str, prompt: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.agent_error = Some(tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned());
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let project_context = if !app.ai_advice.agent_skip_context { build_project_agent_context(app) } else { String::new() };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.agent_error = None;
    app.ai_advice.agent_dispatch_pending = Some(rx);
    hook(
        "agent-dispatch".to_owned(),
        json!({
            "agent": agent,
            "prompt": prompt,
            "project_context": project_context,
            "project_id": project_id,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let task_val = value.get("task").cloned().unwrap_or(value);
                serde_json::from_value::<AgentTask>(task_val).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_agent_hub_view(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    if !app.ai_advice.agent_hub_initialized {
        app.ai_advice.agent_hub_initialized = true;
        request_mcp_servers(app, ctx);
        request_agent_tasks(app, ctx);
    }

    let scroll_h = ui.available_height().max(80.0);
    egui::ScrollArea::vertical()
        .id_salt("ai-advice-agent-hub-scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 12.0).max(120.0));
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 10.0);

            draw_mcp_toolbox_card(app, ctx, ui, t);
            draw_agent_dispatch_card(app, ctx, ui, t);
            ui.add_space(6.0);
        });
}

fn draw_mcp_toolbox_card(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    let accent = Color32::from_rgb(56, 189, 248);
    let frame_resp = egui::Frame::NONE
        .fill(t.control_surface)
        .stroke(Stroke::new(1.0, t.separator))
        .corner_radius(7.0)
        .inner_margin(egui::Margin { left: 11, right: 9, top: 9, bottom: 9 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 7.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(tl!("Direct Local MCP Toolbox")).font(Tokens::semibold(12.5)).color(t.text));
                paint_subtle_tag(ui, tl!("0 Token"), accent);
                let refresh = ui.add_enabled(
                    app.ai_advice.mcp_servers_pending.is_none(),
                    egui::Button::new(RichText::new(tl!("Refresh")).size(10.5).color(t.text_dim))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .fill(t.app_bg)
                        .stroke(Stroke::new(1.0, t.separator))
                        .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.mcp.refresh", &refresh, tl!("Refresh"));
                if refresh.clicked() {
                    app.ai_advice.mcp_tools_by_server.clear();
                    request_mcp_servers(app, ctx);
                }
            });

            ui.add(
                egui::Label::new(
                    RichText::new(tl!(
                        "Reads ~/.codex/config.toml directly and invokes local MCP tools (e.g. torrent-search, brave-search) in ~1–2s without LLM overhead."
                    ))
                    .size(10.5)
                    .color(t.text_dim),
                )
                .wrap(),
            );

            if app.ai_advice.mcp_servers_pending.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tl!("Loading configured MCP servers…")).size(11.0).color(t.text_dim));
                });
            } else if app.ai_advice.mcp_servers.is_empty() {
                ui.add(egui::Label::new(RichText::new(tl!("No MCP servers found in ~/.codex/config.toml.")).size(11.0).color(t.text_dim)).wrap());
            } else {
                // Server selector pills
                let servers = app.ai_advice.mcp_servers.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    for srv in &servers {
                        let active = app.ai_advice.mcp_selected_server == srv.name;
                        let label = format!("{} ({})", srv.name, srv.transport);
                        let btn = ui.add(
                            egui::Button::new(RichText::new(&label).font(if active { Tokens::semibold(10.5) } else { Tokens::ui(10.5) }).color(if active {
                                t.text
                            } else {
                                t.text_dim
                            }))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .min_size(egui::vec2(0.0, 22.0))
                            .fill(if active { Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 44) } else { t.app_bg })
                            .stroke(if active { Stroke::new(1.0, accent) } else { Stroke::new(1.0, t.separator) })
                            .corner_radius(11.0),
                        );
                        app.auto.add_response(&format!("aiAdvice.mcp.server.{}", srv.name), &btn, &srv.name);
                        if btn.clicked() {
                            app.ai_advice.mcp_selected_server = srv.name.clone();
                            app.ai_advice.mcp_selected_tool.clear();
                            app.ai_advice.mcp_last_result = None;
                            if !app.ai_advice.mcp_tools_by_server.contains_key(&srv.name) {
                                request_mcp_tools(app, ctx, &srv.name);
                            } else if let Some(first) = app.ai_advice.mcp_tools_by_server.get(&srv.name).and_then(|v| v.first()) {
                                app.ai_advice.mcp_selected_tool = first.name.clone();
                            }
                        }
                    }
                });

                let selected_srv = app.ai_advice.mcp_selected_server.clone();
                if !selected_srv.is_empty() {
                    if app.ai_advice.mcp_tools_loading.as_deref() == Some(selected_srv.as_str()) {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new(tlf!("Connecting to MCP server {name}…", name = selected_srv)).size(11.0).color(t.text_dim));
                        });
                    } else if let Some(tools) = app.ai_advice.mcp_tools_by_server.get(&selected_srv).cloned() {
                        if tools.is_empty() {
                            ui.label(RichText::new(tl!("This MCP server exposed no tools.")).size(10.5).color(t.text_dim));
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                for tool in &tools {
                                    let active = app.ai_advice.mcp_selected_tool == tool.name;
                                    let btn = ui.add(
                                        egui::Button::new(RichText::new(&tool.name).font(Tokens::mono(10.5)).color(if active {
                                            Color32::WHITE
                                        } else {
                                            t.text_dim
                                        }))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .min_size(egui::vec2(0.0, 22.0))
                                        .fill(if active { t.accent } else { t.app_bg })
                                        .stroke(Stroke::new(1.0, t.separator))
                                        .corner_radius(4.0),
                                    );
                                    app.auto.add_response(&format!("aiAdvice.mcp.tool.{}", tool.name), &btn, &tool.name);
                                    if btn.clicked() {
                                        app.ai_advice.mcp_selected_tool = tool.name.clone();
                                    }
                                }
                            });

                            let active_tool = tools.iter().find(|tl| tl.name == app.ai_advice.mcp_selected_tool).or_else(|| tools.first());
                            if let Some(tool) = active_tool {
                                if !tool.description.is_empty() {
                                    ui.add(egui::Label::new(RichText::new(&tool.description).size(10.5).color(t.text_dim)).wrap());
                                }
                                let param_hint = tool
                                    .required_params
                                    .first()
                                    .or_else(|| tool.param_names.first())
                                    .map(|p| tlf!("Enter {param} value or JSON {{...}}…", param = p))
                                    .unwrap_or_else(|| tl!("Enter query or JSON {...}…").to_owned());
                                ui.horizontal(|ui| {
                                    let edit_w = (ui.available_width() - 82.0).max(90.0);
                                    let edit = ui.add(
                                        egui::TextEdit::singleline(&mut app.ai_advice.mcp_query_input)
                                            .id(egui::Id::unique("ai-advice-mcp-query"))
                                            .desired_width(edit_w)
                                            .hint_text(&param_hint)
                                            .font(Tokens::ui(11.0)),
                                    );
                                    app.auto.add_response("aiAdvice.mcp.queryInput", &edit, &param_hint);
                                    let calling = app.ai_advice.mcp_call_pending.is_some();
                                    let run = ui.add_enabled(
                                        !calling,
                                        egui::Button::new(RichText::new(tl!("Run Tool")).font(Tokens::semibold(10.5)).color(if calling {
                                            t.text_dim
                                        } else {
                                            Color32::WHITE
                                        }))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .min_size(egui::vec2(72.0, 24.0))
                                        .fill(if calling { t.field_bg } else { t.accent })
                                        .corner_radius(4.0),
                                    );
                                    app.auto.add_response("aiAdvice.mcp.run", &run, tl!("Run Tool"));
                                    if run.clicked() || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !calling) {
                                        match build_mcp_arguments(Some(tool), &app.ai_advice.mcp_query_input) {
                                            Ok(args) => request_mcp_call(app, ctx, &selected_srv, &tool.name, args),
                                            Err(e) => app.ai_advice.mcp_error = Some(e),
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
            }

            if app.ai_advice.mcp_call_pending.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tl!("Executing local MCP tool…")).size(11.0).color(t.text));
                });
            }
            if let Some(err) = &app.ai_advice.mcp_error {
                ui.add(egui::Label::new(RichText::new(err).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
            }
            if let Some(res) = app.ai_advice.mcp_last_result.clone() {
                egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        let status_color = if res.ok { Color32::from_rgb(34, 197, 94) } else { Color32::from_rgb(239, 68, 68) };
                        paint_subtle_tag(ui, &format!("{}:{}", res.server, res.tool), status_color);
                        let cp = ui.add(egui::Button::new(RichText::new(tl!("Copy Output")).size(10.5).color(t.hot_text)).frame(false));
                        if cp.clicked() {
                            ctx.copy_text(res.text.clone());
                            app.ui.status = tl!("Copied output to clipboard.").to_owned();
                        }
                    });
                    egui::ScrollArea::vertical().id_salt("ai-advice-mcp-output").max_height(180.0).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(&res.text).font(Tokens::mono(10.5)).color(t.text)).wrap());
                    });
                });
            }
        });
    let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.5, frame_resp.response.rect.height()));
    ui.painter().rect_filled(left_bar, 2.0, accent);
}

fn draw_agent_dispatch_card(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    let accent = Color32::from_rgb(168, 85, 247);
    if app.ai_advice.agent_selected.is_empty() {
        app.ai_advice.agent_selected =
            if app.ai_advice.agent_available.codex || !app.ai_advice.agent_available.agy { "codex".to_owned() } else { "agy".to_owned() };
    }

    let frame_resp = egui::Frame::NONE
        .fill(t.control_surface)
        .stroke(Stroke::new(1.0, t.separator))
        .corner_radius(7.0)
        .inner_margin(egui::Margin { left: 11, right: 9, top: 9, bottom: 9 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 7.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(tl!("Dispatch to Local AGY / Codex")).font(Tokens::semibold(12.5)).color(t.text));
                paint_subtle_tag(ui, tl!("Background"), accent);
            });

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                for (id, name, avail) in [("codex", "Codex CLI", app.ai_advice.agent_available.codex), ("agy", "AGY CLI", app.ai_advice.agent_available.agy)] {
                    let active = app.ai_advice.agent_selected == id;
                    let dot = if avail { "●" } else { "○" };
                    let label = format!("{dot} {name}");
                    let btn = ui.add(
                        egui::Button::new(RichText::new(&label).font(if active { Tokens::semibold(10.5) } else { Tokens::ui(10.5) }).color(if active {
                            t.text
                        } else {
                            t.text_dim
                        }))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .min_size(egui::vec2(0.0, 23.0))
                        .fill(if active { Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 44) } else { t.app_bg })
                        .stroke(if active { Stroke::new(1.0, accent) } else { Stroke::new(1.0, t.separator) })
                        .corner_radius(11.0),
                    );
                    app.auto.add_response(&format!("aiAdvice.agent.select.{id}"), &btn, &label);
                    if btn.clicked() {
                        app.ai_advice.agent_selected = id.to_owned();
                    }
                }
                let mut attach = !app.ai_advice.agent_skip_context;
                if ui.checkbox(&mut attach, tl!("Attach Project Context")).changed() {
                    app.ai_advice.agent_skip_context = !attach;
                }
            });

            let edit = ui.add(
                egui::TextEdit::multiline(&mut app.ai_advice.agent_prompt_input)
                    .id(egui::Id::unique("ai-advice-agent-prompt"))
                    .desired_rows(3)
                    .desired_width(ui.available_width())
                    .hint_text(tl!("Describe a research, footage sourcing, or editing automation task for AGY / Codex…"))
                    .font(Tokens::ui(11.5)),
            );
            app.auto.add_response("aiAdvice.agent.promptInput", &edit, tl!("Agent prompt"));

            ui.horizontal(|ui| {
                let busy = app.ai_advice.agent_dispatch_pending.is_some();
                let can_send = !busy && !app.ai_advice.agent_prompt_input.trim().is_empty();
                let send_btn = ui.add_enabled(
                    can_send,
                    egui::Button::new(RichText::new(tl!("Dispatch Task")).font(Tokens::semibold(11.0)).color(if can_send {
                        Color32::WHITE
                    } else {
                        t.text_dim
                    }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(88.0, 25.0))
                    .fill(if can_send { accent } else { t.field_bg })
                    .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.agent.dispatch", &send_btn, tl!("Dispatch Task"));
                if send_btn.clicked() {
                    let prompt = std::mem::take(&mut app.ai_advice.agent_prompt_input);
                    let agent = app.ai_advice.agent_selected.clone();
                    request_agent_dispatch(app, ctx, &agent, &prompt);
                }
            });

            if let Some(err) = &app.ai_advice.agent_error {
                ui.add(egui::Label::new(RichText::new(err).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
            }

            for task in app.ai_advice.agent_tasks.clone() {
                let running = matches!(task.status.as_str(), "queued" | "running");
                let badge_color = match task.status.as_str() {
                    "done" => Color32::from_rgb(34, 197, 94),
                    "failed" => Color32::from_rgb(239, 68, 68),
                    _ => accent,
                };
                egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                    ui.horizontal_wrapped(|ui| {
                        if running {
                            ui.spinner();
                        }
                        paint_subtle_tag(ui, &format!("{} · {}", task.agent.to_uppercase(), task.status), badge_color);
                        if task.elapsed_sec > 0.0 {
                            ui.label(RichText::new(format!("{:.1}s", task.elapsed_sec)).font(Tokens::mono(10.0)).color(t.text_faint));
                        }
                        if !task.output.is_empty() {
                            let cp = ui.add(egui::Button::new(RichText::new(tl!("Copy Output")).size(10.5).color(t.hot_text)).frame(false));
                            if cp.clicked() {
                                ctx.copy_text(task.output.clone());
                                app.ui.status = tl!("Copied output to clipboard.").to_owned();
                            }
                        }
                    });
                    ui.add(egui::Label::new(RichText::new(&task.prompt).font(Tokens::semibold(11.0)).color(t.text)).wrap());
                    if !task.error.is_empty() {
                        ui.add(egui::Label::new(RichText::new(&task.error).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
                    }
                    if !task.output.is_empty() {
                        egui::ScrollArea::vertical().id_salt(("ai-advice-agent-out", &task.task_id)).max_height(160.0).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(&task.output).font(Tokens::mono(10.5)).color(t.text_dim)).wrap());
                        });
                    }
                });
            }
        });
    let left_bar = Rect::from_min_size(frame_resp.response.rect.min, egui::vec2(3.5, frame_resp.response.rect.height()));
    ui.painter().rect_filled(left_bar, 2.0, accent);
}

fn poll_integrations_and_agents(app: &mut FilmcraftApp, ctx: &egui::Context) {
    poll_media_integrations(app, ctx);
    poll_agent_mcp_hub(app, ctx);
    poll_openlist_and_torrents(app, ctx);
}

// ---------------------------------------------------------------------------
// MAJI-42: Magnet Search (`torrent-search` MCP) + OpenList (115 / Quark) Bridge
// ---------------------------------------------------------------------------

fn toggle_torrent_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str, title: &str) {
    if app.ai_advice.torrent_open_card.as_deref() == Some(card_key) {
        app.ai_advice.torrent_open_card = None;
        return;
    }
    app.ai_advice.torrent_open_card = Some(card_key.to_owned());
    if !app.ai_advice.torrent_by_card.contains_key(card_key) && !(query.trim().is_empty() && title.trim().is_empty()) {
        request_torrent_search(app, ctx, card_key, query, title);
    }
}

fn request_torrent_search(app: &mut FilmcraftApp, ctx: &egui::Context, card_key: &str, query: &str, title: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.torrent_error = Some((card_key.to_owned(), tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned()));
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.torrent_loading_card = Some(card_key.to_owned());
    app.ai_advice.torrent_error = None;
    app.ai_advice.torrent_pending = Some((card_key.to_owned(), rx));
    hook(
        "torrent-search".to_owned(),
        json!({ "query": query, "title": title, "limit": 6 }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("results").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<TorrentHit>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_openlist_status(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if app.ai_advice.openlist_status_pending.is_some() {
        return;
    }
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.openlist_last_poll_secs = ctx.input(|i| i.time);
    app.ai_advice.openlist_status_pending = Some(rx);
    hook(
        "openlist-status".to_owned(),
        json!({}),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<OpenListStatus>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_openlist_save_config(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.openlist_error = None;
    app.ai_advice.openlist_config_pending = Some(rx);
    let pass = std::mem::take(&mut app.ai_advice.openlist_pass_input);
    hook(
        "openlist-config".to_owned(),
        json!({
            "url": app.ai_advice.openlist_url_input.trim(),
            "username": app.ai_advice.openlist_user_input.trim(),
            "password": pass,
            "target_path": app.ai_advice.openlist_path_input.trim(),
            "tool": app.ai_advice.openlist_tool_input.trim(),
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| serde_json::from_value::<OpenListStatus>(value).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn start_openlist_auto_ingest(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    (card_key, cat_id): (&str, &str),
    (query, title): (&str, &str),
    (torrent_id, magnet): (&str, &str),
) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.openlist_error = None;
    app.ai_advice.ingest_start_pending = Some((card_key.to_owned(), rx));
    hook(
        "openlist-auto-ingest".to_owned(),
        json!({
            "project_id": project_id,
            "card_key": card_key,
            "category": cat_id,
            "query": query,
            "title": title,
            "torrent_id": torrent_id,
            "magnet": magnet,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let job_val = value.get("job").cloned().unwrap_or(value);
                serde_json::from_value::<SourceIngestJob>(job_val).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn start_batch_openlist_auto_ingest(app: &mut FilmcraftApp, ctx: &egui::Context, cat_id: &str, pending_items: &[(usize, &SourceRecommendation)]) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let entries: Vec<serde_json::Value> = pending_items
        .iter()
        .map(|(idx, item)| {
            let q = if !item.search_query.is_empty() { item.search_query.as_str() } else { item.title.as_str() };
            json!({
                "card_key": format!("{cat_id}:{idx}"),
                "category": cat_id,
                "query": q,
                "title": item.title,
            })
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.ingest_batch_pending = Some(rx);
    app.ai_advice.torrent_open_card = None;
    hook(
        "openlist-auto-ingest-batch".to_owned(),
        json!({ "project_id": project_id, "items": entries }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let arr = value.get("jobs").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<SourceIngestJob>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_openlist_list(app: &mut FilmcraftApp, ctx: &egui::Context, path: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.openlist_error = None;
    app.ai_advice.openlist_list_pending = Some(rx);
    hook(
        "openlist-list".to_owned(),
        json!({ "path": path }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let cur = value.get("path").and_then(serde_json::Value::as_str).unwrap_or("/").to_owned();
                let entries =
                    serde_json::from_value::<Vec<OpenListEntry>>(value.get("entries").cloned().unwrap_or_else(|| json!([]))).map_err(|e| e.to_string())?;
                Ok((cur, entries))
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_openlist_pull(app: &mut FilmcraftApp, ctx: &egui::Context, ol_path: &str, destination: &str) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        return;
    };
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.openlist_error = None;
    app.ai_advice.openlist_pull_pending = Some(rx);
    hook(
        "openlist-pull".to_owned(),
        json!({ "path": ol_path, "destination": destination, "project_id": project_id }),
        Box::new(move |result| {
            let parsed = result.and_then(|value| {
                let job_val = value.get("job").cloned().unwrap_or(value);
                serde_json::from_value::<OpenListPullJob>(job_val).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn draw_openlist_strip(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, cat_id: &str, items: &[SourceRecommendation]) {
    if !app.ai_advice.openlist_initialized {
        app.ai_advice.openlist_initialized = true;
        request_openlist_status(app, ctx);
    }

    let status = app.ai_advice.openlist_status.clone();
    let online = status.as_ref().is_some_and(|s| s.online);
    let authed = status.as_ref().is_some_and(|s| s.authenticated);
    let ready_115 = online && authed && status.as_ref().is_some_and(|s| s.recommended_tool.to_lowercase() != "simplehttp");

    let mut pending_items: Vec<(usize, &SourceRecommendation)> = Vec::new();
    let mut active_count = 0usize;
    let mut imported_count = 0usize;
    for (idx, item) in items.iter().enumerate() {
        let card_key = format!("{cat_id}:{idx}");
        let is_active = app
            .ai_advice
            .ingest_jobs
            .iter()
            .any(|j| j.card_key == card_key && matches!(j.status.as_str(), "queued" | "downloading" | "ingesting" | "proxying" | "analyzing_cues"));
        if is_active {
            active_count += 1;
        } else if !item.imported_virtual_path.is_empty() {
            imported_count += 1;
        } else {
            pending_items.push((idx, item));
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
        let batch_busy = app.ai_advice.ingest_batch_pending.is_some();
        if ready_115 && !pending_items.is_empty() {
            let label = tlf!("Import All ({count})", count = pending_items.len());
            let btn = ui.add_enabled(
                !batch_busy,
                egui::Button::new(RichText::new(&label).font(Tokens::semibold(10.5)).color(if batch_busy { t.text_dim } else { Color32::WHITE }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(0.0, 23.0))
                    .fill(if batch_busy { t.field_bg } else { t.accent })
                    .corner_radius(4.0),
            );
            app.auto.add_response(&format!("aiAdvice.sources.importAll.{cat_id}"), &btn, &label);
            if btn.clicked() {
                start_batch_openlist_auto_ingest(app, ctx, cat_id, &pending_items);
            }
        }

        if active_count > 0 {
            ui.spinner();
            ui.label(
                RichText::new(tlf!("Importing {active} ({done}/{total})", active = active_count, done = imported_count, total = items.len()))
                    .size(10.5)
                    .color(t.text_dim),
            );
        } else if ready_115 {
            paint_subtle_tag(ui, tl!("115 Ready"), Color32::from_rgb(34, 197, 94));
        } else if online {
            paint_subtle_tag(ui, tl!("OpenList Login Needed"), Color32::from_rgb(245, 158, 11));
        } else {
            paint_subtle_tag(ui, tl!("OpenList Offline"), Color32::from_rgb(239, 68, 68));
        }

        let cfg_label = if app.ai_advice.openlist_config_open {
            tl!("Close Settings")
        } else if !authed {
            tl!("Log In")
        } else {
            tl!("Settings")
        };
        let cfg_btn = ui.add(
            egui::Button::new(RichText::new(cfg_label).size(10.0).color(t.text_dim))
                .wrap_mode(egui::TextWrapMode::Extend)
                .fill(t.app_bg)
                .stroke(Stroke::new(1.0, t.separator))
                .corner_radius(4.0),
        );
        app.auto.add_response("aiAdvice.openlist.settings", &cfg_btn, cfg_label);
        if cfg_btn.clicked() {
            app.ai_advice.openlist_config_open = !app.ai_advice.openlist_config_open;
            if app.ai_advice.openlist_config_open
                && let Some(st) = &status
            {
                if app.ai_advice.openlist_url_input.is_empty() {
                    app.ai_advice.openlist_url_input = st.config.url.clone();
                }
                if app.ai_advice.openlist_user_input.is_empty() {
                    app.ai_advice.openlist_user_input = if st.config.username.is_empty() { "admin".to_owned() } else { st.config.username.clone() };
                }
                if app.ai_advice.openlist_path_input.is_empty() {
                    app.ai_advice.openlist_path_input = st.config.target_path.clone();
                }
                if app.ai_advice.openlist_tool_input.is_empty() {
                    app.ai_advice.openlist_tool_input = st.config.tool.clone();
                }
            }
        }

        if authed {
            let browse_label = if app.ai_advice.openlist_browser_open { tl!("Hide Cloud") } else { tl!("Cloud") };
            let browse_btn = ui.add(
                egui::Button::new(RichText::new(browse_label).size(10.0).color(t.text_dim))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(t.app_bg)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.openlist.browse", &browse_btn, browse_label);
            if browse_btn.clicked() {
                app.ai_advice.openlist_browser_open = !app.ai_advice.openlist_browser_open;
                if app.ai_advice.openlist_browser_open {
                    let target = status.as_ref().map(|s| s.config.target_path.clone()).unwrap_or_else(|| "/".to_owned());
                    request_openlist_list(app, ctx, &target);
                }
            }
        }
    });

    if let Some(err) =
        app.ai_advice.openlist_error.clone().or_else(|| status.as_ref().filter(|s| !s.auth_error.is_empty() && !s.authenticated).map(|s| s.auth_error.clone()))
    {
        ui.add(egui::Label::new(RichText::new(err).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
    }

    if app.ai_advice.openlist_config_open {
        draw_openlist_config_drawer(app, ctx, ui, t, status.as_ref());
    }
    if app.ai_advice.openlist_browser_open && authed {
        draw_openlist_browser_drawer(app, ctx, ui, t, status.as_ref());
    }

    if let Some(st) = &status {
        for job in st.pull_jobs.iter().filter(|j| matches!(j.status.as_str(), "queued" | "downloading" | "moving" | "ingesting" | "failed")).take(2) {
            ui.horizontal_wrapped(|ui| {
                if job.status != "failed" {
                    ui.spinner();
                }
                let msg = if job.status == "failed" {
                    format!("{}: {}", job.name, job.error)
                } else {
                    format!("{} · {} ({:.0}%)", job.name, job.stage_label, job.percent)
                };
                let col = if job.status == "failed" { Color32::from_rgb(248, 113, 113) } else { t.text };
                ui.add(egui::Label::new(RichText::new(msg).size(10.5).color(col)).wrap());
            });
        }
    }
}

fn draw_openlist_config_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, status: Option<&OpenListStatus>) {
    egui::Frame::NONE.fill(t.control_surface).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::same(7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
        let w = ui.available_width();
        ui.add(
            egui::TextEdit::singleline(&mut app.ai_advice.openlist_url_input)
                .id(egui::Id::unique("ol-url"))
                .desired_width(w)
                .hint_text("http://127.0.0.1:5244")
                .font(Tokens::mono(10.5)),
        );
        ui.horizontal(|ui| {
            let half = ((w - 6.0) / 2.0).max(60.0);
            ui.add(
                egui::TextEdit::singleline(&mut app.ai_advice.openlist_user_input)
                    .id(egui::Id::unique("ol-user"))
                    .desired_width(half)
                    .hint_text(tl!("Admin username"))
                    .font(Tokens::ui(10.5)),
            );
            ui.add(
                egui::TextEdit::singleline(&mut app.ai_advice.openlist_pass_input)
                    .id(egui::Id::unique("ol-pass"))
                    .password(true)
                    .desired_width(half)
                    .hint_text(tl!("Admin password"))
                    .font(Tokens::ui(10.5)),
            );
        });
        ui.add(
            egui::TextEdit::singleline(&mut app.ai_advice.openlist_path_input)
                .id(egui::Id::unique("ol-path"))
                .desired_width(w)
                .hint_text(tl!("Target cloud folder (e.g. /115/FilmCraft)"))
                .font(Tokens::mono(10.5)),
        );

        if let Some(st) = status {
            if !st.mounts.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(tl!("Mounts:")).size(10.0).color(t.text_faint));
                    for m in &st.mounts {
                        let b = ui.add(egui::Button::new(RichText::new(m).font(Tokens::mono(10.0))).wrap_mode(egui::TextWrapMode::Extend).corner_radius(3.0));
                        if b.clicked() {
                            app.ai_advice.openlist_path_input = m.clone();
                        }
                    }
                });
            }
            if !st.tools.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(tl!("Offline Tool:")).size(10.0).color(t.text_faint));
                    for tool in &st.tools {
                        let active =
                            app.ai_advice.openlist_tool_input == *tool || (app.ai_advice.openlist_tool_input.is_empty() && st.recommended_tool == *tool);
                        let b = ui.add(
                            egui::Button::new(RichText::new(tool).size(10.0).color(if active { Color32::WHITE } else { t.text_dim }))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .fill(if active { t.accent } else { t.app_bg })
                                .corner_radius(3.0),
                        );
                        if b.clicked() {
                            app.ai_advice.openlist_tool_input = tool.clone();
                        }
                    }
                });
            }
        }

        ui.horizontal_wrapped(|ui| {
            let saving = app.ai_advice.openlist_config_pending.is_some();
            let save = ui.add_enabled(
                !saving,
                egui::Button::new(
                    RichText::new(if saving { tl!("Connecting…") } else { tl!("Save & Connect") }).font(Tokens::semibold(10.5)).color(Color32::WHITE),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .fill(if saving { t.field_bg } else { t.accent })
                .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.openlist.save", &save, tl!("Save & Connect"));
            if save.clicked() {
                request_openlist_save_config(app, ctx);
            }
            let admin_url = format!("{}/@manage/storages", app.ai_advice.openlist_url_input.trim().trim_end_matches('/'));
            let open_admin = ui.add(egui::Button::new(RichText::new(tl!("Open OpenList Admin")).size(10.5).color(t.hot_text)).frame(false));
            if open_admin.clicked() {
                let target = if admin_url.starts_with("http") { admin_url } else { "http://127.0.0.1:5244/@manage/storages".to_owned() };
                crate::links::open(app, ctx, &target);
            }
        });
    });
}

fn draw_openlist_browser_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens, status: Option<&OpenListStatus>) {
    egui::Frame::NONE.fill(t.control_surface).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::same(7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
        let cur_path = if app.ai_advice.openlist_browser_path.is_empty() { "/".to_owned() } else { app.ai_advice.openlist_browser_path.clone() };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&cur_path).font(Tokens::mono(10.5)).color(t.text));
            if cur_path != "/" {
                let up = ui.add(egui::Button::new(RichText::new(tl!("Up")).size(10.0)).wrap_mode(egui::TextWrapMode::Extend).corner_radius(3.0));
                if up.clicked() {
                    let parent = cur_path.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/");
                    request_openlist_list(app, ctx, parent);
                }
            }
            let ref_btn = ui.add(egui::Button::new(RichText::new(tl!("Refresh")).size(10.0)).wrap_mode(egui::TextWrapMode::Extend).corner_radius(3.0));
            if ref_btn.clicked() {
                request_openlist_list(app, ctx, &cur_path);
                request_openlist_status(app, ctx);
            }
        });

        if let Some(st) = status
            && !st.offline_tasks.is_empty()
        {
            ui.label(RichText::new(tl!("Recent OpenList Offline Tasks:")).font(Tokens::semibold(10.0)).color(t.text_dim));
            for tk in st.offline_tasks.iter().take(4) {
                let line = format!("[{} {:.0}%] {}", tk.state, tk.progress, tk.name);
                ui.add(egui::Label::new(RichText::new(line).size(10.0).color(t.text_dim)).wrap());
            }
        }

        if app.ai_advice.openlist_list_pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(tl!("Loading OpenList folder…")).size(10.5).color(t.text_dim));
            });
            return;
        }
        let entries = app.ai_advice.openlist_files.clone();
        if entries.is_empty() {
            ui.label(RichText::new(tl!("No video files or subfolders in this OpenList folder yet.")).size(10.5).color(t.text_dim));
            return;
        }
        for entry in entries.iter().take(20) {
            if entry.is_dir {
                let b = ui.add(egui::Button::new(RichText::new(format!("📁 {}", entry.name)).size(10.5).color(t.hot_text)).frame(false));
                if b.clicked() {
                    request_openlist_list(app, ctx, &entry.path);
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::Label::new(RichText::new(format!("🎬 {} ({:.0} MB)", entry.name, entry.size_mb)).size(10.5).color(t.text)).wrap());
                    let lib_btn = ui.add(
                        egui::Button::new(RichText::new(tl!("Pull to FilmLibrary")).font(Tokens::semibold(10.0)).color(Color32::WHITE))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .fill(Color32::from_rgb(16, 185, 129))
                            .corner_radius(3.0),
                    );
                    if lib_btn.clicked() {
                        request_openlist_pull(app, ctx, &entry.path, "library");
                    }
                    let proj_btn = ui.add(
                        egui::Button::new(RichText::new(tl!("Pull to Project")).size(10.0).color(t.text))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .fill(t.app_bg)
                            .stroke(Stroke::new(1.0, t.field_border))
                            .corner_radius(3.0),
                    );
                    if proj_btn.clicked() {
                        request_openlist_pull(app, ctx, &entry.path, "project");
                    }
                });
            }
        }
    });
}

fn draw_card_torrent_drawer(
    app: &mut FilmcraftApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    t: &Tokens,
    (card_key, cat_id): (&str, &str),
    item: &SourceRecommendation,
) {
    let loading = app.ai_advice.torrent_loading_card.as_deref() == Some(card_key);
    let err = app.ai_advice.torrent_error.as_ref().filter(|(ck, _)| ck == card_key).map(|(_, e)| e.clone());
    let hits = app.ai_advice.torrent_by_card.get(card_key).cloned().unwrap_or_default();

    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.field_border)).corner_radius(6.0).inner_margin(egui::Margin::symmetric(8, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);

        if loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(tl!("Finding 1080p sources…")).size(11.0).color(t.text_dim));
            });
        } else if let Some(msg) = err {
            ui.add(egui::Label::new(RichText::new(msg).size(10.5).color(Color32::from_rgb(248, 113, 113))).wrap());
        } else if hits.is_empty() {
            ui.label(RichText::new(tl!("No matches found. Paste a magnet link below to import.")).size(10.5).color(t.text_dim));
        } else {
            for (ti, hit) in hits.iter().take(4).enumerate() {
                egui::Frame::NONE
                    .fill(t.control_surface)
                    .stroke(Stroke::new(1.0, t.separator))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(7, 5))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                        ui.add(egui::Label::new(RichText::new(&hit.filename).font(Tokens::semibold(10.5)).color(t.text)).wrap());
                        ui.horizontal_wrapped(|ui| {
                            if !hit.size.is_empty() {
                                ui.label(RichText::new(&hit.size).font(Tokens::mono(10.0)).color(t.text_faint));
                            }
                            let imp_btn = ui.add(
                                egui::Button::new(RichText::new(tl!("One-Click Import")).font(Tokens::semibold(10.0)).color(Color32::WHITE))
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .min_size(egui::vec2(0.0, 21.0))
                                    .fill(t.accent)
                                    .corner_radius(4.0),
                            );
                            app.auto.add_response(&format!("aiAdvice.src.{card_key}.tor.{ti}.import"), &imp_btn, tl!("One-Click Import"));
                            if imp_btn.clicked() {
                                app.ai_advice.torrent_open_card = None;
                                start_openlist_auto_ingest(app, ctx, (card_key, cat_id), ("", &hit.filename), (&hit.id, ""));
                            }
                        });
                    });
            }
        }

        ui.horizontal(|ui| {
            let edit_w = (ui.available_width() - 68.0).max(80.0);
            ui.add(
                egui::TextEdit::singleline(&mut app.ai_advice.manual_magnet_input)
                    .id(egui::Id::unique(("ai-advice-manual-magnet", card_key)))
                    .desired_width(edit_w)
                    .hint_text(tl!("Or paste magnet:?xt=…"))
                    .font(Tokens::mono(10.0)),
            );
            let mag = app.ai_advice.manual_magnet_input.trim().to_owned();
            let can_go = mag.starts_with("magnet:?") || mag.starts_with("http://") || mag.starts_with("https://");
            let go = ui.add_enabled(
                can_go,
                egui::Button::new(RichText::new(tl!("Import")).size(10.5).color(if can_go { Color32::WHITE } else { t.text_dim }))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(58.0, 22.0))
                    .fill(if can_go { t.accent } else { t.field_bg })
                    .corner_radius(4.0),
            );
            if go.clicked() {
                app.ai_advice.manual_magnet_input.clear();
                app.ai_advice.torrent_open_card = None;
                start_openlist_auto_ingest(app, ctx, (card_key, cat_id), ("", &item.title), ("", &mag));
            }
        });
    });
}

fn poll_openlist_and_torrents(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some((card_key, rx)) = app.ai_advice.torrent_pending.take() {
        match rx.try_recv() {
            Ok(Ok(hits)) => {
                app.ai_advice.torrent_loading_card = None;
                app.ai_advice.torrent_error = None;
                app.ai_advice.torrent_by_card.insert(card_key, hits);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.torrent_loading_card = None;
                app.ai_advice.torrent_error = Some((card_key, error));
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.torrent_loading_card = None;
                app.ai_advice.torrent_error = Some((card_key, tl!("Magnet search stopped unexpectedly.").to_owned()));
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.torrent_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.openlist_status_pending.take() {
        match rx.try_recv() {
            Ok(Ok(status)) => {
                for job in &status.pull_jobs {
                    if job.status == "done"
                        && job.destination == "project"
                        && !job.virtual_path.is_empty()
                        && !app.ai_advice.openlist_imported_pull_ids.contains(&job.job_id)
                    {
                        app.ai_advice.openlist_imported_pull_ids.insert(job.job_id.clone());
                        if find_project_item_by_path(&app.session, &job.virtual_path).is_none() {
                            app.ai_advice.pending_project_imports.push_back(PendingProjectImport {
                                card_key: format!("ol:{}", job.job_id),
                                req: crate::hooks::ServerMediaImport {
                                    virtual_path: job.virtual_path.clone(),
                                    file_url: job.file_url.clone(),
                                    bytes: job.bytes,
                                    proxy_path: (!job.proxy_path.is_empty()).then(|| job.proxy_path.clone()),
                                    proxy_url: (!job.proxy_url.is_empty()).then(|| job.proxy_url.clone()),
                                    proxy_bytes: job.proxy_bytes,
                                    bin_path: bin_path_for_category("openlist"),
                                },
                                post_action: PostImportAction::None,
                            });
                        }
                    } else if job.status == "done" && job.destination == "library" && !app.ai_advice.openlist_imported_pull_ids.contains(&job.job_id) {
                        app.ai_advice.openlist_imported_pull_ids.insert(job.job_id.clone());
                        app.ui.status = tlf!("Pulled video from OpenList into FilmLibrary: {name}", name = job.name);
                    }
                }
                app.ai_advice.openlist_status = Some(status);
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.openlist_status_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
    }

    if let Some(rx) = app.ai_advice.openlist_config_pending.take() {
        match rx.try_recv() {
            Ok(Ok(status)) => {
                let ok = status.authenticated;
                let target = status.config.target_path.clone();
                app.ai_advice.openlist_status = Some(status);
                if ok {
                    app.ai_advice.openlist_config_open = false;
                    app.ui.status = tl!("Connected to local OpenList.").to_owned();
                    if app.ai_advice.openlist_browser_open {
                        request_openlist_list(app, ctx, &target);
                    }
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.openlist_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.openlist_config_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.openlist_list_pending.take() {
        match rx.try_recv() {
            Ok(Ok((path, entries))) => {
                app.ai_advice.openlist_browser_path = path;
                app.ai_advice.openlist_files = entries;
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.openlist_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.openlist_list_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.openlist_pull_pending.take() {
        match rx.try_recv() {
            Ok(Ok(job)) => {
                app.ui.status = tlf!("Started pulling {name} from OpenList…", name = job.name);
                request_openlist_status(app, ctx);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.openlist_error = Some(error.clone());
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.openlist_pull_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    let has_active_pull = app
        .ai_advice
        .openlist_status
        .as_ref()
        .is_some_and(|s| s.pull_jobs.iter().any(|j| matches!(j.status.as_str(), "queued" | "downloading" | "moving" | "ingesting")));
    if has_active_pull && app.ai_advice.openlist_status_pending.is_none() {
        let now = ctx.input(|i| i.time);
        if now - app.ai_advice.openlist_last_poll_secs >= 1.2 {
            request_openlist_status(app, ctx);
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(350));
        }
    }
}

fn poll_media_integrations(app: &mut FilmcraftApp, ctx: &egui::Context) {
    // 1. Internet Archive candidate search
    if let Some((card_key, rx)) = app.ai_advice.ia_pending.take() {
        match rx.try_recv() {
            Ok(Ok(list)) => {
                app.ai_advice.ia_loading_card = None;
                app.ai_advice.ia_error = None;
                app.ai_advice.ia_by_card.insert(card_key, list);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.ia_loading_card = None;
                app.ai_advice.ia_error = Some((card_key, error));
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.ia_loading_card = None;
                app.ai_advice.ia_error = Some((card_key, tl!("Internet Archive search stopped unexpectedly.").to_owned()));
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.ia_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    // 2. Storyblocks Watch-Folder poll + auto-import into project bin
    if let Some(rx) = app.ai_advice.watch_pending.take() {
        match rx.try_recv() {
            Ok(Ok(status)) => {
                for item in &status.items {
                    if !item.watch_id.is_empty() && !item.virtual_path.is_empty() && !app.ai_advice.watch_imported_ids.contains(&item.watch_id) {
                        app.ai_advice.watch_imported_ids.insert(item.watch_id.clone());
                        if find_project_item_by_path(&app.session, &item.virtual_path).is_none() {
                            app.ai_advice.pending_project_imports.push_back(PendingProjectImport {
                                card_key: format!("watch:{}", item.watch_id),
                                req: crate::hooks::ServerMediaImport {
                                    virtual_path: item.virtual_path.clone(),
                                    file_url: item.file_url.clone(),
                                    bytes: item.bytes,
                                    proxy_path: (!item.proxy_path.is_empty()).then(|| item.proxy_path.clone()),
                                    proxy_url: (!item.proxy_url.is_empty()).then(|| item.proxy_url.clone()),
                                    proxy_bytes: item.proxy_bytes,
                                    bin_path: bin_path_for_category("broll_videos"),
                                },
                                post_action: PostImportAction::None,
                            });
                            app.ui.status = tlf!("Auto-ingested B-Roll from Downloads: {name}", name = item.name);
                        }
                    }
                }
                app.ai_advice.watch_status = Some(status);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.watch_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
    }
    if app.ai_advice.watch_status.as_ref().is_some_and(|s| s.enabled) && app.ai_advice.watch_pending.is_none() {
        let now = ctx.input(|i| i.time);
        if now - app.ai_advice.watch_last_poll_secs >= 2.0 {
            request_watch_folder(app, ctx, "status");
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }

    // 3. Local FilmLibrary inline shot search
    if let Some((card_key, rx)) = app.ai_advice.lib_search_pending.take() {
        match rx.try_recv() {
            Ok(Ok(shots)) => {
                app.ai_advice.lib_loading_card = None;
                app.ai_advice.lib_search_error = None;
                app.ai_advice.lib_shots_by_card.insert(card_key, shots);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.lib_loading_card = None;
                app.ai_advice.lib_search_error = Some((card_key, error));
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.lib_loading_card = None;
                app.ai_advice.lib_search_error = Some((card_key, tl!("FilmLibrary shot search stopped unexpectedly.").to_owned()));
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.lib_search_pending = Some((card_key, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    // 4. Local FilmLibrary 0.5s shot ingest -> Media Bin & optional V2 placement
    if let Some((shot_id, place_on_v2, target_tick, rx)) = app.ai_advice.lib_shot_ingest_pending.take() {
        match rx.try_recv() {
            Ok(Ok(res)) => {
                app.ai_advice.lib_shot_ingest_busy = None;
                if let Some(existing_id) = find_project_item_by_path(&app.session, &res.virtual_path) {
                    if place_on_v2 {
                        match place_item_on_v2(&mut app.session, existing_id, target_tick) {
                            Ok(at) => {
                                app.session.set_playhead(at);
                                app.ui.status = tl!("Placed shot on V2 track (video-only, Ctrl+Z to undo).").to_owned();
                            }
                            Err(e) => app.ui.status = e,
                        }
                    } else {
                        app.ui.status = tl!("Shot is already in project Media Bin (AI Assets).").to_owned();
                    }
                } else {
                    app.ai_advice.pending_project_imports.push_back(PendingProjectImport {
                        card_key: format!("fl:{shot_id}"),
                        req: crate::hooks::ServerMediaImport {
                            virtual_path: res.virtual_path,
                            file_url: res.file_url,
                            bytes: res.bytes,
                            proxy_path: (!res.proxy_path.is_empty()).then_some(res.proxy_path),
                            proxy_url: (!res.proxy_url.is_empty()).then_some(res.proxy_url),
                            proxy_bytes: res.proxy_bytes,
                            bin_path: bin_path_for_category("film_library"),
                        },
                        post_action: if place_on_v2 { PostImportAction::PlaceOnV2(target_tick) } else { PostImportAction::None },
                    });
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.lib_shot_ingest_busy = None;
                app.ui.status = error;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.lib_shot_ingest_busy = None;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.lib_shot_ingest_pending = Some((shot_id, place_on_v2, target_tick, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    // 5. Direct MCP Client polling
}

fn poll_agent_mcp_hub(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some(rx) = app.ai_advice.mcp_servers_pending.take() {
        match rx.try_recv() {
            Ok(Ok((servers, found))) => {
                app.ai_advice.mcp_servers = servers;
                app.ai_advice.mcp_config_found = found;
                if app.ai_advice.mcp_selected_server.is_empty()
                    && let Some(first) = app.ai_advice.mcp_servers.iter().find(|s| s.name.contains("torrent")).or_else(|| app.ai_advice.mcp_servers.first())
                {
                    let name = first.name.clone();
                    app.ai_advice.mcp_selected_server = name.clone();
                    request_mcp_tools(app, ctx, &name);
                }
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.mcp_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.mcp_servers_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((srv, rx)) = app.ai_advice.mcp_tools_pending.take() {
        match rx.try_recv() {
            Ok(Ok(tools)) => {
                app.ai_advice.mcp_tools_loading = None;
                if app.ai_advice.mcp_selected_server == srv
                    && app.ai_advice.mcp_selected_tool.is_empty()
                    && let Some(first) = tools.first()
                {
                    app.ai_advice.mcp_selected_tool = first.name.clone();
                }
                app.ai_advice.mcp_tools_by_server.insert(srv, tools);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.mcp_tools_loading = None;
                app.ai_advice.mcp_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.mcp_tools_loading = None;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.mcp_tools_pending = Some((srv, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.mcp_call_pending.take() {
        match rx.try_recv() {
            Ok(Ok(res)) => {
                app.ai_advice.mcp_last_result = Some(res);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.mcp_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.mcp_error = Some(tl!("MCP tool call stopped unexpectedly.").to_owned());
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.mcp_call_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    // 6. Non-blocking AGY / Codex task dispatcher polling
    if let Some(rx) = app.ai_advice.agent_dispatch_pending.take() {
        match rx.try_recv() {
            Ok(Ok(task)) => {
                app.ai_advice.agent_tasks.retain(|t| t.task_id != task.task_id);
                app.ai_advice.agent_tasks.insert(0, task);
                request_agent_tasks(app, ctx);
                ctx.request_repaint();
            }
            Ok(Err(error)) => {
                app.ai_advice.agent_error = Some(error);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                app.ai_advice.agent_error = Some(tl!("Agent dispatch stopped unexpectedly.").to_owned());
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.agent_dispatch_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some(rx) = app.ai_advice.agent_poll_pending.take() {
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                app.ai_advice.agent_available = resp.available_agents;
                app.ai_advice.agent_tasks = resp.tasks;
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {
                app.ai_advice.agent_poll_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
    }

    let has_active_agent = app.ai_advice.agent_tasks.iter().any(|t| matches!(t.status.as_str(), "queued" | "running"));
    if has_active_agent && app.ai_advice.agent_poll_pending.is_none() {
        let now = ctx.input(|i| i.time);
        if now - app.ai_advice.agent_last_poll_secs >= 1.2 {
            request_agent_tasks(app, ctx);
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(350));
        }
    }
}

/// Request a fresh or appended whole-project recommendation list in the background.
pub fn request_whole_project_source_plan(app: &mut FilmcraftApp, ctx: &egui::Context, append: bool) {
    request_whole_project_source_plan_focused(app, ctx, append, None);
}

fn request_whole_project_source_plan_focused(app: &mut FilmcraftApp, ctx: &egui::Context, append: bool, focus_category: Option<&str>) {
    let Some(seq_end) = active_sequence_end_tick(&app.session) else {
        app.ai_advice.source_error = Some(tl!("Open a sequence with media or captions first.").to_owned());
        return;
    };

    let title = active_title(app);
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let mode = if append && app.ai_advice.source_plan.is_some() { "append" } else { "fresh" };
    let focus = focus_category.unwrap_or("");
    let cached_srt = app.ai_advice.source_plan.as_ref().map(|p| p.transcribed_srt.trim()).filter(|s| !s.is_empty()).map(str::to_owned);

    // Priority 1: full-sequence captions or transcript.
    let (mut payload, transcribing) = if let Some((srt, is_srt)) = extract_range_srt(&app.session, Tick::ZERO, seq_end) {
        (json!({ "title": title, "project_id": project_id, "mode": mode, "text": srt, "is_srt": is_srt }), false)
    } else if let Some(srt) = cached_srt {
        // Priority 2: reuse cached project transcription for instant append / re-analysis.
        (json!({ "title": title, "project_id": project_id, "mode": mode, "text": srt, "is_srt": true }), false)
    } else if !app.ai_advice.input_text.trim().is_empty() && app.ai_advice.doc.as_ref().is_some_and(|d| d.total_duration_ms as f64 >= seq_end.seconds() * 800.0)
    {
        (json!({ "title": title, "project_id": project_id, "mode": mode, "text": app.ai_advice.input_text, "is_srt": app.ai_advice.input_is_srt }), false)
    } else {
        // Priority 3: send whole-sequence server clip timestamps for automatic GPU transcription.
        let server_segments: Vec<RangeSegment> =
            collect_range_segments(&app.session, Tick::ZERO, seq_end).into_iter().filter(|s| !s.file_id.is_empty()).collect();
        if !server_segments.is_empty() {
            (
                json!({
                    "title": title,
                    "project_id": project_id,
                    "mode": mode,
                    "range_start_ms": 0,
                    "range_end_ms": tick_to_ms(seq_end),
                    "segments": server_segments,
                }),
                true,
            )
        } else if !app.ai_advice.input_text.trim().is_empty() {
            (json!({ "title": title, "project_id": project_id, "mode": mode, "text": app.ai_advice.input_text, "is_srt": app.ai_advice.input_is_srt }), false)
        } else {
            app.ai_advice.source_error = Some(tl!("No captions or server media found in this sequence.").to_owned());
            return;
        }
    };
    if !focus.is_empty()
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("focus_category".to_owned(), json!(focus));
    }

    app.ai_advice.source_error = None;
    app.ai_advice.source_transcribing = transcribing;
    app.ai_advice.source_appending = mode == "append";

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

// ---------------------------------------------------------------------------
// MAJI-47: AI Smart Rough-Cut, 1-Click Title Card Graphic, and A2 SFX Helper
// ---------------------------------------------------------------------------

fn suggest_title_card_copy(s: &SentenceAdvice) -> String {
    if !s.highlight_keywords.is_empty() {
        return s.highlight_keywords.iter().take(3).cloned().collect::<Vec<_>>().join(" · ");
    }
    let clean = s.editor_action.trim();
    if !clean.is_empty() {
        return clean.chars().take(24).collect();
    }
    let text = s.text.trim();
    if !text.is_empty() {
        return text.chars().take(24).collect();
    }
    tl!("Key Point").to_owned()
}

fn choose_sfx_preset(s: &SentenceAdvice) -> &'static str {
    let hint = format!("{} {}", s.sfx_cue, s.primary_technique).to_lowercase();
    if hint.contains("pop") || hint.contains("弹") || hint.contains("叮") || hint.contains("keyword") {
        "pop"
    } else if hint.contains("chime") || hint.contains("bell") || hint.contains("金句") || hint.contains("card") {
        "chime"
    } else if hint.contains("rise") || hint.contains("swell") || hint.contains("紧张") {
        "riser"
    } else {
        "whoosh"
    }
}

/// Ripple-extract a set of `[start, end)` bad intervals (silences / filler words) right-to-left
/// inside ONE single `Ctrl+Z` undoable edit group using only registered commands
/// (`markers.markIn`, `markers.markOut`, `sequence.extract`), restoring previous In/Out marks.
pub fn apply_rough_cut_intervals(session: &mut filmcraft_engine::Session, intervals: &[(Tick, Tick)]) -> Result<usize, String> {
    let mut valid: Vec<(Tick, Tick)> = intervals.iter().copied().filter(|(s, e)| *e > *s).collect();
    if valid.is_empty() {
        return Err(tl!("No valid rough-cut intervals selected.").to_owned());
    }
    valid.sort_by_key(|(s, e)| (*s, *e));
    let mut merged: Vec<(Tick, Tick)> = Vec::with_capacity(valid.len());
    for (s, e) in valid {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    let prev_marks = session.active_sequence().map(|q| (q.mark_in, q.mark_out)).ok_or_else(|| tl!("No active sequence.").to_owned())?;
    let count = merged.len();
    session
        .edit_group("Apply AI Rough Cut", |s| {
            for (start, end) in merged.into_iter().rev() {
                s.execute("markers.markIn", json!({"time": start.0}))?;
                s.execute("markers.markOut", json!({"time": end.0}))?;
                s.execute("sequence.extract", json!({}))?;
            }
            if let Some(mi) = prev_marks.0 {
                let _ = s.execute("markers.markIn", json!({"time": mi.0}));
            }
            if let Some(mo) = prev_marks.1 {
                let _ = s.execute("markers.markOut", json!({"time": mo.0}));
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    Ok(count)
}

/// Insert a styled Chinese emphasis title graphic clip spanning `[start_tick, end_tick)` on an upper
/// video track (V3 if present, else top video track) using `graphics.newText` in one undo group.
pub fn apply_title_card_clip(session: &mut filmcraft_engine::Session, text: &str, start_tick: Tick, end_tick: Tick) -> Result<u64, String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Err(tl!("Title card text cannot be empty.").to_owned());
    }
    let (w, h, track_idx) = {
        let seq = session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
        let idx = seq.video_tracks.len().saturating_sub(1).min(2);
        (seq.settings.width as f64, seq.settings.height as f64, idx)
    };
    let dur_secs = if end_tick > start_tick { (end_tick - start_tick).seconds().clamp(1.2, 8.0) } else { 3.0 };
    let mut created_id = 0u64;
    session
        .edit_group("Add AI Title Card", |s| {
            let res = s.execute(
                "graphics.newText",
                json!({
                    "text": clean,
                    "newClip": true,
                    "position": [w * 0.12, h * 0.74],
                    "box": [w * 0.76, h * 0.18],
                    "size": (h * 0.062).clamp(44.0, 96.0),
                    "seconds": dur_secs,
                    "track": track_idx,
                    "time": start_tick.0,
                }),
            )?;
            created_id = res.get("clip").and_then(serde_json::Value::as_u64).unwrap_or(0);
            if created_id > 0 {
                let _ = s.execute(
                    "graphics.set",
                    json!({
                        "clip": created_id,
                        "layer": 0,
                        "props": {
                            "fill": "#ffffff",
                            "stroke_enabled": true,
                            "stroke": "#0f172a",
                            "stroke_width": 6.0,
                            "background_enabled": true,
                            "background": "#0f172acc",
                            "align": "center",
                        }
                    }),
                );
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    Ok(created_id)
}

/// Place an audio SFX project item onto `A2` (creating a new audio track if fewer than 2 exist)
/// as audio-only (`video: false, audio: true`) at `target_tick`.
pub fn place_audio_sfx_on_a2(session: &mut filmcraft_engine::Session, item_id: ItemId, target_tick: Tick) -> Result<Tick, String> {
    let (track_arg, at) = {
        let seq = session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
        let track = if seq.audio_tracks.len() >= 2 { json!(seq.audio_tracks[1].id.0) } else { json!("new") };
        (track, target_tick.max(Tick::ZERO))
    };
    session
        .execute(
            "timeline.place",
            json!({
                "item": item_id.0,
                "audioTrack": track_arg,
                "time": at.0,
                "video": false,
                "audio": true,
            }),
        )
        .map_err(|e| e.to_string())?;
    Ok(at)
}

fn request_rough_cut_scan(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.rough_cut_error = Some(tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned());
        return;
    };
    let (start, end) = if let Some(r) = RangeAnchor::current(app) {
        (r.start, r.end)
    } else if let Some(seq) = app.session.active_sequence() {
        let max_end = seq
            .audio_tracks
            .iter()
            .flat_map(|t| t.items.iter())
            .chain(seq.video_tracks.iter().flat_map(|t| t.items.iter()))
            .map(|it| it.end())
            .max()
            .unwrap_or(Tick::ZERO);
        (Tick::ZERO, max_end)
    } else {
        app.ai_advice.rough_cut_error = Some(tl!("No active sequence.").to_owned());
        return;
    };
    if end <= start {
        app.ai_advice.rough_cut_error = Some(tl!("Place dialogue clips on the timeline before scanning for rough-cut pauses.").to_owned());
        return;
    }
    let segs = collect_range_segments(&app.session, start, end);
    let srt = extract_range_srt(&app.session, start, end).map(|(s, _)| s).unwrap_or_default();
    if segs.is_empty() && srt.trim().is_empty() {
        app.ai_advice.rough_cut_error = Some(tl!("No server audio segments or captions found in the active timeline range.").to_owned());
        return;
    }
    let seg_json: Vec<serde_json::Value> = segs
        .iter()
        .map(|s| {
            json!({
                "file_id": s.file_id,
                "source_in_sec": s.source_in_sec,
                "duration_sec": s.duration_sec,
                "timeline_start_sec": start.seconds() + s.timeline_offset_sec,
            })
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.rough_cut_open = true;
    app.ai_advice.rough_cut_error = None;
    app.ai_advice.rough_cut_pending = Some(rx);
    hook(
        "rough-cut-plan".to_owned(),
        json!({ "segments": seg_json, "srt": srt, "min_silence_sec": 0.75, "pad_sec": 0.12 }),
        Box::new(move |result| {
            let parsed = result.and_then(|val| {
                let arr = val.get("cut_regions").cloned().unwrap_or_else(|| json!([]));
                serde_json::from_value::<Vec<RoughCutRegion>>(arr).map_err(|e| e.to_string())
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn request_sfx_on_a2(app: &mut FilmcraftApp, ctx: &egui::Context, preset: &str, target_tick: Tick) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ui.status = tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned();
        return;
    };
    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.sfx_pending = Some((target_tick, rx));
    hook(
        "sfx-generate".to_owned(),
        json!({ "preset": preset }),
        Box::new(move |result| {
            let parsed = result.and_then(|val| {
                let virtual_path = val.get("virtual_path").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                let file_url = val.get("file_url").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                let bytes = val.get("bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);
                if virtual_path.is_empty() || file_url.is_empty() {
                    return Err("Invalid SFX response".to_owned());
                }
                Ok(crate::hooks::ServerMediaImport {
                    virtual_path,
                    file_url,
                    bytes,
                    proxy_path: None,
                    proxy_url: None,
                    proxy_bytes: 0,
                    bin_path: vec![tl!("AI Assets").to_owned(), tl!("SFX").to_owned()],
                })
            });
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn poll_rough_cut_and_sfx(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some(rx) = app.ai_advice.rough_cut_pending.take() {
        match rx.try_recv() {
            Ok(Ok(regions)) => {
                let count = regions.len();
                let saved: f64 = regions.iter().map(|r| r.duration_sec).sum();
                app.ai_advice.rough_cut_regions = regions;
                app.ai_advice.rough_cut_error = None;
                app.ui.status = tlf!("Found {count} rough-cut intervals ({secs}s removable).", count = count, secs = format!("{saved:.1}"));
                ctx.request_repaint();
            }
            Ok(Err(err)) => {
                app.ai_advice.rough_cut_error = Some(err.clone());
                app.ui.status = err;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.rough_cut_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((target_tick, rx)) = app.ai_advice.sfx_pending.take() {
        match rx.try_recv() {
            Ok(Ok(req)) => {
                if let Some(id) = find_project_item_by_path(&app.session, &req.virtual_path) {
                    match place_audio_sfx_on_a2(&mut app.session, id, target_tick) {
                        Ok(at) => {
                            app.session.set_playhead(at);
                            app.ui.status = tl!("Placed SFX clip on A2 track (Ctrl+Z to undo).").to_owned();
                        }
                        Err(e) => app.ui.status = e,
                    }
                } else {
                    trigger_project_media_import(app, ctx, "sfx", req, PostImportAction::PlaceAudioOnA2(target_tick));
                }
                ctx.request_repaint();
            }
            Ok(Err(err)) => {
                app.ui.status = err;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.sfx_pending = Some((target_tick, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }
}

fn draw_rough_cut_drawer(app: &mut FilmcraftApp, ctx: &egui::Context, ui: &mut egui::Ui, t: &Tokens) {
    let busy = app.ai_advice.rough_cut_pending.is_some();
    let count = app.ai_advice.rough_cut_regions.len();
    let open = app.ai_advice.rough_cut_open;
    egui::Frame::NONE.fill(t.app_bg).stroke(Stroke::new(1.0, t.separator)).corner_radius(5.0).inner_margin(egui::Margin::symmetric(8, 5)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let arrow = if open { "-" } else { "+" };
            let header_lbl = if count > 0 {
                tlf!("{arrow} Smart Rough-Cut ({count})", arrow = arrow, count = count)
            } else {
                tlf!("{arrow} Smart Rough-Cut (Pauses / Fillers)", arrow = arrow)
            };
            let toggle = ui.add(egui::Button::new(RichText::new(&header_lbl).font(Tokens::semibold(11.0)).color(t.text)).frame(false));
            app.auto.add_response("aiAdvice.roughCut.toggle", &toggle, &header_lbl);
            if toggle.clicked() {
                app.ai_advice.rough_cut_open = !app.ai_advice.rough_cut_open;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let scan_lbl = if busy { tl!("Scanning…") } else { tl!("Scan Pauses") };
                let scan = ui.add_enabled(
                    !busy,
                    egui::Button::new(RichText::new(scan_lbl).font(Tokens::semibold(10.5)).color(t.text))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .fill(t.panel_bg)
                        .stroke(Stroke::new(1.0, t.field_border))
                        .corner_radius(4.0),
                );
                app.auto.add_response("aiAdvice.roughCut.scan", &scan, scan_lbl);
                if scan.clicked() {
                    request_rough_cut_scan(app, ctx);
                }
            });
        });

        if !app.ai_advice.rough_cut_open {
            return;
        }
        if let Some(err) = app.ai_advice.rough_cut_error.clone() {
            ui.label(RichText::new(err).size(10.5).color(Color32::from_rgb(239, 68, 68)));
        }
        if app.ai_advice.rough_cut_regions.is_empty() {
            if !busy {
                ui.label(RichText::new(tl!("Click Scan Pauses to detect long breath gaps and filler words.")).size(10.5).color(t.text_dim));
            }
            return;
        }
        let enabled_count = app.ai_advice.rough_cut_regions.iter().filter(|r| r.enabled).count();
        let saved_sec: f64 = app.ai_advice.rough_cut_regions.iter().filter(|r| r.enabled).map(|r| r.duration_sec).sum();
        ui.horizontal(|ui| {
            let apply_lbl = tlf!("Apply Rough-Cut ({count} · -{secs}s)", count = enabled_count, secs = format!("{saved_sec:.1}"));
            let apply = ui.add_enabled(
                enabled_count > 0,
                egui::Button::new(RichText::new(&apply_lbl).font(Tokens::semibold(10.5)).color(Color32::WHITE))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(Color32::from_rgb(220, 38, 38))
                    .corner_radius(4.0),
            );
            app.auto.add_response("aiAdvice.roughCut.apply", &apply, &apply_lbl);
            if apply.clicked() {
                let intervals: Vec<(Tick, Tick)> = app
                    .ai_advice
                    .rough_cut_regions
                    .iter()
                    .filter(|r| r.enabled)
                    .map(|r| (Tick::from_seconds_f64(r.start_sec), Tick::from_seconds_f64(r.end_sec)))
                    .collect();
                match apply_rough_cut_intervals(&mut app.session, &intervals) {
                    Ok(removed) => {
                        app.ai_advice.rough_cut_regions.clear();
                        app.ui.status = tlf!("Removed {count} pause/filler regions (Ctrl+Z to undo).", count = removed);
                    }
                    Err(e) => app.ui.status = e,
                }
            }
        });

        egui::ScrollArea::vertical().id_salt("ai-advice-rough-cut-list").max_height(130.0).show(ui, |ui| {
            let mut seek_to: Option<Tick> = None;
            for region in &mut app.ai_advice.rough_cut_regions {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut region.enabled, "");
                    let tc_btn = ui.add(
                        egui::Button::new(RichText::new(&region.timecode).font(Tokens::mono(10.0)).color(t.accent))
                            .fill(t.panel_bg)
                            .stroke(Stroke::new(1.0, t.separator))
                            .corner_radius(3.0),
                    );
                    if tc_btn.clicked() {
                        seek_to = Some(Tick::from_seconds_f64(region.start_sec));
                    }
                    ui.label(RichText::new(&region.label).size(10.5).color(t.text_dim));
                });
            }
            if let Some(tk) = seek_to {
                app.session.set_playhead(tk);
            }
        });
    });
}

// ---------------------------------------------------------------------------
// MAJI-52: One-Click I/O Auto-Populate Visuals (V2)
// ---------------------------------------------------------------------------

/// Atomically place a batch of video-only B-roll slices onto track `V2` (creating `V2` once if
/// absent) inside a single `Ctrl+Z` undoable edit group.
pub fn apply_auto_broll_batch(session: &mut filmcraft_engine::Session, specs: &[AutoBrollPlacementSpec]) -> Result<usize, String> {
    if specs.is_empty() {
        return Err(tl!("No matched shots available to place on V2.").to_owned());
    }
    session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
    let mut placed = 0usize;
    session
        .edit_group("Auto-Populate B-Roll on V2", |s| {
            for spec in specs {
                let track_arg = {
                    let seq = s.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?;
                    if seq.video_tracks.len() >= 2 { json!(seq.video_tracks[1].id.0) } else { json!("new") }
                };
                let mut params = json!({
                    "item": spec.item_id.0,
                    "track": track_arg,
                    "time": spec.timeline_start.max(Tick::ZERO).0,
                    "video": true,
                    "audio": false,
                });
                if let Some(obj) = params.as_object_mut() {
                    if spec.source_in > Tick::ZERO {
                        obj.insert("sourceIn".into(), json!(spec.source_in.0));
                    }
                    if spec.duration > Tick::ZERO {
                        obj.insert("duration".into(), json!(spec.duration.0));
                    }
                }
                s.execute("timeline.place", params)?;
                placed += 1;
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    Ok(placed)
}

fn request_auto_broll_for_io(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.auto_broll_error = Some(tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned());
        return;
    };
    let (start, end) = if let Some(r) = RangeAnchor::current(app) {
        (r.start, r.end)
    } else if let Some((s, e, _)) = selected_clips_range(&app.session) {
        (s, e)
    } else {
        app.ai_advice.auto_broll_error = Some(tl!("Mark In/Out (I / O) or select a clip on the timeline first.").to_owned());
        return;
    };
    if end <= start {
        app.ai_advice.auto_broll_error = Some(tl!("Invalid I/O range for Auto-Populate V2.").to_owned());
        return;
    }
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let title = app.session.project.name.clone();
    let start_ms = tick_to_ms(start);
    let end_ms = tick_to_ms(end);
    let srt = extract_range_srt(&app.session, start, end).map(|(s, _)| s).unwrap_or_default();
    let segs = collect_range_segments(&app.session, start, end);
    let seg_json: Vec<serde_json::Value> = segs
        .iter()
        .map(|s| {
            json!({
                "file_id": s.file_id,
                "source_in_sec": s.source_in_sec,
                "duration_sec": s.duration_sec,
                "timeline_offset_sec": s.timeline_offset_sec,
                "speed": s.speed,
            })
        })
        .collect();
    let advice_json: Vec<serde_json::Value> = app
        .ai_advice
        .doc
        .as_ref()
        .map(|d| {
            d.sentences
                .iter()
                .map(|s| {
                    json!({
                        "start_ms": s.start_ms,
                        "end_ms": s.end_ms,
                        "text": s.text,
                        "needs_action": s.needs_action,
                        "primary_technique": s.primary_technique,
                        "editor_action": s.editor_action,
                        "highlight_keywords": s.highlight_keywords,
                        "asset_search_terms": s.asset_search_terms,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    let span_secs = (end - start).seconds().max(1.0);
    let max_beats = (span_secs / 15.0).round().clamp(3.0, 48.0) as usize;
    let occupied_v2: Vec<serde_json::Value> = app
        .session
        .active_sequence()
        .and_then(|seq| seq.video_tracks.get(1))
        .map(|v2| v2.items.iter().filter(|it| it.end() > start && it.start < end).map(|it| json!([it.start.seconds(), it.end().seconds()])).collect())
        .unwrap_or_default();
    app.ai_advice.auto_broll_error = None;
    app.ai_advice.auto_broll_queue.clear();
    app.ai_advice.auto_broll_failed_paths.clear();
    app.ai_advice.auto_broll_pending = Some(rx);
    app.ui.status = tl!("Analyzing I/O speech and matching visuals from Project AI Assets + FilmLibrary…").to_owned();
    hook(
        "auto-broll-io".to_owned(),
        json!({
            "project_id": project_id,
            "title": title,
            "start_ms": start_ms,
            "end_ms": end_ms,
            "srt": srt,
            "segments": seg_json,
            "advice_sentences": advice_json,
            "occupied_v2": occupied_v2,
            "max_beats": max_beats,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|val| serde_json::from_value::<AutoBrollResponse>(val).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn poll_auto_broll(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some(rx) = app.ai_advice.auto_broll_pending.take() {
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                app.ai_advice.auto_broll_error = None;
                app.ai_advice.auto_broll_failed_paths.clear();
                app.ai_advice.auto_broll_queue = resp.placements.clone();
                app.ai_advice.auto_broll_results = resp.placements;
                app.ai_advice.auto_broll_results_open = true;
                ctx.request_repaint();
            }
            Ok(Err(err)) => {
                app.ai_advice.auto_broll_error = Some(err.clone());
                app.ui.status = err;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.auto_broll_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((vpath, rx)) = app.ai_advice.auto_broll_import_pending.take() {
        match rx.try_recv() {
            Ok(Ok(_)) => {
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                app.ai_advice.auto_broll_failed_paths.insert(vpath);
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.auto_broll_import_pending = Some((vpath, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
        }
    }

    if !app.ai_advice.auto_broll_queue.is_empty() {
        advance_auto_broll_imports_and_commit(app, ctx);
    }
}

fn advance_auto_broll_imports_and_commit(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let next_missing = app
        .ai_advice
        .auto_broll_queue
        .iter()
        .find(|p| {
            !app.ai_advice.auto_broll_failed_paths.contains(&p.virtual_path)
                && find_project_item_by_path(&app.session, &p.virtual_path).is_none()
                && (p.proxy_path.is_empty() || find_project_item_by_path(&app.session, &p.proxy_path).is_none())
        })
        .cloned();
    if let Some(missing) = next_missing {
        if let Some(hook) = &app.hooks.import_server_media {
            let bin = if missing.bin_category == "film_library" {
                vec![tl!("AI Assets").to_owned(), tl!("FilmLibrary Shots").to_owned()]
            } else {
                bin_path_for_category(&missing.bin_category)
            };
            let req = crate::hooks::ServerMediaImport {
                virtual_path: missing.virtual_path.clone(),
                file_url: missing.file_url.clone(),
                bytes: missing.bytes,
                proxy_path: (!missing.proxy_path.is_empty()).then(|| missing.proxy_path.clone()),
                proxy_url: (!missing.proxy_url.is_empty()).then(|| missing.proxy_url.clone()),
                proxy_bytes: missing.proxy_bytes,
                bin_path: bin,
            };
            let (tx, rx) = mpsc::channel();
            let ctx_clone = ctx.clone();
            app.ai_advice.auto_broll_import_pending = Some((missing.virtual_path, rx));
            hook(
                req,
                Box::new(move |res| {
                    let _ = tx.send(res);
                    ctx_clone.request_repaint();
                }),
            );
            return;
        }
        app.ai_advice.auto_broll_failed_paths.insert(missing.virtual_path);
    }

    let queue = std::mem::take(&mut app.ai_advice.auto_broll_queue);
    let mut specs = Vec::new();
    let mut proj_cnt = 0usize;
    let mut lib_cnt = 0usize;
    for p in &queue {
        let item_id = find_project_item_by_path(&app.session, &p.virtual_path)
            .or_else(|| (!p.proxy_path.is_empty()).then(|| find_project_item_by_path(&app.session, &p.proxy_path)).flatten());
        if let Some(id) = item_id {
            specs.push(AutoBrollPlacementSpec {
                item_id: id,
                source_in: Tick::from_seconds_f64(p.source_in_sec.max(0.0)),
                duration: Tick::from_seconds_f64(p.duration_sec.max(1.5)),
                timeline_start: Tick::from_seconds_f64(p.timeline_start_sec.max(0.0)),
            });
            if p.source_kind == "project_asset" {
                proj_cnt += 1;
            } else {
                lib_cnt += 1;
            }
        }
    }
    match apply_auto_broll_batch(&mut app.session, &specs) {
        Ok(placed) => {
            if let Some(first) = specs.first() {
                app.session.set_playhead(first.timeline_start);
            }
            app.ui.status =
                tlf!("Placed {count} visuals on V2 ({proj} Project + {lib} FilmLibrary, Ctrl+Z to undo).", count = placed, proj = proj_cnt, lib = lib_cnt);
        }
        Err(err) => {
            app.ai_advice.auto_broll_error = Some(err.clone());
            app.ui.status = err;
        }
    }
    ctx.request_repaint();
}

fn draw_auto_broll_status(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let busy = app.ai_advice.auto_broll_pending.is_some() || !app.ai_advice.auto_broll_queue.is_empty();
    let has_err = app.ai_advice.auto_broll_error.is_some();
    let has_res = !app.ai_advice.auto_broll_results.is_empty();
    if !busy && !has_err && !has_res {
        return;
    }
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 18))
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(16, 185, 129, 95)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let msg = if app.ai_advice.auto_broll_pending.is_some() {
                        tl!("Matching visuals from Project AI Assets + FilmLibrary…")
                    } else {
                        tl!("Importing & placing matched clips onto V2…")
                    };
                    ui.label(RichText::new(msg).font(Tokens::semibold(10.5)).color(t.text));
                });
                return;
            }
            if let Some(err) = app.ai_advice.auto_broll_error.clone() {
                ui.label(RichText::new(err).size(10.5).color(Color32::from_rgb(239, 68, 68)));
                return;
            }
            let open = app.ai_advice.auto_broll_results_open;
            let count = app.ai_advice.auto_broll_results.len();
            ui.horizontal(|ui| {
                let arrow = if open { "-" } else { "+" };
                let lbl = tlf!("{arrow} Auto-Populated V2 ({count} shots · Ctrl+Z undo)", arrow = arrow, count = count);
                if ui.add(egui::Button::new(RichText::new(&lbl).font(Tokens::semibold(10.5)).color(Color32::from_rgb(16, 185, 129))).frame(false)).clicked() {
                    app.ai_advice.auto_broll_results_open = !app.ai_advice.auto_broll_results_open;
                }
            });
            if !app.ai_advice.auto_broll_results_open {
                return;
            }
            let mut seek_to: Option<Tick> = None;
            egui::ScrollArea::vertical().id_salt("ai-advice-auto-broll-list").max_height(130.0).show(ui, |ui| {
                for p in &app.ai_advice.auto_broll_results {
                    ui.horizontal(|ui| {
                        let tc = ui.add(
                            egui::Button::new(RichText::new(&p.timecode).font(Tokens::mono(10.0)).color(t.accent))
                                .fill(t.panel_bg)
                                .stroke(Stroke::new(1.0, t.separator))
                                .corner_radius(3.0),
                        );
                        if tc.clicked() {
                            seek_to = Some(Tick::from_seconds_f64(p.timeline_start_sec));
                        }
                        let src_tag = if p.source_kind == "project_asset" { tl!("Project") } else { tl!("Library") };
                        paint_subtle_tag(
                            ui,
                            src_tag,
                            if p.source_kind == "project_asset" { Color32::from_rgb(59, 130, 246) } else { Color32::from_rgb(16, 185, 129) },
                        );
                        let desc = format!("{} · {:.1}s", p.source_title, p.duration_sec);
                        ui.add(egui::Label::new(RichText::new(desc).size(10.5).color(t.text_dim)).truncate());
                    });
                }
            });
            if let Some(tk) = seek_to {
                app.session.set_playhead(tk);
            }
        });
}

// ---------------------------------------------------------------------------
// MAJI-54: Xiaolin-Style Motion-Graphics Auto-Packaging (V3 + A2)
// ---------------------------------------------------------------------------

fn ensure_video_track_at(session: &mut filmcraft_engine::Session, index: usize) -> Result<u64, filmcraft_engine::EngineError> {
    loop {
        let len = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?.video_tracks.len();
        if len > index {
            let seq = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?;
            return Ok(seq.video_tracks[index].id.0);
        }
        session.execute("timeline.addTracks", json!({"video": 1, "audio": 0}))?;
    }
}

fn ensure_audio_track_at(session: &mut filmcraft_engine::Session, index: usize) -> Result<u64, filmcraft_engine::EngineError> {
    loop {
        let len = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?.audio_tracks.len();
        if len > index {
            let seq = session.active_sequence().ok_or_else(|| filmcraft_engine::EngineError::Other("no active sequence".into()))?;
            return Ok(seq.audio_tracks[index].id.0);
        }
        session.execute("timeline.addTracks", json!({"video": 0, "audio": 1}))?;
    }
}

fn apply_floating_packaging_keyframes(
    session: &mut filmcraft_engine::Session,
    clip_id: u64,
    spec: &AutoPackagePlacementSpec,
) -> Result<(), filmcraft_engine::EngineError> {
    let t0 = spec.timeline_start.max(Tick::ZERO);
    let dur = spec.duration.max(Tick::from_seconds_f64(1.2));
    let t_end = t0 + dur;
    let in_dur = Tick::from_seconds_f64(0.28).min(Tick(dur.0 / 4));
    let out_dur = Tick::from_seconds_f64(0.24).min(Tick(dur.0 / 4));
    let t_in = t0 + in_dur;
    let t_out = (t_end - out_dur).max(t_in);

    for (tk, x, y) in [(t0, spec.enter_x, spec.enter_y), (t_in, spec.pos_x, spec.pos_y), (t_out, spec.pos_x, spec.pos_y), (t_end, spec.enter_x, spec.enter_y)] {
        session
            .execute("effects.setParam", json!({"clip": clip_id, "effect": "motion", "param": "position", "value": [x, y], "time": tk.0, "keyframe": true}))?;
    }
    for (tk, op) in [(t0, 0.0_f64), (t_in, 100.0_f64), (t_out, 100.0_f64), (t_end, 0.0_f64)] {
        session.execute("effects.setParam", json!({"clip": clip_id, "effect": "opacity", "param": "opacity", "value": op, "time": tk.0, "keyframe": true}))?;
    }
    Ok(())
}

/// Atomically place a batch of rendered Xiaolin packaging motion-graphics clips onto V3
/// (with Motion slide-in/out + Opacity keyframes for floating overlays) and entry-aligned SFX
/// onto A2 inside a single `Ctrl+Z` undoable edit group.
pub fn apply_auto_packaging_batch(session: &mut filmcraft_engine::Session, specs: &[AutoPackagePlacementSpec]) -> Result<(usize, usize), String> {
    if specs.is_empty() {
        return Err(tl!("No rendered packaging clips available to place on V3.").to_owned());
    }
    session.active_sequence().ok_or_else(|| tl!("No active sequence.").to_owned())?;
    let mut v3_placed = 0usize;
    let mut a2_placed = 0usize;
    session
        .edit_group("Auto-Package Motion Graphics on V3+A2", |s| {
            let v3_id = ensure_video_track_at(s, 2)?;
            let needs_sfx = specs.iter().any(|sp| sp.sfx_item_id.is_some());
            let a2_id = if needs_sfx { Some(ensure_audio_track_at(s, 1)?) } else { None };
            for spec in specs {
                let mut params = json!({
                    "item": spec.item_id.0,
                    "track": v3_id,
                    "time": spec.timeline_start.max(Tick::ZERO).0,
                    "video": true,
                    "audio": false,
                });
                if let Some(obj) = params.as_object_mut()
                    && spec.duration > Tick::ZERO
                {
                    obj.insert("duration".into(), json!(spec.duration.0));
                }
                let res = s.execute("timeline.place", params)?;
                v3_placed += 1;
                if spec.floating
                    && let Some(clip_id) = res.get("clips").and_then(|c| c.as_array()).and_then(|arr| arr.first()).and_then(|v| v.as_u64())
                {
                    apply_floating_packaging_keyframes(s, clip_id, spec)?;
                }
                if let (Some(sfx_id), Some(audio_track)) = (spec.sfx_item_id, a2_id) {
                    s.execute(
                        "timeline.place",
                        json!({
                            "item": sfx_id.0,
                            "audioTrack": audio_track,
                            "time": spec.timeline_start.max(Tick::ZERO).0,
                            "video": false,
                            "audio": true,
                        }),
                    )?;
                    a2_placed += 1;
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    Ok((v3_placed, a2_placed))
}

fn collect_occupied_track_intervals(session: &filmcraft_engine::Session, track_idx: usize, start: Tick, end: Tick) -> Vec<serde_json::Value> {
    session
        .active_sequence()
        .and_then(|seq| seq.video_tracks.get(track_idx))
        .map(|tr| tr.items.iter().filter(|it| it.end() > start && it.start < end).map(|it| json!([it.start.seconds(), it.end().seconds()])).collect())
        .unwrap_or_default()
}

fn request_auto_package_for_io(app: &mut FilmcraftApp, ctx: &egui::Context) {
    let Some(hook) = &app.hooks.packaging_analyze else {
        app.ai_advice.auto_pkg_error = Some(tl!("This FilmCraft build has no AI packaging analyzer hook configured.").to_owned());
        return;
    };
    let (start, end) = if let Some(r) = RangeAnchor::current(app) {
        (r.start, r.end)
    } else if let Some((s, e, _)) = selected_clips_range(&app.session) {
        (s, e)
    } else {
        app.ai_advice.auto_pkg_error = Some(tl!("Mark In/Out (I / O) or select a clip on the timeline first.").to_owned());
        return;
    };
    if end <= start {
        app.ai_advice.auto_pkg_error = Some(tl!("Invalid I/O range for Auto-Package V3.").to_owned());
        return;
    }
    let project_id = active_server_project_id(&app.session).unwrap_or_default();
    let title = app.session.project.name.clone();
    let start_ms = tick_to_ms(start);
    let end_ms = tick_to_ms(end);
    let srt = extract_range_srt(&app.session, start, end).map(|(s, _)| s).unwrap_or_default();
    let seg_json: Vec<serde_json::Value> = collect_range_segments(&app.session, start, end)
        .into_iter()
        .map(|s| json!({"file_id": s.file_id, "source_in_sec": s.source_in_sec, "duration_sec": s.duration_sec, "timeline_offset_sec": s.timeline_offset_sec, "speed": s.speed}))
        .collect();
    let advice_json: Vec<serde_json::Value> = app
        .ai_advice
        .doc
        .as_ref()
        .map(|d| d.sentences.iter().map(|s| json!({"start_ms": s.start_ms, "end_ms": s.end_ms, "text": s.text, "technique": s.primary_technique})).collect())
        .unwrap_or_default();
    let occupied_v2 = collect_occupied_track_intervals(&app.session, 1, start, end);
    let occupied_v3 = collect_occupied_track_intervals(&app.session, 2, start, end);
    let style_id = app.ai_advice.pkg_style.id().to_owned();

    let (tx, rx) = mpsc::channel();
    let ctx_clone = ctx.clone();
    app.ai_advice.auto_pkg_error = None;
    app.ai_advice.auto_pkg_queue.clear();
    app.ai_advice.auto_pkg_failed_paths.clear();
    app.ai_advice.auto_pkg_pending = Some(rx);
    app.ui.status = tl!("Analyzing Xiaolin packaging blueprint & rendering motion graphics…").to_owned();
    hook(
        "auto-package-io".to_owned(),
        json!({
            "project_id": project_id,
            "title": title,
            "start_ms": start_ms,
            "end_ms": end_ms,
            "style_id": style_id,
            "srt": srt,
            "segments": seg_json,
            "advice_sentences": advice_json,
            "occupied_v2": occupied_v2,
            "occupied_v3": occupied_v3,
        }),
        Box::new(move |result| {
            let parsed = result.and_then(|val| serde_json::from_value::<AutoPackageResponse>(val).map_err(|e| e.to_string()));
            let _ = tx.send(parsed);
            ctx_clone.request_repaint();
        }),
    );
}

fn poll_auto_package(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some(rx) = app.ai_advice.auto_pkg_pending.take() {
        match rx.try_recv() {
            Ok(Ok(resp)) => {
                if !resp.ok && !resp.error.is_empty() {
                    app.ai_advice.auto_pkg_error = Some(resp.error.clone());
                    app.ui.status = resp.error;
                } else if resp.placements.is_empty() {
                    let msg = if resp.message.is_empty() { tl!("No new V3 packaging cues needed in this I/O range.").to_owned() } else { resp.message };
                    app.ai_advice.auto_pkg_error = Some(msg.clone());
                    app.ui.status = msg;
                } else {
                    app.ai_advice.auto_pkg_error = None;
                    app.ai_advice.auto_pkg_failed_paths.clear();
                    app.ai_advice.auto_pkg_queue = resp.placements.clone();
                    app.ai_advice.auto_pkg_results = resp.placements;
                    app.ai_advice.auto_pkg_results_open = true;
                }
                ctx.request_repaint();
            }
            Ok(Err(err)) => {
                app.ai_advice.auto_pkg_error = Some(err.clone());
                app.ui.status = err;
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.auto_pkg_pending = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    if let Some((vpath, rx)) = app.ai_advice.auto_pkg_import_pending.take() {
        match rx.try_recv() {
            Ok(Ok(_)) => {
                ctx.request_repaint();
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                app.ai_advice.auto_pkg_failed_paths.insert(vpath);
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                app.ai_advice.auto_pkg_import_pending = Some((vpath, rx));
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
        }
    }

    if !app.ai_advice.auto_pkg_queue.is_empty() {
        advance_auto_package_imports_and_commit(app, ctx);
    }
}

fn next_missing_package_media(app: &FilmcraftApp) -> Option<(String, String, u64, Vec<String>)> {
    for p in &app.ai_advice.auto_pkg_queue {
        if !p.virtual_path.is_empty()
            && !app.ai_advice.auto_pkg_failed_paths.contains(&p.virtual_path)
            && find_project_item_by_path(&app.session, &p.virtual_path).is_none()
        {
            return Some((p.virtual_path.clone(), p.url.clone(), p.size, vec![tl!("AI Assets").to_owned(), tl!("AI Packaging").to_owned()]));
        }
        if !p.sfx_virtual_path.is_empty()
            && !app.ai_advice.auto_pkg_failed_paths.contains(&p.sfx_virtual_path)
            && find_project_item_by_path(&app.session, &p.sfx_virtual_path).is_none()
        {
            return Some((p.sfx_virtual_path.clone(), p.sfx_url.clone(), 0, vec![tl!("AI Assets").to_owned(), tl!("AI SFX").to_owned()]));
        }
    }
    None
}

fn advance_auto_package_imports_and_commit(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if let Some((vpath, url, bytes, bin)) = next_missing_package_media(app) {
        if let Some(hook) = &app.hooks.import_server_media {
            let req = crate::hooks::ServerMediaImport {
                virtual_path: vpath.clone(),
                file_url: url,
                bytes,
                proxy_path: None,
                proxy_url: None,
                proxy_bytes: 0,
                bin_path: bin,
            };
            let (tx, rx) = mpsc::channel();
            let ctx_clone = ctx.clone();
            app.ai_advice.auto_pkg_import_pending = Some((vpath, rx));
            hook(
                req,
                Box::new(move |res| {
                    let _ = tx.send(res);
                    ctx_clone.request_repaint();
                }),
            );
            return;
        }
        app.ai_advice.auto_pkg_failed_paths.insert(vpath);
    }

    let queue = std::mem::take(&mut app.ai_advice.auto_pkg_queue);
    let mut specs = Vec::new();
    for p in &queue {
        if let Some(id) = find_project_item_by_path(&app.session, &p.virtual_path) {
            let sfx_id = (!p.sfx_virtual_path.is_empty()).then(|| find_project_item_by_path(&app.session, &p.sfx_virtual_path)).flatten();
            specs.push(AutoPackagePlacementSpec {
                item_id: id,
                timeline_start: Tick::from_seconds_f64(p.timeline_start_sec.max(0.0)),
                duration: Tick::from_seconds_f64(p.duration_sec.max(1.5)),
                floating: p.layout_mode != "fullscreen",
                pos_x: p.pos_x,
                pos_y: p.pos_y,
                enter_x: p.enter_x,
                enter_y: p.enter_y,
                sfx_item_id: sfx_id,
            });
        }
    }
    match apply_auto_packaging_batch(&mut app.session, &specs) {
        Ok((v3_cnt, a2_cnt)) => {
            if let Some(first) = specs.first() {
                app.session.set_playhead(first.timeline_start);
            }
            app.ui.status = tlf!("Placed {v3} motion-graphics packaging clips on V3 + {a2} synced SFX on A2 (Ctrl+Z to undo).", v3 = v3_cnt, a2 = a2_cnt);
        }
        Err(err) => {
            app.ai_advice.auto_pkg_error = Some(err.clone());
            app.ui.status = err;
        }
    }
    ctx.request_repaint();
}

fn format_short_tc(sec: f64) -> String {
    let total = sec.max(0.0).round() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn draw_auto_package_status(app: &mut FilmcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let busy = app.ai_advice.auto_pkg_pending.is_some() || !app.ai_advice.auto_pkg_queue.is_empty();
    let has_err = app.ai_advice.auto_pkg_error.is_some();
    let has_res = !app.ai_advice.auto_pkg_results.is_empty();
    if !busy && !has_err && !has_res {
        return;
    }
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(139, 92, 246, 18))
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(139, 92, 246, 95)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let msg = if app.ai_advice.auto_pkg_pending.is_some() {
                        tl!("Rendering Xiaolin motion-graphics packaging clips…")
                    } else {
                        tl!("Importing & placing packaging clips onto V3 + A2…")
                    };
                    ui.label(RichText::new(msg).font(Tokens::semibold(10.5)).color(t.text));
                });
                return;
            }
            if let Some(err) = app.ai_advice.auto_pkg_error.clone() {
                ui.label(RichText::new(err).size(10.5).color(Color32::from_rgb(239, 68, 68)));
                return;
            }
            let open = app.ai_advice.auto_pkg_results_open;
            let count = app.ai_advice.auto_pkg_results.len();
            ui.horizontal(|ui| {
                let arrow = if open { "-" } else { "+" };
                let lbl = tlf!("{arrow} Auto-Packaged V3+A2 ({count} motion graphics · Ctrl+Z undo)", arrow = arrow, count = count);
                if ui.add(egui::Button::new(RichText::new(&lbl).font(Tokens::semibold(10.5)).color(Color32::from_rgb(167, 139, 250))).frame(false)).clicked() {
                    app.ai_advice.auto_pkg_results_open = !app.ai_advice.auto_pkg_results_open;
                }
            });
            if !app.ai_advice.auto_pkg_results_open {
                return;
            }
            let mut seek_to: Option<Tick> = None;
            egui::ScrollArea::vertical().id_salt("ai-advice-auto-pkg-list").max_height(150.0).show(ui, |ui| {
                for p in &app.ai_advice.auto_pkg_results {
                    ui.horizontal(|ui| {
                        let tc_str = format_short_tc(p.timeline_start_sec);
                        let tc = ui.add(
                            egui::Button::new(RichText::new(&tc_str).font(Tokens::mono(10.0)).color(t.accent))
                                .fill(t.panel_bg)
                                .stroke(Stroke::new(1.0, t.separator))
                                .corner_radius(3.0),
                        );
                        if tc.clicked() {
                            seek_to = Some(Tick::from_seconds_f64(p.timeline_start_sec));
                        }
                        let badge_col = match p.template.as_str() {
                            "side_card" => Color32::from_rgb(56, 189, 248),
                            "kinetic_callout" => Color32::from_rgb(245, 158, 11),
                            "data_metric" => Color32::from_rgb(239, 68, 68),
                            "dual_compare" => Color32::from_rgb(168, 85, 247),
                            "quote_card" => Color32::from_rgb(16, 185, 129),
                            _ => Color32::from_rgb(99, 102, 241),
                        };
                        paint_subtle_tag(ui, &p.template_label, badge_col);
                        let desc = if p.reference_shot_name.is_empty() {
                            format!("{} · {:.1}s", p.summary, p.duration_sec)
                        } else {
                            format!("{} · {:.1}s · {}", p.summary, p.duration_sec, p.reference_shot_name)
                        };
                        ui.add(egui::Label::new(RichText::new(desc).size(10.5).color(t.text_dim)).truncate());
                    });
                }
            });
            if let Some(tk) = seek_to {
                app.session.set_playhead(tk);
            }
        });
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
    fn deserializes_five_category_source_plan_and_extracts_project_id() {
        let payload = json!({
            "plan_id": "20261208-abc123",
            "project_id": "20261207-proj01",
            "analysis_rounds": 2,
            "title": "AI永生",
            "core_themes": ["细胞衰老", "AI 医疗"],
            "editor_note": "优先下载 BBC 纪录片",
            "summary": {"total_recommended": 5, "in_library_count": 1, "to_download_count": 4},
            "youtube_videos": [{"title": "Kurzgesagt Why Age", "priority": "must", "round": 1}],
            "documentaries": [{"title": "《细胞》(The Cell)", "priority": "must", "in_local_library": true, "round": 1}],
            "movies": [{"title": "《超体》(Lucy)", "priority": "must", "covered_timecodes": ["00:00:00"], "scenes_to_clip": "细胞分裂", "search_query": "Lucy 2014", "round": 1}],
            "public_materials": [{"title": "David Sinclair TED", "priority": "recommended", "round": 1}],
            "broll_videos": [{"title": "显微镜细胞分裂 4K", "priority": "must", "round": 2}]
        });
        let plan: SourcePlanDoc = serde_json::from_value(payload).unwrap();
        assert_eq!(plan.analysis_rounds, 2);
        assert_eq!(SourceCategoryTab::Youtube.items(&plan).len(), 1);
        assert_eq!(SourceCategoryTab::Documentaries.items(&plan).len(), 1);
        assert_eq!(SourceCategoryTab::Movies.items(&plan).len(), 1);
        assert_eq!(SourceCategoryTab::PublicMaterials.items(&plan).len(), 1);
        assert_eq!(SourceCategoryTab::BrollVideos.items(&plan).len(), 1);
        assert_eq!(plan.broll_videos[0].round, 2);

        let mut session = test_session();
        assert_eq!(active_server_project_id(&session), None);
        session.path = Some("/server-projects/20261207-proj01/AI永生.fcproj".into());
        assert_eq!(active_server_project_id(&session), Some("20261207-proj01".into()));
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

    #[test]
    fn subtle_tags_wrap_whole_pills_without_vertical_single_char_explosion() {
        let ctx = egui::Context::default();
        let mut total_height = 0.0_f32;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(360.0);
                let resp = ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                    paint_subtle_tag(ui, "Core Pick", Color32::from_rgb(245, 158, 11));
                    paint_subtle_tag(ui, "A very long Chinese/English theme label that exceeds one half row", Color32::from_rgb(56, 189, 248));
                    paint_subtle_tag(ui, "Another long theme tag that must move to a clean new row", Color32::from_rgb(16, 185, 129));
                });
                total_height = resp.response.rect.height();
            });
        });
        out.textures_delta.clear();
        assert!(total_height < 140.0, "pills must wrap cleanly onto new rows, got exploded height {total_height}");
    }

    #[test]
    fn ingest_job_and_promote_update_card_and_locate_imported_project_item() {
        let mut plan: SourcePlanDoc = serde_json::from_value(json!({
            "plan_id": "p1",
            "summary": { "total_recommended": 1, "in_library_count": 0, "to_download_count": 1 },
            "youtube_videos": [{
                "title": "AlphaFold Explained",
                "search_query": "AlphaFold Kurzgesagt"
            }]
        }))
        .unwrap();

        let job = SourceIngestJob {
            job_id: "j1".into(),
            card_key: format!("{}:0", SourceCategoryTab::Youtube.id()),
            status: "done".into(),
            file_id: "20261208-abc123".into(),
            name: "AlphaFold.mp4".into(),
            virtual_path: "/server-files/20261208-abc123/AlphaFold.mp4".into(),
            file_url: "/api/v1/storage/files/20261208-abc123/AlphaFold.mp4".into(),
            bytes: 4096,
            highlight_cues: vec![HighlightCue { start_sec: 72.0, end_sec: 96.0, timecode: "01:12".into(), label: "蛋白折叠三维动画".into() }],
            ..Default::default()
        };
        apply_ingest_job_to_plan(&mut plan, &job);
        assert_eq!(plan.youtube_videos[0].imported_file_id, "20261208-abc123");
        assert_eq!(plan.youtube_videos[0].imported_virtual_path, "/server-files/20261208-abc123/AlphaFold.mp4");
        assert_eq!(plan.youtube_videos[0].highlight_cues.len(), 1);
        assert_eq!(plan.youtube_videos[0].highlight_cues[0].timecode, "01:12");

        apply_promote_to_plan(&mut plan, "youtube_videos:0", "YouTube/AlphaFold.mp4");
        assert!(plan.youtube_videos[0].in_local_library);
        assert_eq!(plan.summary.in_library_count, 1);
        assert_eq!(plan.summary.to_download_count, 0);

        let mut session = test_session();
        let id = session.execute("file.newColorMatte", json!({"name": "AlphaFold.mp4", "color": "#112233"})).unwrap()["item"].as_u64().unwrap();
        {
            let proj = std::sync::Arc::make_mut(&mut session.project);
            if let Some(it) = proj.items.get_mut(&ItemId(id))
                && let ItemKind::Media(clip) = &mut it.kind
            {
                clip.media = MediaRef::File { path: "/server-files/20261208-abc123/AlphaFold.mp4".into() };
            }
        }
        assert_eq!(find_project_item_by_path(&session, "/server-files/20261208-abc123/AlphaFold.mp4"), Some(ItemId(id)));
    }

    #[test]
    fn place_item_on_v2_creates_v2_video_only_and_undoes_cleanly() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let shot_id = session.execute("file.newColorMatte", json!({"name": "Interstellar_shot.mp4", "color": "#223344"})).unwrap()["item"].as_u64().unwrap();
        let initial_tracks = session.active_sequence().unwrap().video_tracks.len();
        assert!(initial_tracks >= 1);

        let target = Tick::from_seconds_f64(4.0);
        let placed_at = place_item_on_v2(&mut session, ItemId(shot_id), Some(target)).unwrap();
        assert_eq!(placed_at, target);

        let seq = session.active_sequence().unwrap();
        assert!(seq.video_tracks.len() >= 2, "must have a V2 track");
        let v2 = &seq.video_tracks[1];
        assert_eq!(v2.items.len(), 1, "shot must land on V2");
        assert!((v2.items[0].start.seconds() - 4.0).abs() < 0.05);
        assert!(seq.audio_tracks.iter().all(|tr| tr.items.is_empty()), "V2 placement must be video-only");

        assert!(session.undo().is_some());
        let after_undo = session.active_sequence().unwrap();
        assert!(after_undo.video_tracks.get(1).is_none_or(|tr| tr.items.is_empty()));
    }

    #[test]
    fn place_item_range_on_v2_slices_exact_range_onto_v2_and_undoes_cleanly() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let movie_id =
            session.execute("file.newColorMatte", json!({"name": "Her_2013.mp4", "color": "#553322", "seconds": 30.0})).unwrap()["item"].as_u64().unwrap();
        let sin = Tick::from_seconds_f64(2.0);
        let dur = Tick::from_seconds_f64(6.0);
        let target = Tick::from_seconds_f64(12.0);
        let placed_at = place_item_range_on_v2(&mut session, ItemId(movie_id), Some(sin), Some(dur), Some(target)).unwrap();
        assert_eq!(placed_at, target);

        let seq = session.active_sequence().unwrap();
        let v2 = &seq.video_tracks[1];
        assert_eq!(v2.items.len(), 1);
        assert!((v2.items[0].start.seconds() - 12.0).abs() < 0.05);
        assert!((v2.items[0].duration.seconds() - 6.0).abs() < 0.1);
        assert!(seq.audio_tracks.iter().all(|tr| tr.items.is_empty()));

        assert!(session.undo().is_some());
        assert!(session.active_sequence().unwrap().video_tracks.get(1).is_none_or(|tr| tr.items.is_empty()));
    }

    #[test]
    fn apply_rough_cut_intervals_extracts_right_to_left_and_undoes_cleanly() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let clip_id =
            session.execute("file.newColorMatte", json!({"name": "Host.mp4", "color": "#112233", "seconds": 20.0})).unwrap()["item"].as_u64().unwrap();
        session.execute("timeline.place", json!({"item": clip_id, "track": "V1", "time": 0})).unwrap();
        let before_end = session.active_sequence().unwrap().video_tracks[0].items.iter().map(|i| i.end().seconds()).fold(0.0_f64, f64::max);
        assert!((before_end - 20.0).abs() < 0.2);

        let removed = apply_rough_cut_intervals(
            &mut session,
            &[(Tick::from_seconds_f64(2.0), Tick::from_seconds_f64(4.0)), (Tick::from_seconds_f64(10.0), Tick::from_seconds_f64(13.0))],
        )
        .unwrap();
        assert_eq!(removed, 2);
        let after_end = session.active_sequence().unwrap().video_tracks[0].items.iter().map(|i| i.end().seconds()).fold(0.0_f64, f64::max);
        assert!(after_end < before_end - 4.0, "expected ~5s ripple-extracted, got before={before_end} after={after_end}");

        assert!(session.undo().is_some());
        let restored_end = session.active_sequence().unwrap().video_tracks[0].items.iter().map(|i| i.end().seconds()).fold(0.0_f64, f64::max);
        assert!((restored_end - before_end).abs() < 0.2);
    }

    #[test]
    fn apply_title_card_clip_creates_graphic_and_undoes_cleanly() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let clip_id = apply_title_card_clip(&mut session, "数字永生 · 核心分歧", Tick::from_seconds_f64(3.0), Tick::from_seconds_f64(6.0)).unwrap();
        assert!(clip_id > 0);
        let has_clip = session.active_sequence().unwrap().video_tracks.iter().flat_map(|t| t.items.iter()).any(|it| it.id.0 == clip_id);
        assert!(has_clip);

        assert!(session.undo().is_some());
        let still_there = session.active_sequence().unwrap().video_tracks.iter().flat_map(|t| t.items.iter()).any(|it| it.id.0 == clip_id);
        assert!(!still_there);
    }

    #[test]
    fn missing_imported_cards_for_bin_sync_finds_cards_missing_from_media_bin() {
        let session = test_session();
        let mut plan = SourcePlanDoc::default();
        plan.movies.push(SourceRecommendation {
            title: "Her (2013)".into(),
            imported_virtual_path: "/server-files/her-id/Her.2013.mp4".into(),
            imported_file_url: "/api/v1/storage/files/her-id/Her.2013.mp4".into(),
            imported_bytes: 1_900_000_000,
            ..Default::default()
        });
        let mut attempted = HashSet::new();
        let missing = missing_imported_cards_for_bin_sync(&session, &plan, &attempted);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].0, "movies:0");
        assert_eq!(missing[0].1.bin_path.last().map(String::as_str), Some(tl!("Movies")));

        attempted.insert("/server-files/her-id/Her.2013.mp4".into());
        assert!(missing_imported_cards_for_bin_sync(&session, &plan, &attempted).is_empty());
    }

    #[test]
    fn apply_auto_broll_batch_places_multiple_v2_clips_in_one_undo_group() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let m1 = session.execute("file.newColorMatte", json!({"name": "Her.mp4", "color": "#aa4422", "seconds": 30.0})).unwrap()["item"].as_u64().unwrap();
        let m2 = session.execute("file.newColorMatte", json!({"name": "Shot2.mp4", "color": "#2244aa", "seconds": 10.0})).unwrap()["item"].as_u64().unwrap();
        let specs = vec![
            AutoBrollPlacementSpec {
                item_id: ItemId(m1),
                source_in: Tick::from_seconds_f64(4.0),
                duration: Tick::from_seconds_f64(4.5),
                timeline_start: Tick::from_seconds_f64(2.0),
            },
            AutoBrollPlacementSpec {
                item_id: ItemId(m2),
                source_in: Tick::ZERO,
                duration: Tick::from_seconds_f64(4.0),
                timeline_start: Tick::from_seconds_f64(10.0),
            },
            AutoBrollPlacementSpec {
                item_id: ItemId(m1),
                source_in: Tick::from_seconds_f64(12.0),
                duration: Tick::from_seconds_f64(5.0),
                timeline_start: Tick::from_seconds_f64(18.0),
            },
        ];
        let placed = apply_auto_broll_batch(&mut session, &specs).unwrap();
        assert_eq!(placed, 3);
        let seq = session.active_sequence().unwrap();
        assert_eq!(seq.video_tracks[1].items.len(), 3, "all 3 shots must land on V2");
        assert!(seq.audio_tracks.iter().all(|tr| tr.items.is_empty()), "auto-broll must be video-only");

        // Single Ctrl+Z removes all 3 clips together
        assert!(session.undo().is_some());
        assert!(session.active_sequence().unwrap().video_tracks.get(1).is_none_or(|tr| tr.items.is_empty()));
    }

    #[test]
    fn apply_auto_packaging_batch_places_v3_with_motion_keyframes_and_a2_sfx_in_one_undo_group() {
        let mut session = test_session();
        session.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
        let side_card =
            session.execute("file.newColorMatte", json!({"name": "pkg_side_card.mp4", "color": "#152038", "seconds": 4.5})).unwrap()["item"].as_u64().unwrap();
        let data_card = session.execute("file.newColorMatte", json!({"name": "pkg_data_metric.mp4", "color": "#0b1120", "seconds": 4.0})).unwrap()["item"]
            .as_u64()
            .unwrap();
        let specs = vec![
            AutoPackagePlacementSpec {
                item_id: ItemId(side_card),
                timeline_start: Tick::from_seconds_f64(4.0),
                duration: Tick::from_seconds_f64(4.2),
                floating: true,
                pos_x: 1560.0,
                pos_y: 520.0,
                enter_x: 2260.0,
                enter_y: 520.0,
                sfx_item_id: None,
            },
            AutoPackagePlacementSpec {
                item_id: ItemId(data_card),
                timeline_start: Tick::from_seconds_f64(14.0),
                duration: Tick::from_seconds_f64(4.0),
                floating: false,
                pos_x: 960.0,
                pos_y: 540.0,
                enter_x: 960.0,
                enter_y: 540.0,
                sfx_item_id: None,
            },
        ];
        let (v3_cnt, a2_cnt) = apply_auto_packaging_batch(&mut session, &specs).unwrap();
        assert_eq!(v3_cnt, 2);
        assert_eq!(a2_cnt, 0);
        let seq = session.active_sequence().unwrap();
        assert!(seq.video_tracks.len() >= 3, "V3 track must exist");
        assert_eq!(seq.video_tracks[2].items.len(), 2, "both packaging clips must land on V3");
        let floating_clip = &seq.video_tracks[2].items[0];
        let pos_kfs = floating_clip.effect("motion").and_then(|e| e.param("position")).map(|p| p.keyframes.len()).unwrap_or(0);
        assert_eq!(pos_kfs, 4, "floating side card must have 4 slide-in/slide-out Motion position keyframes");
        let op_kfs = floating_clip.effect("opacity").and_then(|e| e.param("opacity")).map(|p| p.keyframes.len()).unwrap_or(0);
        assert_eq!(op_kfs, 4, "floating side card must have 4 fade-in/fade-out Opacity keyframes");
        let fullscreen_clip = &seq.video_tracks[2].items[1];
        let full_pos_kfs = fullscreen_clip.effect("motion").and_then(|e| e.param("position")).map(|p| p.keyframes.len()).unwrap_or(0);
        assert_eq!(full_pos_kfs, 0, "fullscreen MG clip should stay centered without position slide keyframes");

        // Single Ctrl+Z removes both V3 clips cleanly
        assert!(session.undo().is_some());
        assert!(session.active_sequence().unwrap().video_tracks.get(2).is_none_or(|tr| tr.items.is_empty()));
    }

    #[test]
    fn storyblocks_url_and_mcp_argument_builder_handle_queries_and_json() {
        let url = storyblocks_search_url("cell division 4K");
        assert_eq!(url, "https://www.storyblocks.com/video/search/cell%20division%204K");

        let tool = McpToolInfo {
            name: "search_torrents".into(),
            description: "Search magnet links".into(),
            param_names: vec!["query".into(), "limit".into()],
            required_params: vec!["query".into()],
        };
        let simple = build_mcp_arguments(Some(&tool), "Interstellar 2014 1080p").unwrap();
        assert_eq!(simple, json!({"query": "Interstellar 2014 1080p"}));

        let custom = build_mcp_arguments(Some(&tool), r#"{"query":"Matrix","limit":5}"#).unwrap();
        assert_eq!(custom, json!({"query": "Matrix", "limit": 5}));
        assert!(build_mcp_arguments(Some(&tool), "{invalid").is_err());
    }
}
