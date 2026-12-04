//! Native unit tests for WebCodecs scrubbing and foreground/background scheduling policy.

#[path = "../../src/scrub_policy.rs"]
mod policy;

use policy::{
    FG_COOLDOWN_MS, FG_PREEMPT_MS, PLAYBACK_LOOKAHEAD, PreemptDecision, PreemptInput, SCRUB_NO_BFRAME_LOOKAHEAD, STALE_MS, decide_non_covering_seek,
    has_bframe_reordering, is_rapid_scrub, keep_window, seek_feed_limit, should_copy_output,
};

#[test]
fn detects_bframe_reordering_from_pts_order() {
    assert!(!has_bframe_reordering([0, 1000, 2000, 3000, 4000]));
    assert!(has_bframe_reordering([0, 3000, 1000, 2000, 4000]));
    assert!(!has_bframe_reordering([]));
}

#[test]
fn limits_lookahead_for_no_bframe_seeks_but_preserves_playback_and_bframes() {
    assert_eq!(seek_feed_limit(10, 100, false, false), 10 + SCRUB_NO_BFRAME_LOOKAHEAD);
    assert_eq!(seek_feed_limit(10, 100, true, false), 10 + PLAYBACK_LOOKAHEAD);
    assert_eq!(seek_feed_limit(10, 100, false, true), 10 + PLAYBACK_LOOKAHEAD);
    assert_eq!(seek_feed_limit(99, 100, false, false), 99);
    assert_eq!(seek_feed_limit(0, 0, false, false), 0);
}

#[test]
fn skips_intermediate_gop_frames_and_tightens_window_during_rapid_scrub() {
    let (min_norm, max_norm) = keep_window(10_000, false);
    assert!(!should_copy_output(9_000, min_norm, max_norm));
    assert!(should_copy_output(10_000, min_norm, max_norm));
    assert!(should_copy_output(11_000, min_norm, max_norm));

    let (min_rapid, max_rapid) = keep_window(10_000, true);
    assert!(!should_copy_output(9_000, min_rapid, max_rapid));
    assert!(should_copy_output(10_000, min_rapid, max_rapid));
    assert!(!should_copy_output(11_000, min_rapid, max_rapid));

    assert!(is_rapid_scrub(50.0, 20));
    assert!(!is_rapid_scrub(50.0, 1));
    assert!(!is_rapid_scrub(500.0, 20));
}

#[test]
fn foreground_preempts_thumbnails_and_thumbnails_yield_during_fg_cooldown() {
    let bg_while_fg_recent = PreemptInput {
        req_background: true,
        session_background: false,
        session_needs_key: false,
        session_has_target: false,
        session_reached_target: true,
        session_copying: 0,
        ms_since_started: 500.0,
        ms_since_output: 500.0,
        ms_since_last_fg_req: FG_COOLDOWN_MS - 10.0,
    };
    assert_eq!(decide_non_covering_seek(bg_while_fg_recent), PreemptDecision::KeepWaiting);

    let bg_after_cooldown = PreemptInput { ms_since_last_fg_req: FG_COOLDOWN_MS + 10.0, ..bg_while_fg_recent };
    assert_eq!(decide_non_covering_seek(bg_after_cooldown), PreemptDecision::Restart);

    let fg_over_busy_bg = PreemptInput {
        req_background: false,
        session_background: true,
        session_needs_key: false,
        session_has_target: true,
        session_reached_target: false,
        session_copying: 3,
        ms_since_started: 5.0,
        ms_since_output: 2.0,
        ms_since_last_fg_req: 1000.0,
    };
    assert_eq!(decide_non_covering_seek(fg_over_busy_bg), PreemptDecision::Restart);
}

#[test]
fn foreground_avoids_livelock_on_fast_decode_but_preempts_slow_targets() {
    let fast_in_flight = PreemptInput {
        req_background: false,
        session_background: false,
        session_needs_key: false,
        session_has_target: true,
        session_reached_target: false,
        session_copying: 1,
        ms_since_started: 12.0,
        ms_since_output: 5.0,
        ms_since_last_fg_req: 12.0,
    };
    assert_eq!(decide_non_covering_seek(fast_in_flight), PreemptDecision::KeepWaiting);

    let slow_in_flight = PreemptInput { ms_since_started: FG_PREEMPT_MS + 1.0, ..fast_in_flight };
    assert_eq!(decide_non_covering_seek(slow_in_flight), PreemptDecision::Restart);

    let already_reached = PreemptInput { session_reached_target: true, ..fast_in_flight };
    assert_eq!(decide_non_covering_seek(already_reached), PreemptDecision::Restart);

    let wedged = PreemptInput { ms_since_output: STALE_MS + 1.0, ..fast_in_flight };
    assert_eq!(decide_non_covering_seek(wedged), PreemptDecision::Restart);
}
