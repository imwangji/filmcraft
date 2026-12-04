//! Pure automatic server-project saving policy for MAJI TV.
//!
//! Kept target-independent so native host unit tests exercise the exact scheduling
//! logic used by `server_storage.rs` on `wasm32`.

/// Wait this long (seconds) after the latest edit before auto-saving to the server.
pub const DEBOUNCE_SECS: f64 = 1.2;
/// Flush at least every this many seconds during continuous editing (e.g. long drags).
pub const MAX_WAIT_SECS: f64 = 4.0;
/// Wait this long (seconds) before retrying after a transient server save failure.
pub const RETRY_SECS: f64 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ServerSaveAction {
    Nothing,
    WakeAfter(f64),
    Save { revision: u64 },
}

/// Debounced, single-flight auto-save scheduler for an active `/server-projects/<id>/...` document.
#[derive(Debug, Default)]
pub struct ServerAutosavePolicy {
    active_path: Option<String>,
    last_seen_rev: u64,
    dirty_since: Option<f64>,
    last_change: Option<f64>,
    in_flight_rev: Option<u64>,
    retry_at: Option<f64>,
    flush_requested: bool,
}

impl ServerAutosavePolicy {
    /// Request an immediate save on the next tick (e.g. right after media import or proxy attach).
    pub fn request_flush_now(&mut self) {
        self.flush_requested = true;
    }

    /// Notify the scheduler that an in-flight `PUT` completed.
    pub fn finished(&mut self, path: &str, saved_rev: u64, ok: bool, now: f64) {
        if self.active_path.as_deref() != Some(path) {
            return;
        }
        if self.in_flight_rev == Some(saved_rev) {
            self.in_flight_rev = None;
        }
        if ok {
            self.retry_at = None;
            self.dirty_since = None;
            self.last_change = None;
        } else {
            self.retry_at = Some(now + RETRY_SECS);
        }
    }

    /// Evaluate what action to take at monotonic time `now` (seconds) for the open document.
    pub fn tick(&mut self, now: f64, server_path: Option<&str>, revision: u64, saved_revision: u64) -> ServerSaveAction {
        let Some(path) = server_path else {
            self.reset();
            return ServerSaveAction::Nothing;
        };
        if self.active_path.as_deref() != Some(path) {
            let preserve_flush = self.active_path.is_none() && self.flush_requested;
            self.reset();
            self.active_path = Some(path.to_owned());
            self.last_seen_rev = revision;
            self.flush_requested = preserve_flush;
        }
        if revision == saved_revision {
            self.dirty_since = None;
            self.last_change = None;
            self.retry_at = None;
            self.flush_requested = false;
            self.last_seen_rev = revision;
            return ServerSaveAction::Nothing;
        }
        if revision != self.last_seen_rev || self.dirty_since.is_none() {
            self.last_seen_rev = revision;
            self.last_change = Some(now);
            if self.dirty_since.is_none() {
                self.dirty_since = Some(now);
            }
        }
        if self.in_flight_rev.is_some() {
            return ServerSaveAction::Nothing;
        }
        if let Some(retry_at) = self.retry_at
            && !self.flush_requested
            && now < retry_at
        {
            return ServerSaveAction::WakeAfter((retry_at - now).max(0.05));
        }
        let dirty_since = self.dirty_since.unwrap_or(now);
        let last_change = self.last_change.unwrap_or(now);
        let deadline = (last_change + DEBOUNCE_SECS).min(dirty_since + MAX_WAIT_SECS);
        if self.flush_requested || now >= deadline {
            self.flush_requested = false;
            self.in_flight_rev = Some(revision);
            return ServerSaveAction::Save { revision };
        }
        ServerSaveAction::WakeAfter((deadline - now).max(0.05))
    }

    fn reset(&mut self) {
        self.active_path = None;
        self.last_seen_rev = 0;
        self.dirty_since = None;
        self.last_change = None;
        self.in_flight_rev = None;
        self.retry_at = None;
        self.flush_requested = false;
    }
}
