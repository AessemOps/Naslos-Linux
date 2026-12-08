//! The F1 finding: a seeded Buddy receive path can be refused silently.
//!
//! The 0.7.79 upgrade seed copied the old `receiveHostPath`, which sits under a
//! share. `apply_receive_setting` then refuses it (`buddy_store_conflict`) and
//! receive stays 503 with only a log line, so the operator sees an enabled
//! switch and no explanation.
//!
//! This module computes the same refusal without the agent, from the saved
//! receive path and the live share/dataset registries, so the settings and
//! status APIs can surface the reason and the UI can prompt for another
//! dataset. It never mutates anything.

use crate::node_settings::BuddySettings;
use crate::state::AppState;

/// Why the configured receive dataset is currently refused, or `None` when
/// there is nothing to report (receive disabled, no path saved, or no conflict).
///
/// It only inspects the *host* mountpoint the seed recorded. A dataset name
/// without a host path is resolved by the agent on the next reconcile, so there
/// is nothing local to judge.
pub fn receive_refusal(state: &AppState, buddy: &BuddySettings) -> Option<String> {
    if !buddy.receive_enabled {
        return None;
    }
    let host_path = buddy.receive_host_path.trim();
    if host_path.is_empty() {
        return None;
    }

    let shares = {
        let manager = state.shares.lock().unwrap();
        // An unproven registry must never be read as "no shares"; stay silent
        // rather than report a false all-clear.
        if !manager.loaded() {
            return None;
        }
        manager
            .list()
            .iter()
            .map(|share| (share.name.clone(), share.path.clone()))
            .collect::<Vec<(String, String)>>()
    };
    // The registry lists *host* mountpoints for managed datasets, so it is the
    // right source here; the share list already covers a mounted dataset that
    // is also exported.
    if !state.datasets_registry.loaded() {
        // Still check shares, which is the exact F1 seed case.
        return crate::datasets::buddy_store_conflict(&[], &shares, host_path);
    }
    crate::datasets::buddy_store_conflict(&state.datasets_registry.list(), &shares, host_path)
}

#[cfg(test)]
mod tests {
    use super::receive_refusal;
    use crate::node_settings::BuddySettings;
    use crate::shares::CreateShareRequest;
    use crate::state::AppState;
    use std::sync::Arc;

    fn state_with_share(path: &str) -> Arc<AppState> {
        let state = AppState::for_test("test-secret");
        // Store::new("") is "loaded" (no file); the share manager is too.
        state
            .shares
            .lock()
            .unwrap()
            .create(&CreateShareRequest {
                name: "media".into(),
                path: path.into(),
                protocol: crate::shares::Protocol::Smb,
                ..Default::default()
            })
            .unwrap();
        Arc::new(state)
    }

    fn enabled_at(host_path: &str) -> BuddySettings {
        BuddySettings {
            receive_enabled: true,
            receive_dataset: String::new(),
            receive_host_path: host_path.into(),
            receive_path: String::new(),
        }
    }

    #[test]
    fn the_seeded_share_backed_path_reports_the_refusal_reason() {
        let state = state_with_share("/var/mnt/tank/media");
        let reason = receive_refusal(&state, &enabled_at("/var/mnt/tank/media/naslos-buddy"))
            .expect("a path under a share must be refused");
        assert!(reason.contains("share"), "{reason}");
        assert!(reason.contains("media"), "{reason}");
    }

    #[test]
    fn a_path_outside_every_share_is_not_refused() {
        let state = state_with_share("/var/mnt/tank/media");
        assert!(receive_refusal(&state, &enabled_at("/var/mnt/tank/naslos-buddy")).is_none());
    }

    #[test]
    fn a_disabled_receiver_or_an_empty_path_is_never_refused() {
        let state = state_with_share("/var/mnt/tank/media");
        let mut disabled = enabled_at("/var/mnt/tank/media/naslos-buddy");
        disabled.receive_enabled = false;
        assert!(receive_refusal(&state, &disabled).is_none());
        assert!(receive_refusal(&state, &enabled_at("")).is_none());
    }
}
