//! Native tests for the WebCodecs hardware `VideoDecoder` LRU pool policy.

#[path = "../../src/decoder_pool.rs"]
mod pool;

use pool::{DecoderLru, HARD_ACTIVE_DECODERS, MAX_ACTIVE_DECODERS, MAX_BG_CONCURRENT_DECODERS, can_spawn_background_decoder};

#[test]
fn evicts_least_recently_used_idle_decoders_down_to_soft_limit() {
    let mut lru = DecoderLru::default();
    for id in 1..=14 {
        lru.touch(id);
    }
    // Refresh id 1 and 2 so 3..6 become the oldest.
    lru.touch(1);
    lru.touch(2);

    let victims = lru.evict_candidates(14, MAX_ACTIVE_DECODERS, HARD_ACTIVE_DECODERS, |_| false);
    assert_eq!(victims, vec![3, 4, 5, 6]);
    assert_eq!(lru.len(), MAX_ACTIVE_DECODERS);
}

#[test]
fn skips_busy_decoders_under_hard_limit_and_enforces_hard_ceiling() {
    let mut lru = DecoderLru::default();
    for id in 1..=12 {
        lru.touch(id);
    }
    // 1..=11 are busy; only 12 is keep_id -> under hard limit (14), busy decoders are spared.
    let spared = lru.evict_candidates(12, MAX_ACTIVE_DECODERS, HARD_ACTIVE_DECODERS, |id| id != 12);
    assert!(spared.is_empty());
    assert_eq!(lru.len(), 12);

    // Add more until past the hard limit (14): oldest busy decoders must be evicted.
    for id in 13..=17 {
        lru.touch(id);
    }
    let forced = lru.evict_candidates(17, MAX_ACTIVE_DECODERS, HARD_ACTIVE_DECODERS, |_| true);
    assert_eq!(forced, vec![1, 2, 3]);
    assert_eq!(lru.len(), HARD_ACTIVE_DECODERS);
}

#[test]
fn never_evicts_the_requested_keep_id() {
    let mut lru = DecoderLru::default();
    lru.touch(1);
    lru.touch(2);
    let victims = lru.evict_candidates(1, 1, 1, |_| false);
    assert_eq!(victims, vec![2]);
    assert_eq!(lru.len(), 1);
    lru.remove(1);
    assert_eq!(lru.len(), 0);
    assert!(lru.is_empty());
}

#[test]
fn background_thumbnails_defer_instead_of_thrashing_busy_decoders() {
    assert!(can_spawn_background_decoder(0, 0));
    assert!(can_spawn_background_decoder(3, 3));
    assert!(!can_spawn_background_decoder(MAX_BG_CONCURRENT_DECODERS, MAX_BG_CONCURRENT_DECODERS));
    assert!(!can_spawn_background_decoder(MAX_ACTIVE_DECODERS, MAX_ACTIVE_DECODERS));
    // Once busy decoders finish and become idle, a new background thumbnail can reuse an idle slot.
    assert!(can_spawn_background_decoder(MAX_ACTIVE_DECODERS, 2));
}
