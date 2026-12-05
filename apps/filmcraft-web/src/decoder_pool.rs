//! Bounded LRU eviction policy for active browser WebCodecs `VideoDecoder` sessions.
//!
//! Pure logic with no browser dependencies so it is tested natively in `tests/it/decoder_pool.rs`.
//! Chrome and GPU drivers cap simultaneous hardware `VideoDecoder` instances (typically 16–32),
//! and each open `WcSource` can retain up to 40 decoded frames. Keeping at most
//! [`MAX_ACTIVE_DECODERS`] decoders warm prevents fragmented timelines with 50–200+ distinct clips
//! from exhausting GPU decoder slots or WASM memory.

use std::collections::HashMap;

/// Target cap of simultaneously active hardware `VideoDecoder` sessions.
pub const MAX_ACTIVE_DECODERS: usize = 10;

/// Absolute ceiling enforced even if every other active decoder is mid-frame.
pub const HARD_ACTIVE_DECODERS: usize = 14;

/// Maximum number of concurrently busy decoders allowed before new background thumbnail requests
/// defer instead of spawning/evicting additional hardware `VideoDecoder` sessions.
pub const MAX_BG_CONCURRENT_DECODERS: usize = 4;

/// Whether a background (thumbnail) request for a clip without an active session may spawn a new
/// hardware `VideoDecoder`, or should wait so active decodes finish instead of thrashing the pool.
pub fn can_spawn_background_decoder(active_total: usize, busy_count: usize) -> bool {
    if busy_count >= MAX_BG_CONCURRENT_DECODERS {
        return false;
    }
    if active_total >= MAX_ACTIVE_DECODERS && busy_count >= active_total {
        return false;
    }
    true
}

/// Tracks recency of active decoder session IDs and selects eviction victims.
#[derive(Debug, Default)]
pub struct DecoderLru {
    clock: u64,
    last_used: HashMap<u32, u64>,
}

impl DecoderLru {
    /// Record that decoder `id` was just used (cache hit or decode drive).
    pub fn touch(&mut self, id: u32) {
        self.clock = self.clock.saturating_add(1);
        self.last_used.insert(id, self.clock);
    }

    /// Remove `id` from tracking (e.g. when the source is dropped or evicted).
    pub fn remove(&mut self, id: u32) {
        self.last_used.remove(&id);
    }

    /// Number of tracked active decoders.
    pub fn len(&self) -> usize {
        self.last_used.len()
    }

    /// Whether no decoders are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.last_used.is_empty()
    }

    /// Choose least-recently-used decoder IDs to evict so the active count stays bounded.
    ///
    /// - Never evicts `keep_id`.
    /// - Down to `soft_limit`, prefers evicting idle (`!is_busy(id)`) decoders so active decode
    ///   work is never interrupted unnecessarily.
    /// - Above `hard_limit`, evicts the oldest non-`keep_id` decoder even if busy, preventing
    ///   unbounded slot/memory growth under heavy multi-track or thumbnail bursts.
    pub fn evict_candidates(&mut self, keep_id: u32, soft_limit: usize, hard_limit: usize, mut is_busy: impl FnMut(u32) -> bool) -> Vec<u32> {
        let soft = soft_limit.max(1);
        let hard = hard_limit.max(soft);
        let mut victims = Vec::new();

        while self.last_used.len() > soft {
            let idle_victim = self.last_used.iter().filter(|&(&id, _)| id != keep_id && !is_busy(id)).min_by_key(|&(&id, &t)| (t, id)).map(|(&id, _)| id);

            let victim = match idle_victim {
                Some(id) => Some(id),
                None if self.last_used.len() > hard => {
                    self.last_used.iter().filter(|&(&id, _)| id != keep_id).min_by_key(|&(&id, &t)| (t, id)).map(|(&id, _)| id)
                }
                None => None,
            };

            let Some(id) = victim else { break };
            self.last_used.remove(&id);
            victims.push(id);
        }
        victims
    }
}
