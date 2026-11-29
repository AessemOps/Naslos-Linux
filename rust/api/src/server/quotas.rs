//! Per-user and per-group ZFS quotas (FR-QUO).
//!
//! The Talos host and the privileged agent have no NSS/LDAP name resolution, so
//! the agent only ever sets and reads quotas by numeric POSIX id:
//! `zfs set userquota@<uid>=<bytes>`, `groupquota@<gid>` and
//! `zfs userspace`/`groupspace -Hp -n`. This module resolves an operator's
//! LDAP name to that numeric id (and back for display), refuses an unknown
//! name, root and ids in the node's system range, and pushes the numeric
//! operation to the agent.
//!
//! Dataset names contain `/`, so the dataset travels in the query
//! (`?dataset=<pool>/<name>`): a second catch-all path would be shadowed by the
//! owner router's `/api/{*rest}` fallback. Names are never placed in argv.

use crate::json;
use crate::logsafe;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// The lowest POSIX id a quota may target (mirrors the agent).
pub const MIN_QUOTA_ID: u32 = 1000;

/// Which POSIX space a quota belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaKind {
    User,
    Group,
}

impl QuotaKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
        }
    }
}

// ---- Pure helpers --------------------------------------------------------

/// Parse a human size (`10G`, `1.5T`, `4096`) into bytes. Only whole bytes are
/// accepted; `0` and a fractional byte count are refused so a typo cannot set
/// an unintended quota.
pub fn parse_human_size(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("quota size is required (for example 10G)".into());
    }
    let (number, unit) = match s.as_bytes().last() {
        Some(b'K') => (&s[..s.len() - 1], 1024u64),
        Some(b'M') => (&s[..s.len() - 1], 1024u64.pow(2)),
        Some(b'G') => (&s[..s.len() - 1], 1024u64.pow(3)),
        Some(b'T') => (&s[..s.len() - 1], 1024u64.pow(4)),
        Some(b'P') => (&s[..s.len() - 1], 1024u64.pow(5)),
        Some(b'E') => (&s[..s.len() - 1], 1024u64.pow(6)),
        _ => (s, 1),
    };
    if number.is_empty()
        || !number.as_bytes()[0].is_ascii_digit()
        || !number.chars().all(|c| c.is_ascii_digit() || c == '.')
        || number.matches('.').count() > 1
    {
        return Err(format!(
            "invalid quota size {raw:?}: use a size such as 10G"
        ));
    }
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid quota size {raw:?}: use a size such as 10G"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err("quota size must be greater than zero".into());
    }
    let bytes = value * unit as f64;
    if bytes >= i64::MAX as f64 {
        return Err(format!("quota size {raw:?} is too large"));
    }
    if bytes.fract() != 0.0 {
        return Err(format!(
            "invalid quota size {raw:?}: a quota must be a whole number of bytes"
        ));
    }
    Ok(bytes as u64)
}

/// Refuse any id a quota must never target.
pub fn validate_quota_id(id: u32) -> Result<(), String> {
    if id == 0 {
        return Err("a quota cannot target root (id 0)".into());
    }
    if id < MIN_QUOTA_ID {
        return Err(format!(
            "id {id} is in the node's system range (below {MIN_QUOTA_ID}); pick a directory identity"
        ));
    }
    Ok(())
}

/// A directory snapshot used to resolve ids <-> names.
#[derive(Debug, Clone, Default)]
pub struct IdentityIndex {
    /// uid -> name (unique; a duplicate is refused).
    pub users: HashMap<u32, String>,
    /// gid -> display name (the first name wins a hash collision).
    pub groups: HashMap<u32, String>,
    /// lowercased group name -> gid, so every member of a collision still
    /// resolves to the shared numeric gid.
    pub group_names: HashMap<String, u32>,
}

