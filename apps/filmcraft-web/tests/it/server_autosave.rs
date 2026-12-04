//! Native unit tests for automatic server project saving policy.

#[path = "../../src/server_autosave.rs"]
mod policy;

use policy::{DEBOUNCE_SECS, MAX_WAIT_SECS, RETRY_SECS, ServerAutosavePolicy, ServerSaveAction};

const P1: &str = "/server-projects/proj-1/Demo.fcproj";
const P2: &str = "/server-projects/proj-2/Other.fcproj";

#[test]
fn clean_or_non_server_projects_never_trigger_save() {
    let mut p = ServerAutosavePolicy::default();
    assert_eq!(p.tick(1.0, None, 5, 1), ServerSaveAction::Nothing);
    assert_eq!(p.tick(2.0, Some(P1), 5, 5), ServerSaveAction::Nothing);
}

#[test]
fn debounces_edits_and_caps_continuous_editing_at_max_wait() {
    let mut p = ServerAutosavePolicy::default();
    assert!(matches!(p.tick(10.0, Some(P1), 2, 1), ServerSaveAction::WakeAfter(w) if (w - DEBOUNCE_SECS).abs() < 0.01));
    // Another edit resets the debounce timer.
    assert!(matches!(p.tick(10.8, Some(P1), 3, 1), ServerSaveAction::WakeAfter(w) if (w - DEBOUNCE_SECS).abs() < 0.01));
    // Continuous edits keep pushing debounce, until MAX_WAIT_SECS forces a save.
    assert!(matches!(p.tick(11.8, Some(P1), 4, 1), ServerSaveAction::WakeAfter(_)));
    assert!(matches!(p.tick(12.8, Some(P1), 5, 1), ServerSaveAction::WakeAfter(_)));
    assert_eq!(p.tick(10.0 + MAX_WAIT_SECS + 0.01, Some(P1), 6, 1), ServerSaveAction::Save { revision: 6 });
    // Single-flight: no second save while rev 6 is in flight.
    assert_eq!(p.tick(15.0, Some(P1), 7, 1), ServerSaveAction::Nothing);
    // Once rev 6 succeeds, rev 7 is still dirty and gets scheduled.
    p.finished(P1, 6, true, 15.1);
    assert!(matches!(p.tick(15.2, Some(P1), 7, 6), ServerSaveAction::WakeAfter(_)));
    assert_eq!(p.tick(15.2 + DEBOUNCE_SECS + 0.05, Some(P1), 7, 6), ServerSaveAction::Save { revision: 7 });
}

#[test]
fn immediate_flush_and_failure_retry_work() {
    let mut p = ServerAutosavePolicy::default();
    assert!(matches!(p.tick(1.0, Some(P1), 2, 1), ServerSaveAction::WakeAfter(_)));
    p.request_flush_now();
    assert_eq!(p.tick(1.05, Some(P1), 2, 1), ServerSaveAction::Save { revision: 2 });

    p.finished(P1, 2, false, 1.5);
    assert!(matches!(p.tick(2.0, Some(P1), 2, 1), ServerSaveAction::WakeAfter(w) if (w - (RETRY_SECS - 0.5)).abs() < 0.05));
    assert_eq!(p.tick(1.5 + RETRY_SECS + 0.05, Some(P1), 2, 1), ServerSaveAction::Save { revision: 2 });
}

#[test]
fn switching_projects_resets_state_and_ignores_stale_completion() {
    let mut p = ServerAutosavePolicy::default();
    p.request_flush_now();
    assert_eq!(p.tick(1.0, Some(P1), 2, 1), ServerSaveAction::Save { revision: 2 });
    // Switch to P2 while P1's save is still in flight.
    assert_eq!(p.tick(1.2, Some(P2), 1, 1), ServerSaveAction::Nothing);
    // Late completion for P1 does not affect P2.
    p.finished(P1, 2, false, 1.3);
    assert!(matches!(p.tick(1.4, Some(P2), 2, 1), ServerSaveAction::WakeAfter(w) if (w - DEBOUNCE_SECS).abs() < 0.01));
}
