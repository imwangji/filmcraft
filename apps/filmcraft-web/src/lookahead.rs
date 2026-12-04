//! Playhead lookahead pre-warmer for fragmented timelines in the browser.
//!
//! While playing or after a seek, inspects upcoming video clips within
//! [`crate::lookahead_policy::LOOKAHEAD_WINDOW_S`] seconds, prefetches their container index
//! (`moov`) and entry bytes (preferring attached 720p proxies when Fluent mode is enabled),
//! and warms their WebCodecs decoder so cuts between distinct short clips stay seamless.

use std::collections::HashMap;

use filmcraft_engine::project::{ItemId, MediaRef};
use filmcraft_media::FrameRequest;
use filmcraft_time::Tick;
use filmcraft_ui_egui::FilmcraftApp;
use wasm_bindgen_futures::spawn_local;

use crate::fs;
use crate::import::on_ui;
use crate::lookahead_policy::{ClipWindow, MAX_UPCOMING_CLIPS, prefetch_byte_ranges, select_upcoming_clips};

/// Minimum interval between timeline lookahead scans (milliseconds).
const MIN_POLL_INTERVAL_MS: f64 = 150.0;

/// Cooldown before re-warming the exact same `(path, entry_chunk)` (milliseconds).
const REWARM_COOLDOWN_MS: f64 = 15_000.0;

/// Per-session lookahead state driven from [`crate::WebApp::logic`].
pub struct Lookahead {
    clock: web_time::Instant,
    last_scan_ms: f64,
    warmed: HashMap<(String, u64), f64>,
    last_epoch: u64,
}

impl Default for Lookahead {
    fn default() -> Self {
        Self { clock: web_time::Instant::now(), last_scan_ms: -MIN_POLL_INTERVAL_MS, warmed: HashMap::new(), last_epoch: 0 }
    }
}

impl Lookahead {
    /// Scan upcoming timeline clips at a throttled cadence and kick background byte/decoder pre-warming.
    pub fn tick(&mut self, app: &FilmcraftApp) {
        if app.awaiting_project() || app.session.project.items.is_empty() {
            return;
        }
        let now_ms = self.clock.elapsed().as_secs_f64() * 1000.0;
        if now_ms - self.last_scan_ms < MIN_POLL_INTERVAL_MS {
            return;
        }
        self.last_scan_ms = now_ms;

        if self.last_epoch != app.session.document_epoch {
            self.last_epoch = app.session.document_epoch;
            self.warmed.clear();
        }
        self.warmed.retain(|_, ts| now_ms - *ts < REWARM_COOLDOWN_MS);

        // Never compete with active playback or original-caching network reads.
        if fs::inflight() >= 4 {
            return;
        }
        let Some(seq) = app.session.active_sequence() else {
            return;
        };

        let mut clips = Vec::new();
        for track in &seq.video_tracks {
            if !track.enabled || track.muted {
                continue;
            }
            for clip in &track.items {
                if !clip.enabled {
                    continue;
                }
                let Some(item) = app.session.project.item(clip.item) else { continue };
                let Some(media) = item.as_media() else { continue };
                if !media.info.has_video() {
                    continue;
                }
                clips.push(ClipWindow {
                    item_id: clip.item.0,
                    timeline_start_s: clip.start.seconds(),
                    timeline_end_s: clip.end().seconds(),
                    source_in_s: clip.source_in.seconds(),
                    source_out_s: clip.source_out().seconds(),
                    source_duration_s: media.info.duration.seconds(),
                });
            }
        }
        if clips.is_empty() {
            return;
        }

        let playhead_s = app.session.playhead().seconds();
        let speed = if app.playback.playing { app.playback.speed } else { 1.0 };
        let upcoming = select_upcoming_clips(&clips, playhead_s, speed, MAX_UPCOMING_CLIPS);
        let use_proxies = app.session.prefs.media.enable_proxies;
        let epoch = app.session.document_epoch;

        for next in upcoming {
            let Some(item) = app.session.project.item(ItemId(next.item_id)) else { continue };
            let Some(media) = item.as_media() else { continue };
            let path = if use_proxies && let Some(MediaRef::File { path }) = &media.proxy {
                path.clone()
            } else if let MediaRef::File { path } = &media.media {
                path.clone()
            } else {
                continue;
            };
            let Some(size) = fs::size_of(&path) else { continue };
            let ranges = prefetch_byte_ranges(size, next.entry_source_s, next.source_duration_s);
            let Some(&(first_start, _)) = ranges.last() else { continue };
            let key = (path.clone(), first_start / fs::CHUNK);
            if self.warmed.contains_key(&key) {
                continue;
            }
            self.warmed.insert(key, now_ms);
            let item_id = next.item_id;
            let entry_tick = Tick::from_seconds_f64(next.entry_source_s);
            spawn_local(async move {
                for (a, b) in ranges {
                    fs::prefetch(&path, a, b).await;
                }
                let _ = on_ui(move |w, _| {
                    if w.app.session.document_epoch != epoch || w.app.awaiting_project() {
                        return;
                    }
                    if let Some(src) = w.app.session.media.source_for(&w.app.session.project, ItemId(item_id), &*w.app.session.services) {
                        let _ = src.video_frame(FrameRequest { time: entry_tick, scale: 1.0 });
                    }
                })
                .await;
            });
        }
    }
}