impl IdentityIndex {
    /// Build the index.
    ///
    /// Two users sharing a `uidNumber` is a directory bug and fails loudly
    /// (which uid would the quota apply to?). A group gid is the stable hash of
    /// the group name, so two names can collide: the first name keeps the id
    /// and the later collision is logged rather than blocking the page, because
    /// on the node the two names really do share one numeric quota anyway.
    pub fn new(users: &[(String, u32)], groups: &[(String, u32)]) -> Result<Self, String> {
        let mut index = Self::default();
        for (name, id) in users {
            if let Some(previous) = index.users.insert(*id, name.clone()) {
                if previous != *name {
                    return Err(format!(
                        "two directory users ({previous} and {name}) share POSIX id {id}; fix the directory before managing quotas"
                    ));
                }
            }
        }
        for (name, id) in groups {
            index.group_names.insert(name.trim().to_lowercase(), *id);
            if let Some(previous) = index.groups.insert(*id, name.clone()) {
                if previous != *name {
                    tracing::warn!(
                        "group {} and {} share gid {id}; a numeric quota applies to both",
                        logsafe::field(&previous),
                        logsafe::field(name)
                    );
                    // Keep the first name so display is stable.
                    index.groups.insert(*id, previous);
                }
            }
        }
        Ok(index)
    }

    /// Resolve a name to its numeric id for the given space.
    pub fn id_for(&self, kind: QuotaKind, name: &str) -> Option<u32> {
        let wanted = name.trim().to_lowercase();
        match kind {
            QuotaKind::User => self
                .users
                .iter()
                .find(|(_, value)| value.to_lowercase() == wanted)
                .map(|(id, _)| *id),
            QuotaKind::Group => self.group_names.get(&wanted).copied(),
        }
    }

    /// The display name for an id, if the directory still has it.
    pub fn name_for(&self, kind: QuotaKind, id: u32) -> Option<String> {
        let table = match kind {
            QuotaKind::User => &self.users,
            QuotaKind::Group => &self.groups,
        };
        table.get(&id).cloned()
    }
}

/// One id's quota row in the API response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaRow {
    pub id: u32,
    /// The directory name, or a `uid:<id>`/`gid:<id>` placeholder when the id
    /// no longer resolves (a stale quota still needs to be clearable).
    pub name: String,
    pub known: bool,
    pub used_bytes: u64,
    pub quota_bytes: Option<u64>,
    pub used: String,
    pub quota: Option<String>,
}

/// Merge the agent's numeric rows with directory names.
pub fn decorate_rows(
    index: &IdentityIndex,
    kind: QuotaKind,
    rows: &[crate::agent::QuotaEntry],
) -> Vec<QuotaRow> {
    let mut out: Vec<QuotaRow> = rows
        .iter()
        .filter(|row| row.id >= MIN_QUOTA_ID)
        .map(|row| {
            let name = index.name_for(kind, row.id);
            QuotaRow {
                id: row.id,
                name: name
                    .clone()
                    .unwrap_or_else(|| format!("{}:{}", kind.as_str(), row.id)),
                known: name.is_some(),
                used_bytes: row.used_bytes,
                quota_bytes: row.quota_bytes,
                used: human_bytes(row.used_bytes),
                quota: row.quota_bytes.map(human_bytes),
            }
        })
        .collect();
    out.sort_by_key(|a| a.id);
    out
}

/// `humanBytes` (binary units, one decimal below 10), matching the agent.
pub fn human_bytes(n: u64) -> String {
    const UNIT: u64 = 1024;
    if n < UNIT {
        return format!("{n}B");
    }
    let units = ['K', 'M', 'G', 'T', 'P', 'E'];
    let mut value = n as f64;
    let mut i: i32 = -1;
    while value >= UNIT as f64 && i < units.len() as i32 - 1 {
        value /= UNIT as f64;
        i += 1;
    }
    let unit = units[i.max(0) as usize];
    if value < 10.0 {
        format!("{value:.1}{unit}")
    } else {
        format!("{value:.0}{unit}")
    }
}

// ---- Handlers ------------------------------------------------------------

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

