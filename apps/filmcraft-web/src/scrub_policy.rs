//! Pure WebCodecs scrubbing and foreground/background scheduling policy.
//!
//! Kept target-independent so native host unit tests exercise the exact same
//! decisions used by `webcodecs.rs` on `wasm32`.

/// Default lookahead samples fed during sequential playback or B-frame seeks.
pub const PLAYBACK_LOOKAHEAD: usize = 8;
/// Minimal lookahead samples fed for a random seek on a non-reordered (`-bf 0`) track.
/// Keeping 2 extra samples ensures hardware decoders with shallow internal reorder queues
/// flush out the target picture without needing a slow `VideoDecoder.flush()`.
pub const SCRUB_NO_BFRAME_LOOKAHEAD: usize = 2;
/// While foreground monitor requests were active within this window (ms), background
/// thumbnail requests yield instead of resetting or occupying the decoder.
pub const FG_COOLDOWN_MS: f64 = 350.0;
/// Maximum time (ms) an unfinished foreground seek target may hold the decoder before a
/// newer scrub target preempts it (short enough for responsive scrubbing, long enough
/// that a fast 720p GOP decode finishes instead of livelocking).
pub const FG_PREEMPT_MS: f64 = 75.0;
/// Window (ms) between consecutive foreground seeks treated as active rapid scrubbing.
pub const RAPID_SCRUB_WINDOW_MS: f64 = 180.0;
/// Hard stall ceiling (ms) after which any wedged decode/copyTo session may be reset.
pub const STALE_MS: f64 = 2000.0;

/// Returns `true` when presentation timestamps go backwards in decode order (B-frames present).
pub fn has_bframe_reordering(pts_in_decode_order: impl IntoIterator<Item = i64>) -> bool {
    let mut prev: Option<i64> = None;
    for pts in pts_in_decode_order {
        if let Some(p) = prev
            && pts < p
        {
            return true;
        }
        prev = Some(pts);
    }
    false
}

/// Last sample index (inclusive) to feed when advancing toward `target_idx`.
pub fn seek_feed_limit(target_idx: usize, sample_count: usize, has_reordering: bool, sequential: bool) -> usize {
    if sample_count == 0 {
        return 0;
    }
    let extra = if sequential || has_reordering { PLAYBACK_LOOKAHEAD } else { SCRUB_NO_BFRAME_LOOKAHEAD };
    target_idx.saturating_add(extra).min(sample_count - 1)
}

/// Inclusive presentation-timestamp window `[min_keep, max_keep]` of decoded `VideoFrame`s
/// that should be copied from GPU to CPU (`copyTo`). Frames outside this window are closed
/// immediately in `on_output` with zero GPU->CPU readback.
pub fn keep_window(want_pts: i64, rapid_scrub: bool) -> (i64, i64) {
    if rapid_scrub { (want_pts, want_pts) } else { (want_pts, i64::MAX) }
}

/// Whether a decoded `VideoFrame` at `ts` should be copied into WASM memory.
pub fn should_copy_output(ts: i64, min_keep_pts: i64, max_keep_pts: i64) -> bool {
    ts >= min_keep_pts && ts <= max_keep_pts
}

/// Whether a new foreground seek represents active rapid scrubbing (continuous playhead drag).
pub fn is_rapid_scrub(ms_since_last_fg_seek: f64, sample_jump: usize) -> bool {
    ms_since_last_fg_seek < RAPID_SCRUB_WINDOW_MS && sample_jump > 3
}

/// Snapshot of a decoder session when a new request does not lie along its current decode run.
#[derive(Clone, Copy, Debug)]
pub struct PreemptInput {
    pub req_background: bool,
    pub session_background: bool,
    pub session_needs_key: bool,
    pub session_has_target: bool,
    pub session_reached_target: bool,
    pub session_copying: u32,
    pub ms_since_started: f64,
    pub ms_since_output: f64,
    pub ms_since_last_fg_req: f64,
}

/// Whether a non-covering request should wait or immediately restart the decoder at its keyframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreemptDecision {
    KeepWaiting,
    Restart,
}

/// Decide whether a non-covering request may reset and restart the WebCodecs decoder session.
pub fn decide_non_covering_seek(input: PreemptInput) -> PreemptDecision {
    if input.req_background {
        // Thumbnails must never hijack a foreground monitor session or interrupt active scrubbing.
        if !input.session_background && input.ms_since_last_fg_req < FG_COOLDOWN_MS {
            return PreemptDecision::KeepWaiting;
        }
        let fresh = input.ms_since_output < STALE_MS;
        let busy = fresh && (input.session_copying > 0 || (!input.session_needs_key && input.session_has_target && !input.session_reached_target));
        return if busy { PreemptDecision::KeepWaiting } else { PreemptDecision::Restart };
    }

    // Foreground monitor request always preempts a background thumbnail session immediately.
    if input.session_background {
        return PreemptDecision::Restart;
    }

    // Previous foreground target already completed (or session is idle): switch immediately.
    if input.session_needs_key || !input.session_has_target || input.session_reached_target {
        return PreemptDecision::Restart;
    }

    // Still decoding an older foreground target: allow fast decodes to finish and paint,
    // but preempt once past `FG_PREEMPT_MS` or wedged past `STALE_MS`.
    if input.ms_since_output >= STALE_MS || input.ms_since_started >= FG_PREEMPT_MS { PreemptDecision::Restart } else { PreemptDecision::KeepWaiting }
}
