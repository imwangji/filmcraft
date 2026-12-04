//! Pure lookahead clip selection and byte-range planning for fragmented web timelines.
//!
//! Pure logic with no browser dependencies so it is tested natively in
//! `tests/it/lookahead_policy.rs`. Keeps upcoming clips within [`LOOKAHEAD_WINDOW_S`]
//! pre-warmed (container header + entry bytes + WebCodecs first frame) before the
//! playhead crosses the cut.

/// Seconds ahead of the playhead (or behind when shuttling in reverse) to pre-warm.
pub const LOOKAHEAD_WINDOW_S: f64 = 3.0;

/// Maximum distinct upcoming clips to pre-warm in one pass.
pub const MAX_UPCOMING_CLIPS: usize = 3;

/// Container header bytes pre-warmed at offset 0 (`faststart` MP4 `moov` lives here).
pub const HEADER_PREFETCH_BYTES: u64 = 256 << 10;

/// Media bytes pre-warmed around the clip's entry point (~8 seconds of 720p proxy).
pub const ENTRY_PREFETCH_BYTES: u64 = 2 << 20;

/// Small files at or below this size are prefetched whole in one range.
pub const WHOLE_CLIP_PREFETCH_MAX: u64 = 3 << 20;

/// Lightweight description of one timeline video clip for lookahead selection.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipWindow {
    pub item_id: u64,
    pub timeline_start_s: f64,
    pub timeline_end_s: f64,
    pub source_in_s: f64,
    pub source_out_s: f64,
    pub source_duration_s: f64,
}

/// One upcoming clip selected for pre-warming.
#[derive(Clone, Debug, PartialEq)]
pub struct UpcomingClip {
    pub item_id: u64,
    /// Distance in seconds until the playhead reaches this clip (`> 0`).
    pub lead_s: f64,
    /// Source time in seconds where playback will enter this clip.
    pub entry_source_s: f64,
    pub source_duration_s: f64,
}

/// Select up to `max_clips` distinct upcoming clips that the playhead will reach within
/// [`LOOKAHEAD_WINDOW_S`] seconds, ordered nearest-first.
///
/// - When `speed >= 0.0` (forward playback or paused after seek), selects clips starting in
///   `(playhead_s, playhead_s + LOOKAHEAD_WINDOW_S]` that are not already active at `playhead_s`.
/// - When `speed < 0.0` (reverse shuttle), selects clips ending in
///   `[playhead_s - LOOKAHEAD_WINDOW_S, playhead_s)` that are not already active at `playhead_s`.
pub fn select_upcoming_clips(clips: &[ClipWindow], playhead_s: f64, speed: f64, max_clips: usize) -> Vec<UpcomingClip> {
    if max_clips == 0 || !playhead_s.is_finite() {
        return Vec::new();
    }
    let reverse = speed < 0.0;
    let mut candidates: Vec<UpcomingClip> = Vec::new();

    for clip in clips {
        if clip.timeline_end_s <= clip.timeline_start_s {
            continue;
        }
        // Skip clips already underneath the playhead — the main frame server drives them directly.
        if playhead_s >= clip.timeline_start_s && playhead_s < clip.timeline_end_s {
            continue;
        }
        let candidate = if reverse {
            let lead = playhead_s - clip.timeline_end_s;
            if lead > 0.0 && lead <= LOOKAHEAD_WINDOW_S {
                let entry = (clip.source_out_s - 0.1).max(clip.source_in_s).max(0.0);
                Some(UpcomingClip { item_id: clip.item_id, lead_s: lead, entry_source_s: entry, source_duration_s: clip.source_duration_s })
            } else {
                None
            }
        } else {
            let lead = clip.timeline_start_s - playhead_s;
            if lead > 0.0 && lead <= LOOKAHEAD_WINDOW_S {
                Some(UpcomingClip { item_id: clip.item_id, lead_s: lead, entry_source_s: clip.source_in_s.max(0.0), source_duration_s: clip.source_duration_s })
            } else {
                None
            }
        };
        if let Some(item) = candidate {
            candidates.push(item);
        }
    }

    candidates.sort_by(|a, b| a.lead_s.total_cmp(&b.lead_s).then_with(|| a.item_id.cmp(&b.item_id)));

    let mut out: Vec<UpcomingClip> = Vec::with_capacity(max_clips.min(candidates.len()));
    for item in candidates {
        if out.len() >= max_clips {
            break;
        }
        if !out.iter().any(|existing| existing.item_id == item.item_id) {
            out.push(item);
        }
    }
    out
}

/// Compute 1 or 2 byte ranges `[start, end)` to prefetch so a clip's container index (`moov`)
/// and entry samples are cached before the playhead arrives.
pub fn prefetch_byte_ranges(file_size: u64, entry_source_s: f64, source_duration_s: f64) -> Vec<(u64, u64)> {
    if file_size == 0 {
        return Vec::new();
    }
    if file_size <= WHOLE_CLIP_PREFETCH_MAX {
        return vec![(0, file_size)];
    }
    let head_end = HEADER_PREFETCH_BYTES.min(file_size);
    let frac = if source_duration_s > 0.0 && entry_source_s.is_finite() { (entry_source_s / source_duration_s).clamp(0.0, 1.0) } else { 0.0 };
    let est = (frac * file_size as f64) as u64;
    let entry_start = est.saturating_sub(HEADER_PREFETCH_BYTES);
    let entry_end = (entry_start.saturating_add(ENTRY_PREFETCH_BYTES)).min(file_size);

    if entry_start <= head_end { vec![(0, entry_end.max(head_end))] } else { vec![(0, head_end), (entry_start, entry_end)] }
}