fn identity_unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": "Identity/LDAP is not configured; quotas need directory names" }),
    )
}

fn agent_unavailable() -> Response {
    json(
        StatusCode::BAD_GATEWAY,
        serde_json::json!({ "error": "agent client not configured" }),
    )
}

/// Build the id/name index from LDAP. Groups use the node's stable per-name gid
/// (the same function the extrausers group file is rendered from).
#[allow(clippy::result_large_err)]
async fn identity_index(state: &AppState) -> Result<IdentityIndex, Response> {
    let Some(identity) = state.identity.clone() else {
        return Err(identity_unavailable());
    };
    let people = identity.list_posix_people().await.map_err(|e| {
        json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("reading directory users: {e}") }),
        )
    })?;
    let groups = identity.list_groups().await.map_err(|e| {
        json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("reading directory groups: {e}") }),
        )
    })?;
    let group_gids: Vec<(String, u32)> = groups
        .iter()
        .map(|g| (g.cn.clone(), crate::shares::group_gid(&g.cn) as u32))
        .collect();
    IdentityIndex::new(&people, &group_gids).map_err(|e| bad_request(&e))
}

/// Validate a dataset path and reject a zvol (quotas are a filesystem feature).
#[allow(clippy::result_large_err)]
async fn require_filesystem_datasets(state: &AppState, dataset: &str) -> Result<(), Response> {
    if let Err(e) = crate::server::zfs::validate_dataset_path(dataset) {
        return Err(bad_request(&e));
    }
    let client = state.agent.clone().ok_or_else(agent_unavailable)?;
    let zvols = client
        .list_zvols()
        .await
        .map_err(|e| crate::server::zfs::write_agent_error(&e))?;
    if zvols.iter().any(|z| z.name == dataset) {
        return Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("{dataset} is a zvol; per-user quotas apply to filesystem datasets") }),
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct QuotasResponse {
    dataset: String,
    users: Vec<QuotaRow>,
    groups: Vec<QuotaRow>,
}

/// `GET /api/datasets/quotas?dataset=<pool>/<name>` — usage and quotas.
pub async fn quotas_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let dataset = query
        .get("dataset")
        .map(|value| value.trim().trim_matches('/').to_string())
        .unwrap_or_default();
    if let Err(e) = crate::server::zfs::validate_dataset_path(&dataset) {
        return bad_request(&e);
    }
    if let Err(resp) = require_filesystem_datasets(&state, &dataset).await {
        return resp;
    }
    let client = match state.agent.clone() {
        Some(client) => client,
        None => return agent_unavailable(),
    };
    let index = match identity_index(&state).await {
        Ok(index) => index,
        Err(resp) => return resp,
    };
    let quotas = match client.list_quotas(&dataset).await {
        Ok(quotas) => quotas,
        Err(e) => return crate::server::zfs::write_agent_error(&e),
    };
    json(
        StatusCode::OK,
        serde_json::to_value(QuotasResponse {
            dataset,
            users: decorate_rows(&index, QuotaKind::User, &quotas.users),
            groups: decorate_rows(&index, QuotaKind::Group, &quotas.groups),
        })
        .unwrap(),
    )
}

#[derive(Default, Deserialize)]
struct SetQuotaBody {
    /// The dataset (`<pool>/<name>`).
    #[serde(default)]
    dataset: String,
    /// `user` or `group`.
    #[serde(default)]
    kind: String,
    /// Directory name (preferred) or explicit numeric id.
    #[serde(default)]
    name: String,
    #[serde(default)]
    id: Option<u32>,
    /// Human size such as `10G`.
    #[serde(default)]
    size: String,
}

