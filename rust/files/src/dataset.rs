//! Visible-dataset filtering (FR-FILE-05).
//!
//! The API supplies the authoritative dataset list from the agent (name, GUID,
//! mountpoint, kind, encryption/keystatus). The broker hides reserved trees,
//! zvols and `.zfs`, hides pool roots unless they back a share, reports locked
//! datasets as locked, refuses unknown lock state, and lets the caller probe
//! each unlocked root with the requesting user's worker.

use serde::{Deserialize, Serialize};

/// Hidden Buddy, VM and app storage component names under a pool.
pub const RESERVED_POOL_COMPONENTS: [&str; 2] = ["vms", "apps"];

/// One dataset record as reported by the agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatasetMeta {
    pub name: String,
    #[serde(default)]
    pub guid: String,
    #[serde(default)]
    pub mountpoint: String,
    /// `filesystem` or `volume`; older payloads omit it (treated as filesystem).
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub encryption: String,
    #[serde(default)]
    pub keystatus: String,
    #[serde(default)]
    pub mounted: bool,
}

/// Lock state derived from encryption/keystatus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
    Unknown,
}

impl DatasetMeta {
    pub fn is_zvol(&self) -> bool {
        matches!(self.kind.as_str(), "volume" | "zvol")
    }

    pub fn is_encrypted(&self) -> bool {
        !self.encryption.is_empty() && self.encryption != "off" && self.encryption != "-"
    }

    pub fn lock_state(&self) -> LockState {
        if !self.is_encrypted() {
            return match self.keystatus.as_str() {
                "" | "-" | "none" => LockState::Unlocked,
                "available" => LockState::Unlocked,
                _ => LockState::Unknown,
            };
        }
        match self.keystatus.as_str() {
            "available" => LockState::Unlocked,
            "unavailable" => LockState::Locked,
            _ => LockState::Unknown,
        }
    }
}

/// The visibility request body accepted by the broker.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibilityRequest {
    pub uid: String,
    #[serde(default)]
    pub datasets: Vec<DatasetMeta>,
    /// Dataset names or mountpoints that are targets of a share.
    #[serde(default)]
    pub share_targets: Vec<String>,
    /// The Buddy receive dataset name (when receive is configured).
    #[serde(default)]
    pub buddy_receive: Option<String>,
}

/// A dataset that survived the static hide/lock filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub dataset: DatasetMeta,
    pub locked: bool,
}

/// A root entry returned to the API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RootEntry {
    pub dataset: String,
    pub guid: String,
    pub mountpoint: String,
    pub locked: bool,
    pub accessible: bool,
}

/// Whether a dataset is hidden by policy (independent of the requesting user).
pub fn hidden_reason(
    meta: &DatasetMeta,
    share_targets: &[String],
    buddy_receive: Option<&str>,
) -> Option<&'static str> {
    if meta.name.trim().is_empty() {
        return Some("empty name");
    }
    if meta.is_zvol() {
        return Some("zvol");
    }
    if meta.name.split('/').any(|p| p == ".zfs" || p == ".naslos")
        || meta
            .mountpoint
            .split('/')
            .any(|p| p == ".zfs" || p == ".naslos")
    {
        return Some(".zfs");
    }
    let parts: Vec<&str> = meta.name.split('/').collect();
    let is_pool_root = parts.len() == 1;
    if is_pool_root {
        if !is_share_target(meta, share_targets) {
            return Some("pool root is not a share target");
        }
        return None;
    }
    if RESERVED_POOL_COMPONENTS.contains(&parts[1]) {
        return Some("reserved pool subtree");
    }
    if let Some(buddy) = buddy_receive.map(str::trim).filter(|b| !b.is_empty()) {
        if meta.name == buddy || meta.name.starts_with(&format!("{buddy}/")) {
            return Some("buddy receive dataset");
        }
    }
    None
}

fn is_share_target(meta: &DatasetMeta, share_targets: &[String]) -> bool {
    let mp = meta.mountpoint.trim_end_matches('/');
    share_targets.iter().any(|target| {
        let t = target.trim().trim_end_matches('/');
        !t.is_empty() && (t == meta.name || (!mp.is_empty() && t == mp))
    })
}

/// Apply the static visibility rules. Returns candidates in input order with
/// unknown lock state removed (no access) and locked datasets marked locked.
pub fn visible_candidates(req: &VisibilityRequest) -> Vec<Candidate> {
    let buddy = req.buddy_receive.as_deref();
    let mut out = Vec::new();
    for meta in &req.datasets {
        if hidden_reason(meta, &req.share_targets, buddy).is_some() {
            continue;
        }
        match meta.lock_state() {
            LockState::Unlocked => out.push(Candidate {
                dataset: meta.clone(),
                locked: false,
            }),
            LockState::Locked => out.push(Candidate {
                dataset: meta.clone(),
                locked: true,
            }),
            LockState::Unknown => {}
        }
    }
    out
}

