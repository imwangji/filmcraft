//! Native tests for playhead lookahead clip selection and byte-range planning.

#[path = "../../src/lookahead_policy.rs"]
mod policy;

use policy::{
    ClipWindow, ENTRY_PREFETCH_BYTES, HEADER_PREFETCH_BYTES, LOOKAHEAD_WINDOW_S, MAX_UPCOMING_CLIPS, WHOLE_CLIP_PREFETCH_MAX, prefetch_byte_ranges,
    select_upcoming_clips,
};

fn clip(item_id: u64, start: f64, end: f64, src_in: f64, src_dur: f64) -> ClipWindow {
    ClipWindow { item_id, timeline_start_s: start, timeline_end_s: end, source_in_s: src_in, source_out_s: src_in + (end - start), source_duration_s: src_dur }
}

#[test]
fn forward_lookahead_picks_nearest_upcoming_clips_and_skips_active() {
    let clips = vec![
        clip(1, 0.0, 3.0, 0.0, 10.0), // active at playhead=1.5
        clip(2, 3.0, 5.0, 1.0, 10.0), // lead 1.5s
        clip(3, 4.0, 6.0, 2.0, 10.0), // lead 2.5s
        clip(2, 4.2, 5.2, 3.0, 10.0), // duplicate item_id
        clip(4, 4.4, 7.0, 0.5, 10.0), // lead 2.9s
        clip(5, 6.0, 8.0, 0.0, 10.0), // outside 3.0s window
    ];
    let picked = select_upcoming_clips(&clips, 1.5, 1.0, MAX_UPCOMING_CLIPS);
    let ids: Vec<u64> = picked.iter().map(|c| c.item_id).collect();
    assert_eq!(ids, vec![2, 3, 4]);
    assert!(picked.iter().all(|c| c.lead_s > 0.0 && c.lead_s <= LOOKAHEAD_WINDOW_S));
    assert!((picked[0].entry_source_s - 1.0).abs() < 1e-6);
}

#[test]
fn reverse_lookahead_picks_clips_just_before_playhead() {
    let clips = vec![
        clip(1, 0.0, 2.0, 0.0, 10.0),  // too far behind playhead=8.0
        clip(2, 5.5, 7.5, 1.0, 10.0),  // lead 0.5s behind
        clip(3, 4.0, 5.5, 0.0, 10.0),  // lead 2.5s behind
        clip(4, 7.5, 10.0, 0.0, 10.0), // active at playhead=8.0
    ];
    let picked = select_upcoming_clips(&clips, 8.0, -1.0, 3);
    let ids: Vec<u64> = picked.iter().map(|c| c.item_id).collect();
    assert_eq!(ids, vec![2, 3]);
    assert!(picked[0].lead_s < picked[1].lead_s);
}

#[test]
fn byte_ranges_fetch_whole_small_clips_and_head_plus_entry_for_large_clips() {
    let small = WHOLE_CLIP_PREFETCH_MAX - 1024;
    assert_eq!(prefetch_byte_ranges(small, 1.0, 5.0), vec![(0, small)]);

    // Large clip entered near the middle: needs head (moov) + mid entry window.
    let large = 50 << 20;
    let ranges = prefetch_byte_ranges(large, 50.0, 100.0);
    assert_eq!(ranges.len(), 2);
    assert_eq!(ranges[0], (0, HEADER_PREFETCH_BYTES));
    assert!(ranges[1].0 > HEADER_PREFETCH_BYTES);
    assert!(ranges[1].1 <= large);
    assert_eq!(ranges[1].1 - ranges[1].0, ENTRY_PREFETCH_BYTES);

    // Large clip entered near the start merges into one contiguous range from 0.
    let merged = prefetch_byte_ranges(large, 0.0, 100.0);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].0, 0);
    assert_eq!(merged[0].1, ENTRY_PREFETCH_BYTES);
}