/// `PUT /api/datasets/quotas` — set a quota for one identity.
pub async fn quotas_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: SetQuotaBody = match crate::server::zfs::read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = req.dataset.trim().trim_matches('/').to_string();
    if let Err(e) = crate::server::zfs::validate_dataset_path(&dataset) {
        return bad_request(&e);
    }
    let Some(kind) = QuotaKind::parse(&req.kind) else {
        return bad_request("kind must be \"user\" or \"group\"");
    };
    let bytes = match parse_human_size(&req.size) {
        Ok(bytes) => bytes,
        Err(e) => return bad_request(&e),
    };
    if let Err(resp) = require_filesystem_datasets(&state, &dataset).await {
        return resp;
    }
    let name = req.name.trim();
    if name.is_empty() && req.id.is_none() {
        return bad_request("name or id is required");
    }
    let index = match identity_index(&state).await {
        Ok(index) => index,
        Err(resp) => return resp,
    };

    // A name must resolve to a real, non-service directory identity; an
    // explicit id must also be a known identity so a quota cannot be parked on
    // an arbitrary uid/gid.
    let id = if !name.is_empty() {
        match index.id_for(kind, name) {
            Some(id) => id,
            None => {
                return bad_request(&format!(
                    "unknown {} {:?}: create the directory identity first",
                    kind.as_str(),
                    name
                ))
            }
        }
    } else {
        req.id.expect("checked above")
    };
    if let Err(e) = validate_quota_id(id) {
        return bad_request(&e);
    }
    if index.name_for(kind, id).is_none() {
        return bad_request(&format!(
            "id {id} is not a known directory {}; refusing to set a quota on it",
            kind.as_str()
        ));
    }

    let client = match state.agent.clone() {
        Some(client) => client,
        None => return agent_unavailable(),
    };
    match client.set_quota(&dataset, kind.as_str(), id, bytes).await {
        Ok(()) => {
            tracing::info!(
                "set {} quota for id {id} on {}",
                kind.as_str(),
                logsafe::field(&dataset)
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "status": "quota set",
                    "dataset": dataset,
                    "kind": kind.as_str(),
                    "id": id,
                    "quotaBytes": bytes,
                }),
            )
        }
        Err(e) => crate::server::zfs::write_agent_error(&e),
    }
}