/// Build the root list given the caller's worker probe results. `can_open` is
/// called only for unlocked candidates; a probe error is treated as no access.
pub fn filter_roots<F>(req: &VisibilityRequest, is_admin: bool, mut can_open: F) -> Vec<RootEntry>
where
    F: FnMut(&str) -> bool,
{
    let mut roots = Vec::new();
    for candidate in visible_candidates(req) {
        if candidate.locked {
            roots.push(RootEntry {
                dataset: candidate.dataset.name,
                guid: candidate.dataset.guid,
                mountpoint: candidate.dataset.mountpoint,
                locked: true,
                accessible: false,
            });
            continue;
        }
        let accessible = can_open(&candidate.dataset.name);
        if !accessible && !is_admin {
            continue;
        }
        roots.push(RootEntry {
            dataset: candidate.dataset.name,
            guid: candidate.dataset.guid,
            mountpoint: candidate.dataset.mountpoint,
            locked: false,
            accessible,
        });
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ds(name: &str, mp: &str, guid: &str) -> DatasetMeta {
        DatasetMeta {
            name: name.into(),
            guid: guid.into(),
            mountpoint: mp.into(),
            kind: "filesystem".into(),
            encryption: "off".into(),
            keystatus: "none".into(),
            mounted: true,
        }
    }

    #[test]
    fn hides_reserved_zvol_and_dot_zfs_datasets() {
        let req = VisibilityRequest {
            uid: "alice".into(),
            datasets: vec![
                ds("tank", "/var/mnt/tank", "g0"),
                ds("tank/data", "/var/mnt/tank/data", "g1"),
                ds("tank/vms", "/var/mnt/tank/vms", "g2"),
                ds("tank/vms/win", "/var/mnt/tank/vms/win", "g3"),
                ds("tank/apps", "/var/mnt/tank/apps", "g4"),
                ds("tank/apps/pvc", "/var/mnt/tank/apps/pvc", "g5"),
                ds("tank/buddy", "/var/mnt/tank/buddy", "g6"),
                ds("tank/buddy/sub", "/var/mnt/tank/buddy/sub", "g7"),
                DatasetMeta {
                    kind: "volume".into(),
                    ..ds("tank/zvol", "", "g8")
                },
                ds("tank/.zfs", "/var/mnt/tank/.zfs", "g9"),
            ],
            share_targets: vec!["/var/mnt/tank".into()],
            buddy_receive: Some("tank/buddy".into()),
        };
        let names: Vec<String> = visible_candidates(&req)
            .into_iter()
            .map(|c| c.dataset.name)
            .collect();
        assert_eq!(names, vec!["tank", "tank/data"]);
    }

    #[test]
    fn pool_root_is_only_listed_when_it_is_a_share_target() {
        let req = VisibilityRequest {
            uid: "alice".into(),
            datasets: vec![ds("tank", "/var/mnt/tank", "g0")],
            share_targets: vec![],
            buddy_receive: None,
        };
        assert!(visible_candidates(&req).is_empty());
        let req2 = VisibilityRequest {
            share_targets: vec!["tank".into()],
            ..req
        };
        assert_eq!(visible_candidates(&req2).len(), 1);
    }

    #[test]
    fn locked_is_shown_locked_and_unknown_has_no_access() {
        let mut locked = ds("tank/enc", "/var/mnt/tank/enc", "g1");
        locked.encryption = "aes-256-gcm".into();
        locked.keystatus = "unavailable".into();
        let mut unknown = ds("tank/weird", "/var/mnt/tank/weird", "g2");
        unknown.encryption = "aes-256-gcm".into();
        unknown.keystatus = "none".into();
        let unlocked = ds("tank/plain", "/var/mnt/tank/plain", "g3");
        let req = VisibilityRequest {
            uid: "alice".into(),
            datasets: vec![locked, unknown, unlocked],
            share_targets: vec![],
            buddy_receive: None,
        };
        let candidates = visible_candidates(&req);
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].locked);
        assert!(!candidates[1].locked);

        let roots = filter_roots(&req, false, |_| true);
        assert_eq!(roots[0].dataset, "tank/enc");
        assert!(roots[0].locked);
        assert!(!roots[0].accessible);
        assert_eq!(roots[1].dataset, "tank/plain");
        assert!(roots[1].accessible);
    }

    #[test]
    fn non_admins_only_see_roots_their_worker_can_open_and_admins_see_flags() {
        let req = VisibilityRequest {
            uid: "alice".into(),
            datasets: vec![
                ds("tank/readable", "/var/mnt/tank/readable", "g1"),
                ds("tank/private", "/var/mnt/tank/private", "g2"),
            ],
            share_targets: vec![],
            buddy_receive: None,
        };
        let non_admin = filter_roots(&req, false, |name| name == "tank/readable");
        assert_eq!(non_admin.len(), 1);
        assert_eq!(non_admin[0].dataset, "tank/readable");

        let admin = filter_roots(&req, true, |name| name == "tank/readable");
        assert_eq!(admin.len(), 2);
        assert!(admin[0].accessible);
        assert!(!admin[1].accessible, "admins get no permission bypass");
    }

    #[test]
    fn nested_datasets_are_separate_roots() {
        let req = VisibilityRequest {
            uid: "alice".into(),
            datasets: vec![
                ds("tank/parent", "/var/mnt/tank/parent", "g1"),
                ds("tank/parent/child", "/var/mnt/tank/parent/child", "g2"),
            ],
            share_targets: vec![],
            buddy_receive: None,
        };
        let roots = filter_roots(&req, false, |_| true);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].guid, "g1");
        assert_eq!(roots[1].guid, "g2");
    }
}