/// `DELETE /api/datasets/quotas?dataset=<ds>&kind=user&name=alice` (or `&id=`).
pub async fn quotas_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let dataset = query
        .get("dataset")
        .map(|value| value.trim().trim_matches('/').to_string())
        .unwrap_or_default();
    if let Err(e) = crate::server::zfs::validate_dataset_path(&dataset) {
        return bad_request(&e);
    }
    let Some(kind) = query.get("kind").and_then(|value| QuotaKind::parse(value)) else {
        return bad_request("kind must be \"user\" or \"group\"");
    };
    let name = query.get("name").map(|v| v.trim()).unwrap_or("");
    let explicit_id = match query.get("id").map(|v| v.trim()) {
        Some(value) if !value.is_empty() => match value.parse::<u32>() {
            Ok(id) => Some(id),
            Err(_) => return bad_request("id must be a numeric POSIX id"),
        },
        _ => None,
    };
    if name.is_empty() && explicit_id.is_none() {
        return bad_request("name or id is required");
    }
    if let Err(resp) = require_filesystem_datasets(&state, &dataset).await {
        return resp;
    }

    // Clearing must work even for an id the directory no longer has (a stale
    // quota would otherwise be impossible to remove), so a numeric id is
    // trusted here; only its range is validated.
    let id = if let Some(id) = explicit_id {
        id
    } else {
        let index = match identity_index(&state).await {
            Ok(index) => index,
            Err(resp) => return resp,
        };
        match index.id_for(kind, name) {
            Some(id) => id,
            None => {
                return bad_request(&format!(
                    "unknown {} {:?}; clear by numeric id to remove a stale quota",
                    kind.as_str(),
                    name
                ))
            }
        }
    };
    if let Err(e) = validate_quota_id(id) {
        return bad_request(&e);
    }

    let client = match state.agent.clone() {
        Some(client) => client,
        None => return agent_unavailable(),
    };
    match client.clear_quota(&dataset, kind.as_str(), id).await {
        Ok(()) => {
            tracing::info!(
                "cleared {} quota for id {id} on {}",
                kind.as_str(),
                logsafe::field(&dataset)
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "status": "quota cleared",
                    "dataset": dataset,
                    "kind": kind.as_str(),
                    "id": id,
                }),
            )
        }
        Err(e) => crate::server::zfs::write_agent_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> IdentityIndex {
        IdentityIndex::new(
            &[("alice".into(), 1001), ("bob".into(), 1002)],
            &[("naslos_users".into(), 20000), ("media".into(), 20001)],
        )
        .expect("valid index")
    }

    #[test]
    fn sizes_parse_to_exact_bytes() {
        assert_eq!(parse_human_size("4096").unwrap(), 4096);
        assert_eq!(parse_human_size("10G").unwrap(), 10 * 1024u64.pow(3));
        assert_eq!(parse_human_size("1.5T").unwrap(), 1536 * 1024u64.pow(3));
        assert_eq!(parse_human_size("512M").unwrap(), 512 * 1024u64.pow(2));
    }

    #[test]
    fn sizes_refuse_zero_fractions_and_junk() {
        for bad in ["0", "0G", "", "10X", "1.5.5G", ".5G", "-5G", "1.5"] {
            assert!(parse_human_size(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn quota_ids_refuse_root_and_the_system_range() {
        assert!(validate_quota_id(0).is_err());
        assert!(validate_quota_id(999).is_err());
        assert!(validate_quota_id(1000).is_ok());
        assert!(validate_quota_id(10001).is_ok());
    }

    #[test]
    fn names_resolve_case_insensitively() {
        let index = index();
        assert_eq!(index.id_for(QuotaKind::User, "Alice"), Some(1001));
        assert_eq!(
            index.id_for(QuotaKind::Group, " naslos_users "),
            Some(20000)
        );
        assert_eq!(index.id_for(QuotaKind::User, "nobody"), None);
    }

    #[test]
    fn ids_map_back_to_names_and_stale_ids_stay_visible() {
        let index = index();
        let rows = decorate_rows(
            &index,
            QuotaKind::User,
            &[
                crate::agent::QuotaEntry {
                    id: 1001,
                    used_bytes: 1536,
                    quota_bytes: Some(2048),
                },
                crate::agent::QuotaEntry {
                    id: 1002,
                    used_bytes: 10,
                    quota_bytes: None,
                },
                crate::agent::QuotaEntry {
                    id: 1050,
                    used_bytes: 5,
                    quota_bytes: None,
                },
                // Below the managed range: ZFS system rows are not shown.
                crate::agent::QuotaEntry {
                    id: 1,
                    used_bytes: 5,
                    quota_bytes: None,
                },
            ],
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "alice");
        assert!(rows[0].known);
        assert_eq!(rows[0].quota.as_deref(), Some("2.0K"));
        assert_eq!(rows[1].name, "bob");
        assert_eq!(rows[1].quota, None);
        assert_eq!(rows[2].name, "user:1050");
        assert!(!rows[2].known);
    }

    #[test]
    fn duplicate_user_ids_are_refused() {
        let err = IdentityIndex::new(&[("a".into(), 1001), ("b".into(), 1001)], &[]).unwrap_err();
        assert!(err.contains("share POSIX id 1001"), "{err}");
    }

    #[test]
    fn a_group_gid_collision_keeps_the_first_name() {
        let index = IdentityIndex::new(&[], &[("media".into(), 20000), ("backup".into(), 20000)])
            .expect("a group hash collision must not block the page");
        assert_eq!(
            index.name_for(QuotaKind::Group, 20000).as_deref(),
            Some("media")
        );
        assert_eq!(index.id_for(QuotaKind::Group, "backup"), Some(20000));
    }

    #[test]
    fn human_sizes_use_binary_units() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1024), "1.0K");
        assert_eq!(human_bytes(10 * 1024u64.pow(3)), "10G");
    }
}
