//! The share ACL editor's API surface (FR-ACL-03/04/05).
//!
//! This module owns the request/response shapes and orchestration, not the ACL
//! math: the allow-listed presets, mask calculation, preset inference and
//! effective-access computation all live in
//! [`crate::shares::acl`] and are unit-tested there. Here we:
//!
//! - resolve the operator's preset + LDAP group selection into numeric gids;
//! - build the typed entry set and enforce the service-account guard
//!   (FR-ACL-02) *before* any write is sent to the privileged agent;
//! - require an explicit confirmation for a recursive apply (FR-ACL-04);
//! - record an audit event through the existing hash-chained log;
//! - compute the effective-access preview across the share-level and
//!   filesystem-ACL layers (FR-ACL-05).
//!
//! The agent is the only component that runs `getfacl`/`setfacl`; the API
//! never touches the host filesystem.

use crate::agent::{AgentAclEntry, AgentAclView};
use crate::audit::Pending;
use crate::json;
use crate::shares::acl::{
    AclEntrySet, AclPreset, DatasetOwner, ParsedAclHeader, PosixAclEntry, PosixPermission,
    PosixTag, ServiceAccount,
};
use crate::shares::Share;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

/// The uid/gid the share service containers run as (mirrors `shares::folders`
/// on the agent side): Samba/NFS share files are owned `10001:10000`.
const SERVICE_UID: u32 = 10001;
const SERVICE_GID: u32 = 10000;
/// The share service identity the guard protects (Samba/NFS share files are
/// owned `10001:10000`).
const SERVICE_ACCOUNT: ServiceAccount<'static> = ServiceAccount::new(SERVICE_UID, &[SERVICE_GID]);

/// The dataset owner/group the live ACL reports, as numeric ids.
///
/// `getfacl -n` prints these as numbers, so a parse failure means the agent did
/// not return numeric output; the caller refuses rather than guessing. A real
/// `0` (root-owned path) is valid and is NOT a parse failure.
fn live_owner(view: &AgentAclView) -> Result<DatasetOwner, String> {
    let uid = view
        .owner
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("getfacl did not report a numeric owner ({:?})", view.owner))?;
    let gid = view
        .group
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("getfacl did not report a numeric group ({:?})", view.group))?;
    Ok(DatasetOwner { uid, gid })
}

fn bad_request(msg: impl Into<String>) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        serde_json::json!({ "error": msg.into() }),
    )
}

fn not_found(msg: impl Into<String>) -> Response {
    json(
        StatusCode::NOT_FOUND,
        serde_json::json!({ "error": msg.into() }),
    )
}

#[allow(clippy::result_large_err)]
fn agent(state: &AppState) -> Result<Arc<crate::agent::Client>, Response> {
    state.agent.clone().ok_or_else(|| {
        json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": "agent client not configured" }),
        )
    })
}

/// Convert the API's typed entries to the agent's wire shape.
fn to_agent_entries(entries: &[PosixAclEntry]) -> Vec<AgentAclEntry> {
    entries
        .iter()
        .map(|entry| {
            let (tag, id) = match entry.tag {
                PosixTag::UserObj => ("user", None),
                PosixTag::User(uid) => ("user", Some(uid)),
                PosixTag::GroupObj => ("group", None),
                PosixTag::Group(gid) => ("group", Some(gid)),
                PosixTag::Mask => ("mask", None),
                PosixTag::Other => ("other", None),
            };
            AgentAclEntry {
                tag: tag.to_string(),
                id,
                read: entry.permissions.read,
                write: entry.permissions.write,
                execute: entry.permissions.execute,
            }
        })
        .collect()
}

/// Convert the agent's wire entries back into the typed model.
fn from_agent_entries(entries: &[AgentAclEntry]) -> Vec<PosixAclEntry> {
    entries
        .iter()
        .filter_map(|entry| {
            let tag = match (entry.tag.as_str(), entry.id) {
                ("user", None) => PosixTag::UserObj,
                ("user", Some(uid)) => PosixTag::User(uid),
                ("group", None) => PosixTag::GroupObj,
                ("group", Some(gid)) => PosixTag::Group(gid),
                ("mask", _) => PosixTag::Mask,
                ("other", _) => PosixTag::Other,
                (_, _) => return None,
            };
            Some(PosixAclEntry {
                tag,
                permissions: PosixPermission {
                    read: entry.read,
                    write: entry.write,
                    execute: entry.execute,
                },
            })
        })
        .collect()
}

/// A layer that can grant or deny access, in the order POSIX consults them.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccessLayer {
    /// `share` (the Samba/NFS allow-list) or `acl` (the filesystem ACL).
    pub layer: String,
    /// Whether this layer grants the requested access.
    pub grants: bool,
    /// A human-readable explanation of the decision at this layer.
    pub reason: String,
}

/// Effective access for one user, stating each layer's verdict (FR-ACL-05).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveAccess {
    /// The resolved numeric uid (no LDAP NSS name service on the node).
    pub uid: u32,
    /// The resolved numeric gids: the user's primary gid plus LDAP groups.
    pub gids: Vec<u32>,
    /// The POSIX permission the filesystem ACL grants.
    pub acl_permission: String,
    /// Whether the share-level allow-list admits the user at all.
    pub share_allows: bool,
    /// Whether both layers allow the access.
    pub allowed: bool,
    /// Which layer decides the outcome first (share before ACL).
    pub decided_by: String,
    /// Every layer's verdict, in consultation order.
    pub layers: Vec<AccessLayer>,
}

/// Resolve a group name to its numeric gid through the same LDAP groups the
/// share access lists use.
///
/// The node has no LDAP NSS, so a group the agent could name is either one of
/// the seeded NAS groups or an LDAP `groupOfNames` whose POSIX gid follows the
/// shared `canonical_group_gid` rule (the same name-keyed merge `render_group`
/// and the files worker use).
async fn resolve_group_gid(state: &AppState, name: &str) -> Result<u32, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a group name must not be empty".into());
    }
    let gid = if let Some(identity) = state.identity.clone() {
        let groups = identity
            .list_groups()
            .await
            .map_err(|e| format!("reading LDAP groups to resolve {name:?}: {e}"))?;
        match groups.iter().find(|g| g.cn == name) {
            Some(group) => crate::identity::canonical_group_gid(&group.cn).max(0) as u32,
            None => {
                return Err(format!(
                    "group {name:?} is not an LDAP group; pick a group from the group list"
                ))
            }
        }
    } else {
        crate::identity::canonical_group_gid(name).max(0) as u32
    };
    if !valid_ldap_group_gid(name, gid) {
        return Err(format!(
            "group {name:?} does not resolve to a POSIX gid in 10000, 20000-27999 or a canonical group<gid> name (got {gid})"
        ));
    }
    Ok(gid)
}

/// A resolved LDAP group gid is valid when it is the shared primary group gid
/// (10000), the hashed extrausers range (20000-27999), or the literal gid
/// encoded by a canonical `group<gid>` primary-group name.
fn valid_ldap_group_gid(name: &str, gid: u32) -> bool {
    if gid == 0 {
        return false;
    }
    if gid == 10000 || (20000..=27999).contains(&gid) {
        return true;
    }
    crate::identity::canonical_primary_group_gid(name) == Some(gid as i32)
}

/// Resolve a username to its numeric uid/gid through LDAP.
async fn resolve_user(state: &AppState, username: &str) -> Result<(u32, u32, Vec<u32>), String> {
    let username = username.trim();
    let Some(identity) = state.identity.clone() else {
        return Err(
            "LDAP identity is unavailable, so a user's POSIX ids cannot be resolved".into(),
        );
    };
    let (uid, primary_gid) = identity
        .get_posix_ids(username)
        .await
        .map_err(|e| format!("resolving the POSIX ids of {username:?}: {e}"))?;
    let effective_primary = crate::identity::effective_primary_gid(primary_gid);
    let mut gids = vec![effective_primary.max(0) as u32];
    for group in identity
        .get_person_groups(username)
        .await
        .map_err(|e| format!("reading the groups of {username:?}: {e}"))?
    {
        let gid = crate::identity::resolved_group_gid(&group, effective_primary).max(0) as u32;
        if !gids.contains(&gid) {
            gids.push(gid);
        }
    }
    Ok((uid.max(0) as u32, effective_primary.max(0) as u32, gids))
}

/// The share-level decision: does the share's Samba/NFS allow-list admit
/// `username` (or one of the groups it belongs to)?
///
/// `validUsers` holds usernames (an `@group` entry there names a group), and
/// `validGroups` holds group names. An empty allow-list admits everyone.
fn share_allows_user(share: &Share, username: &str, groups: &[String]) -> (bool, String) {
    if share.valid_users.is_empty() && share.valid_groups.is_empty() {
        return (
            true,
            "the share has no user or group restriction".to_string(),
        );
    }
    for raw in &share.valid_users {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some(group) = entry.strip_prefix('@') {
            if groups.iter().any(|g| g.eq_ignore_ascii_case(group)) {
                return (
                    true,
                    format!(
                        "the share's allowed-users list admits @{group} (one of the user's groups)"
                    ),
                );
            }
        } else if entry.eq_ignore_ascii_case(username) {
            return (
                true,
                format!("the share's allowed-users list names {entry}"),
            );
        }
    }
    if let Some(group) = groups.iter().find(|candidate| {
        share.valid_groups.iter().any(|g| {
            g.trim()
                .trim_start_matches('@')
                .eq_ignore_ascii_case(candidate)
        })
    }) {
        return (
            true,
            format!("the share's allowed-groups list names {group} (one of the user's groups)"),
        );
    }
    (
        false,
        "the share's allowed-users and allowed-groups lists do not name this user or a group they belong to"
            .to_string(),
    )
}

/// The typed response for a read or write.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AclResponse {
    /// The share the ACL belongs to, `None` for a raw path request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    pub path: String,
    pub owner: String,
    pub group: String,
    pub mode: String,
    pub is_directory: bool,
    /// The preset the live owner/group/other classes match, or `None` for a
    /// drifted ("custom") ACL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub access: Vec<PosixAclEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Vec<PosixAclEntry>>,
    /// Extra (named) group entries beyond the owning group, as numeric gids.
    pub extra_groups: Vec<u32>,
    /// The same extra groups resolved to LDAP names, when they are known.
    #[serde(default)]
    pub extra_group_names: Vec<String>,
    pub acltype: String,
    pub xattr: String,
    pub acl_supported: bool,
    pub acl_support_error: String,
    /// True for a dry-run response: the mode/entries are what a write WOULD
    /// produce, and nothing was applied (FR-ACL-09).
    #[serde(default, rename = "dryRun")]
    pub dry_run: bool,
}

/// The mode a preset would produce, keeping the live setuid/setgid/sticky bits.
///
/// A preset only sets the `rwx` classes; a preview that dropped the live special
/// bits would show `0770` for a directory that stays `2770` after the write.
fn preview_mode(preset: AclPreset, live_mode: &str) -> String {
    let special = u32::from_str_radix(live_mode.trim(), 8)
        .map(|m| m & 0o7000)
        .unwrap_or(0);
    format!("{:04o}", special | u32::from(preset.mode_bits()))
}

impl AclResponse {
    fn from_view(share: Option<String>, view: AgentAclView) -> Self {
        let access = from_agent_entries(&view.access);
        let default = view
            .default_entries
            .as_deref()
            .map(from_agent_entries)
            .filter(|d| !d.is_empty());
        let parsed = crate::shares::acl::ParsedAcl {
            header: ParsedAclHeader {
                path: view.path.clone(),
                owner: view.owner.clone(),
                group: view.group.clone(),
            },
            access: access.clone(),
            default: default.clone(),
        };
        let extra_groups = parsed.extra_group_gids();
        Self {
            share,
            path: view.path,
            owner: view.owner,
            group: view.group,
            mode: view.mode,
            is_directory: view.is_directory,
            preset: parsed.infer_preset().map(|p| p.as_str().to_string()),
            access,
            default,
            extra_groups,
            extra_group_names: Vec::new(),
            acltype: view.acltype,
            xattr: view.xattr,
            acl_supported: view.acl_supported,
            acl_support_error: view.acl_support_error,
            dry_run: false,
        }
    }

    /// A dry-run preview: the entries/mode a write WOULD produce, built from
    /// the validated entry set, never from an applied write.
    fn from_dry_run(
        share: Option<String>,
        live: &AgentAclView,
        path: &str,
        preset: AclPreset,
        entries: &AclEntrySet,
    ) -> Self {
        Self {
            share,
            path: path.to_string(),
            owner: live.owner.clone(),
            group: live.group.clone(),
            mode: preview_mode(preset, &live.mode),
            is_directory: live.is_directory,
            preset: Some(preset.as_str().to_string()),
            access: entries.access.clone(),
            default: entries.default.clone().filter(|d| !d.is_empty()),
            extra_groups: entries
                .access
                .iter()
                .filter_map(|e| match e.tag {
                    PosixTag::Group(gid) => Some(gid),
                    _ => None,
                })
                .collect(),
            extra_group_names: Vec::new(),
            acltype: live.acltype.clone(),
            xattr: live.xattr.clone(),
            acl_supported: live.acl_supported,
            acl_support_error: live.acl_support_error.clone(),
            dry_run: true,
        }
    }
}

/// `GET /api/shares/{name}/acl` and `GET /api/shares/acl?share=…&path=…`.
pub async fn share_acl_get(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let share = match state.shares.lock().unwrap().get(&name) {
        Ok(s) => s,
        Err(e) => return not_found(e),
    };
    let path = match acl_path_for(&share, query.get("path").map(String::as_str)) {
        Ok(p) => p,
        Err(e) => return bad_request(e),
    };
    read_acl_response(&state, Some(share.name), path).await
}

/// `GET /api/shares/acl?path=…` (a path inside any sharing dataset).
pub async fn share_acl_path_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = query
        .get("path")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    else {
        return bad_request("path is required");
    };
    let base = state.shares.lock().unwrap().zfs_base().to_string();
    if !path_confined_to(&path, &base) {
        return bad_request(format!("path must be inside {base}"));
    }
    read_acl_response(&state, None, path).await
}

async fn read_acl_response(state: &AppState, share: Option<String>, path: String) -> Response {
    let client = match agent(state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.get_share_acl(&path).await {
        Ok(view) => {
            let mut response = AclResponse::from_view(share, view);
            attach_group_names(state, &mut response).await;
            json(
                StatusCode::OK,
                serde_json::to_value(response).unwrap_or_default(),
            )
        }
        Err(e) => bad_gateway(e),
    }
}

/// Resolve the response's extra gids to LDAP group names.
///
/// The two arrays stay index-aligned: an unknown gid gets an empty name rather
/// than being dropped, so the UI can show "gid N" for it and, crucially, carry
/// it back into the next write. `setfacl --set` replaces the whole set, so a
/// named group that vanished from the response would be silently revoked on
/// the next save.
async fn attach_group_names(state: &AppState, response: &mut AclResponse) {
    if response.extra_groups.is_empty() {
        return;
    }
    let by_gid: std::collections::HashMap<u32, String> = match state.identity.clone() {
        Some(identity) => match identity.list_groups().await {
            Ok(groups) => groups
                .into_iter()
                .map(|g| {
                    (
                        crate::identity::canonical_group_gid(&g.cn).max(0) as u32,
                        g.cn,
                    )
                })
                .collect(),
            Err(_) => std::collections::HashMap::new(),
        },
        None => std::collections::HashMap::new(),
    };
    response.extra_group_names = response
        .extra_groups
        .iter()
        .map(|gid| by_gid.get(gid).cloned().unwrap_or_default())
        .collect();
}

fn bad_gateway(err: crate::agent::AgentError) -> Response {
    let status = if err.status == 0 {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY)
    };
    json(status, serde_json::json!({ "error": err.to_string() }))
}

/// Resolve the path an ACL request applies to.
///
/// A share has one served folder; an operator may target a subfolder inside it
/// (the editor's "path within the share"), which must stay inside the share
/// path and, transitively, inside `/var/mnt`.
fn acl_path_for(share: &Share, requested: Option<&str>) -> Result<String, String> {
    let share_path = clean_abs_path(&share.path);
    let Some(requested) = requested.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(share_path);
    };
    let requested = clean_abs_path(requested);
    if path_confined_to(&requested, &share_path) {
        return Ok(requested);
    }
    Err(format!(
        "path {requested:?} is not inside the share path {share_path:?}"
    ))
}

/// `filepath.Clean` for an absolute path: resolve `.`/`..`, collapse `//`.
///
/// Applied before any confinement check so `..` cannot prefix-match its way
/// out of the share root (the agent canonicalises again before touching the
/// filesystem, so this is a fast API-side rejection rather than the only gate).
fn clean_abs_path(s: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in s.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    format!("/{}", out.join("/"))
}

/// Whether `path` is `base` or under `base` (`/var/mntx` is not under
/// `/var/mnt`).
fn path_confined_to(path: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    path == base
        || path
            .strip_prefix(base)
            .map(|rest| rest.starts_with('/'))
            .unwrap_or(false)
}

/// The PUT body for an ACL write.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AclPutRequest {
    /// A subfolder within the share, when not editing the share root.
    #[serde(default)]
    pub path: Option<String>,
    /// The allow-listed preset name.
    pub preset: String,
    /// LDAP group names to grant the preset's group permissions.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Extra numeric gids to keep when they have no LDAP name. These come from
    /// the editor preserving a live group the API could not resolve, so a
    /// `setfacl --set` write does not silently revoke it.
    #[serde(default)]
    pub extra_gids: Vec<u32>,
    /// Add the matching default (inheritable) entries. Required for
    /// directories that should pass the preset on to new files (FR-ACL-04).
    #[serde(default)]
    pub inherit: bool,
    /// Apply the access preset to every existing descendant (FR-ACL-04).
    #[serde(default)]
    pub recursive: bool,
    /// Must equal the resolved path for a recursive apply (the explicit
    /// confirmation the plan requires).
    #[serde(default)]
    pub confirm_path: Option<String>,
    /// Preview the resulting mode/entries without applying, and without
    /// recording a write audit (FR-ACL-09).
    #[serde(default, alias = "dryRun")]
    pub dry_run: bool,
}

/// `PUT /api/shares/{name}/acl`.
pub async fn share_acl_put(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: AclPutRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let share = match state.shares.lock().unwrap().get(&name) {
        Ok(s) => s,
        Err(e) => return not_found(e),
    };
    write_acl_response(&state, share, req).await
}

/// `PUT /api/shares/acl?path=…` — write an ACL on a raw path.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AclPathPutRequest {
    pub path: String,
    pub preset: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub extra_gids: Vec<u32>,
    #[serde(default)]
    pub inherit: bool,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub confirm_path: Option<String>,
    #[serde(default, alias = "dryRun")]
    pub dry_run: bool,
}

pub async fn share_acl_path_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: AclPathPutRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    // A raw-path write is not tied to a share record, so there is no
    // share-level allow-list to consult; the default read/write requirement
    // keeps the service account able to serve the folder.
    let share = Share {
        name: req.path.clone(),
        path: req.path.clone(),
        ..Default::default()
    };
    write_acl_response(
        &state,
        share,
        AclPutRequest {
            path: Some(req.path),
            preset: req.preset,
            groups: req.groups,
            extra_gids: req.extra_gids,
            inherit: req.inherit,
            recursive: req.recursive,
            confirm_path: req.confirm_path,
            dry_run: req.dry_run,
        },
    )
    .await
}

async fn write_acl_response(state: &Arc<AppState>, share: Share, req: AclPutRequest) -> Response {
    let path = match acl_path_for(&share, req.path.as_deref()) {
        Ok(p) => p,
        Err(e) => return bad_request(e),
    };
    let base = state.shares.lock().unwrap().zfs_base().to_string();
    if !path_confined_to(&path, &base) {
        return bad_request(format!("path must be inside {base}"));
    }
    // A recursive apply needs the explicit scope confirmation; a dry-run
    // touches nothing, so it may preview the same scope without it.
    if req.recursive && !req.dry_run {
        let confirmed = req
            .confirm_path
            .as_deref()
            .map(str::trim)
            .filter(|c| *c == path);
        if confirmed.is_none() {
            return bad_request(format!(
                "a recursive ACL change must be confirmed: set confirm_path to {path:?}"
            ));
        }
    }

    let preset: AclPreset = match req.preset.trim().parse() {
        Ok(p) => p,
        Err(e) => return bad_request(e.to_string()),
    };

    // Resolve the LDAP group selection to numeric gids, then union in any
    // numeric gids the editor carried forward (live groups with no LDAP name).
    let mut extra_gids: Vec<u32> = Vec::new();
    for group in &req.groups {
        match resolve_group_gid(state, group).await {
            Ok(gid) => {
                if !extra_gids.contains(&gid) {
                    extra_gids.push(gid);
                }
            }
            Err(e) => return bad_request(e),
        }
    }
    for gid in &req.extra_gids {
        if *gid != 0 && !extra_gids.contains(gid) {
            extra_gids.push(*gid);
        }
    }

    let client = match agent(state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };

    // Read the live ACL first: the preset is evaluated against the path's REAL
    // owner, not an assumed one. An app-catalog dataset or a folder under a
    // share can be owned by another uid/gid, and the guard must reflect what
    // the write will actually produce (FR-ACL-02).
    let live = match client.get_share_acl(&path).await {
        Ok(view) => view,
        Err(e) => return bad_gateway(e),
    };
    let owner = match live_owner(&live) {
        Ok(owner) => owner,
        Err(e) => return bad_request(format!("cannot change the ACL of {path}: {e}")),
    };

    let entries = match AclEntrySet::for_preset(preset, owner.gid, &extra_gids, req.inherit) {
        Ok(set) => set,
        Err(e) => return bad_request(e.to_string()),
    };
    if let Err(e) = entries.validate() {
        return bad_request(e.to_string());
    }

    // FR-ACL-02: never lock the share service identity out of the path.
    //
    // The service identity is `10001:10000` (the share's owning group is 10000
    // and app containers run `10001:10000`). It must keep both the share's
    // minimum requirement and, more strictly, whatever the live ACL already
    // grants it: a preset may widen access but never reduce an existing grant.
    // The API identity is deliberately not guarded: it only inspects paths
    // (and does so through the agent), so it is not a serving identity, and
    // requiring it to keep read-write would reject every `private` preset.
    let live_set = AclEntrySet {
        preset: live_infer_preset(&live),
        access: from_agent_entries(&live.access),
        default: live
            .default_entries
            .as_deref()
            .map(from_agent_entries)
            .filter(|d| !d.is_empty()),
    };
    let current = live_set.effective_permissions(owner, SERVICE_ACCOUNT);
    let required = stricter_requirement(share_requirement(&share), current);
    if let Err(e) = entries.validate_for_service_account(owner, SERVICE_ACCOUNT, required) {
        return bad_request(e.to_string());
    }

    // The checks the agent's write would apply, run here so a dry-run and a
    // real write refuse identically and a preview never claims a write that
    // would fail (FR-ACL-09). The agent re-checks both before `setfacl`.
    if !live.acl_supported {
        let reason = if live.acl_support_error.is_empty() {
            "the dataset does not support POSIX ACLs".to_string()
        } else {
            live.acl_support_error.clone()
        };
        return bad_request(reason);
    }
    if entries.default.as_deref().is_some_and(|d| !d.is_empty()) && !live.is_directory {
        return bad_request(format!(
            "only a directory can carry default (inheritable) ACL entries: {path}"
        ));
    }

    // A dry-run returns the mode/entries a write WOULD produce, without
    // contacting the agent's write path and without recording a write audit
    // (FR-ACL-09). It still runs the full validation above, so a preview that
    // would be refused is refused here too.
    if req.dry_run {
        let mut response =
            AclResponse::from_dry_run(Some(share.name.clone()), &live, &path, preset, &entries);
        attach_group_names(state, &mut response).await;
        return json(
            StatusCode::OK,
            serde_json::to_value(response).unwrap_or_default(),
        );
    }

    let access = to_agent_entries(&entries.access);
    let default = entries
        .default
        .as_deref()
        .map(to_agent_entries)
        .filter(|d| !d.is_empty());
    let view = match client
        .set_share_acl(&path, &access, default.as_deref(), req.recursive)
        .await
    {
        Ok(view) => view,
        Err(e) => return bad_gateway(e),
    };

    record_acl_audit(
        state,
        &share.name,
        &path,
        preset,
        &extra_gids,
        req.inherit,
        req.recursive,
    )
    .await;

    let mut response = AclResponse::from_view(Some(share.name), view);
    attach_group_names(state, &mut response).await;
    json(
        StatusCode::OK,
        serde_json::to_value(response).unwrap_or_default(),
    )
}

/// `max(minimum, current)`: never weaker than the share's minimum, and
/// read-write whenever the live ACL already grants read-write.
///
/// A read-write minimum always wins. When the minimum is read-only, a live
/// `rwx` grant raises it to read-write; otherwise the minimum stands (a live
/// `r-x` or no grant never lowers a read-write minimum).
fn stricter_requirement(
    minimum: crate::shares::acl::AccessRequirement,
    current: PosixPermission,
) -> crate::shares::acl::AccessRequirement {
    use crate::shares::acl::AccessRequirement;
    if matches!(minimum, AccessRequirement::ReadWrite)
        || current.contains(AccessRequirement::ReadWrite.permissions())
    {
        AccessRequirement::ReadWrite
    } else {
        minimum
    }
}

/// The live ACL's inferred preset, or `private` when no preset matches so the
/// shape is still well-formed (only its entries are used for the guard).
fn live_infer_preset(view: &AgentAclView) -> AclPreset {
    let parsed = crate::shares::acl::ParsedAcl {
        header: ParsedAclHeader {
            path: view.path.clone(),
            owner: view.owner.clone(),
            group: view.group.clone(),
        },
        access: from_agent_entries(&view.access),
        default: None,
    };
    parsed.infer_preset().unwrap_or(AclPreset::Private)
}

/// A read-only share must still let the service account read; a writable one
/// must let it write.
fn share_requirement(share: &Share) -> crate::shares::acl::AccessRequirement {
    use crate::shares::acl::AccessRequirement;
    if share.read_only {
        AccessRequirement::ReadOnly
    } else {
        AccessRequirement::ReadWrite
    }
}

async fn record_acl_audit(
    state: &AppState,
    share: &str,
    path: &str,
    preset: AclPreset,
    extra_gids: &[u32],
    inherit: bool,
    recursive: bool,
) {
    let actor = "acls";
    let target = Some(format!("{share}:{path}"));
    let params = serde_json::json!({
        "preset": preset.as_str(),
        "extraGids": extra_gids,
        "inherit": inherit,
        "recursive": recursive,
    });
    let pending = Pending::system(actor, "shares.acl.set", target, params);
    if let Err(e) = state.audit.record_once_async(&pending, 200).await {
        state.audit.mark_degraded(&e);
        tracing::error!(error = %e, "failed to record the ACL change in the audit log");
    }
}

/// Record an explicit ACL-type migration (FR-ACL-08).
async fn record_acltype_audit(state: &AppState, result: &crate::agent::AclTypeMigration) {
    let target = Some(format!("{}:{}", result.dataset, result.path));
    let params = serde_json::json!({
        "previousAcltype": result.previous_acltype,
        "acltype": result.acltype,
        "recursive": result.recursive,
        "snapshot": result.snapshot,
        "rollback": result.rollback,
    });
    let pending = Pending::system("acls", "shares.acltype.migrate", target, params);
    if let Err(e) = state.audit.record_once_async(&pending, 200).await {
        state.audit.mark_degraded(&e);
        tracing::error!(error = %e, "failed to record the ACL-type migration in the audit log");
    }
}

/// `GET /api/shares/acl/type?path=…` — the dataset ACL type and migration scope
/// (FR-ACL-08). Read-only.
pub async fn share_acl_type_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = query
        .get("path")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    else {
        return bad_request("path is required");
    };
    let base = state.shares.lock().unwrap().zfs_base().to_string();
    if !path_confined_to(&clean_abs_path(&path), &base) {
        return bad_request(format!("path must be inside {base}"));
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.get_share_acltype(&path).await {
        Ok(view) => json(
            StatusCode::OK,
            serde_json::to_value(view).unwrap_or_default(),
        ),
        Err(e) => bad_gateway(e),
    }
}

/// The migration request body.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AclTypeMigrateRequest {
    /// The dataset (or path inside it) whose ACL type changes.
    pub path: String,
    /// The target `acltype`; only `posix`/`off` are accepted (`nfsv4` is
    /// refused while FR-ACL-07 is open).
    pub target: String,
    /// Also change descendant datasets.
    #[serde(default)]
    pub recursive: bool,
    /// The explicit conversion-limit confirmation: must equal the dataset name.
    /// This is the guard against a silent flip.
    #[serde(default)]
    pub confirm: Option<String>,
}

/// Canonicalise an `acltype` value: lowercase, with `posixacl` folded to
/// `posix`. The API forwards this form, so `POSIX`/`posixacl` never reach the
/// agent as an unrecognised value.
fn normalize_acltype(v: &str) -> String {
    match v.trim().to_ascii_lowercase().as_str() {
        "posix" | "posixacl" => "posix".to_string(),
        "off" => "off".to_string(),
        "nfsv4" => "nfsv4".to_string(),
        other => other.to_string(),
    }
}

/// Whether `target` may be set given `current` (FR-ACL-08). Only `posix` and
/// `off` are offered; `nfsv4` stays refused while FR-ACL-07 is open, and an
/// unchanged type is refused rather than a silent no-op. This mirrors the
/// agent's rule so the API refuses before any host call.
fn migration_refusal(current: &str, target: &str) -> Option<String> {
    let current = normalize_acltype(current);
    let target = normalize_acltype(target);
    if target == "nfsv4" {
        return Some(
            "acltype=nfsv4 is not offered: NFSv4 datasets require Samba's ACL backend, Ganesha NFSv4 ACL support and Windows identity mapping (FR-ACL-07 remains open)".to_string(),
        );
    }
    if target != "posix" && target != "off" {
        return Some(format!("acltype {target:?} is not an allowed target"));
    }
    if target == current {
        return Some(format!(
            "the dataset already uses acltype={current}; a migration must change the type (refused rather than treated as a silent no-op)"
        ));
    }
    None
}

/// `POST /api/shares/acl/type` — explicitly migrate a dataset's ACL type
/// (FR-ACL-08). Never flips silently: `confirm` must equal the dataset name,
/// and a rollback snapshot is taken before the change.
pub async fn share_acl_type_migrate(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: AclTypeMigrateRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let path = req.path.trim().to_string();
    if path.is_empty() {
        return bad_request("path is required");
    }
    let base = state.shares.lock().unwrap().zfs_base().to_string();
    let clean = clean_abs_path(&path);
    if !path_confined_to(&clean, &base) {
        return bad_request(format!("path must be inside {base}"));
    }
    let target = normalize_acltype(&req.target);
    if target.is_empty() {
        return bad_request("target acltype is required");
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    // Read the current type so the confirmation names the real dataset and the
    // API can refuse a silent no-op / nfsv4 target before any host call.
    let current = match client.get_share_acltype(&clean).await {
        Ok(view) => view,
        Err(e) => return bad_gateway(e),
    };
    if let Some(err) = migration_refusal(&current.acltype, &target) {
        return bad_request(err);
    }
    // Refuse a dataset that is served or attached in a way that a live ACL-type
    // change would break: an enabled share, an app mount, or a VM disk tree.
    // The operator must quiesce the consumer first (FR-ACL-08).
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return bad_gateway(e),
    };
    if let Err(reason) = super::zfs::dataset_consumer_conflict(&state, &current.dataset, &datasets)
    {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!(
                    "refusing to change the ACL type of {}: {reason}; quiesce the consumer before migrating",
                    current.dataset
                )
            }),
        );
    }
    // A recursive change also touches every descendant dataset, so each must be
    // free of a consumer too (FR-ACL-08). A share/app mountpoint under a
    // descendant already overlaps the base subtree scan above (mountpoint-based),
    // but a VM-reserved dataset such as `<pool>/vms/<name>` is name-based and
    // would otherwise escape it, so `-r` re-typing it must be refused here.
    if req.recursive {
        for descendant in &current.descendants {
            if let Err(reason) =
                super::zfs::dataset_consumer_conflict(&state, descendant, &datasets)
            {
                return json(
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "error": format!(
                            "refusing a recursive ACL-type migration: descendant dataset {descendant} is in use ({reason}); quiesce it or migrate non-recursively"
                        )
                    }),
                );
            }
        }
    }
    // The explicit confirmation is the dataset name: an operator cannot flip
    // acltype without typing the exact target, and this is never a default.
    if req.confirm.as_deref().map(str::trim) != Some(current.dataset.as_str()) {
        return bad_request(format!(
            "an ACL-type migration must be confirmed: set confirm to {:?}; it changes how existing ACLs are interpreted and cannot be undone without the rollback snapshot",
            current.dataset
        ));
    }

    let snapshot = rollback_snapshot_name();
    let result = match client
        .migrate_share_acltype(&clean, &target, req.recursive, &snapshot)
        .await
    {
        Ok(result) => result,
        Err(e) => return bad_gateway(e),
    };
    record_acltype_audit(&state, &result).await;
    json(
        StatusCode::OK,
        serde_json::to_value(result).unwrap_or_default(),
    )
}

/// A unique rollback snapshot name (namespace-free; ZFS-safe charset).
fn rollback_snapshot_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("naslos-acltype-pre-{nanos}")
}

/// `POST /api/shares/{name}/acl/preview` — effective access for a user.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct PreviewRequest {
    pub user: String,
    #[serde(default)]
    pub path: Option<String>,
}

pub async fn share_acl_preview(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: PreviewRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let share = match state.shares.lock().unwrap().get(&name) {
        Ok(s) => s,
        Err(e) => return not_found(e),
    };
    let path = match acl_path_for(&share, req.path.as_deref()) {
        Ok(p) => p,
        Err(e) => return bad_request(e),
    };
    let (uid, _primary, gids) = match resolve_user(&state, &req.user).await {
        Ok(ids) => ids,
        Err(e) => return bad_request(e),
    };
    let groups = match state.identity.clone() {
        Some(identity) => identity
            .get_person_groups(req.user.trim())
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let view = match client.get_share_acl(&path).await {
        Ok(view) => view,
        Err(e) => return bad_gateway(e),
    };

    let parsed = crate::shares::acl::ParsedAcl {
        header: ParsedAclHeader {
            path: view.path.clone(),
            owner: view.owner.clone(),
            group: view.group.clone(),
        },
        access: from_agent_entries(&view.access),
        default: view
            .default_entries
            .as_deref()
            .map(from_agent_entries)
            .filter(|d| !d.is_empty()),
    };
    let owner_uid = view.owner.trim().parse::<u32>().unwrap_or(0);
    let owner_gid = view.group.trim().parse::<u32>().unwrap_or(0);
    let set = AclEntrySet {
        preset: parsed.infer_preset().unwrap_or(AclPreset::Private),
        access: parsed.access,
        default: parsed.default,
    };
    let acl_permission = set.effective_permissions(
        DatasetOwner {
            uid: owner_uid,
            gid: owner_gid,
        },
        ServiceAccount::new(uid, &gids),
    );
    let (share_allows, share_reason) = share_allows_user(&share, req.user.trim(), &groups);
    let acl_grants = acl_permission.bits() != 0;
    let allowed = share_allows && acl_grants;
    let decided_by = if !share_allows {
        "share"
    } else if !acl_grants {
        "acl"
    } else {
        "both"
    };
    let result = EffectiveAccess {
        uid,
        gids,
        acl_permission: acl_permission.to_string(),
        share_allows,
        allowed,
        decided_by: decided_by.to_string(),
        layers: vec![
            AccessLayer {
                layer: "share".to_string(),
                grants: share_allows,
                reason: share_reason,
            },
            AccessLayer {
                layer: "acl".to_string(),
                grants: acl_grants,
                reason: format!(
                    "the filesystem ACL gives uid {uid} the permission {acl_permission} on {}",
                    view.path
                ),
            },
        ],
    };
    json(
        StatusCode::OK,
        serde_json::to_value(result).unwrap_or_default(),
    )
}

/// `GET /api/shares/{name}/acl/presets` — the allow-list for the picker.
pub async fn share_acl_presets() -> Response {
    let presets: Vec<_> = AclPreset::ALL
        .iter()
        .map(|preset| {
            serde_json::json!({
                "id": preset.as_str(),
                "label": preset.label(),
                "description": preset.description(),
                "mode": format!("{:04o}", preset.mode_bits()),
            })
        })
        .collect();
    json(StatusCode::OK, serde_json::json!({ "presets": presets }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_must_be_inside_the_share_root() {
        let share = Share {
            path: "/var/mnt/tank/media".to_string(),
            ..Default::default()
        };
        assert_eq!(acl_path_for(&share, None).unwrap(), "/var/mnt/tank/media");
        assert_eq!(
            acl_path_for(&share, Some("/var/mnt/tank/media/movies")).unwrap(),
            "/var/mnt/tank/media/movies"
        );
        assert!(acl_path_for(&share, Some("/var/mnt/tank/mediax")).is_err());
        assert!(acl_path_for(&share, Some("/etc")).is_err());
        assert!(acl_path_for(&share, Some("/var/mnt/tank/media/../other")).is_err());
    }

    #[test]
    fn cleaning_resolves_dot_and_dotdot() {
        assert_eq!(clean_abs_path("/var/mnt//tank/./a"), "/var/mnt/tank/a");
        assert_eq!(clean_abs_path("/var/mnt/tank/a/../b"), "/var/mnt/tank/b");
        assert_eq!(clean_abs_path("/var/mnt/.."), "/var");
        assert_eq!(clean_abs_path("/"), "/");
    }

    #[test]
    fn confinement_rejects_a_prefix_without_a_separator() {
        assert!(path_confined_to("/var/mnt/tank/a", "/var/mnt/tank"));
        assert!(path_confined_to("/var/mnt/tank", "/var/mnt/tank"));
        assert!(!path_confined_to("/var/mnt/tankx/a", "/var/mnt/tank"));
        assert!(!path_confined_to("/etc/passwd", "/var/mnt"));
    }

    #[test]
    fn typed_entries_round_trip_through_the_agent_shape() {
        let entries = vec![
            PosixAclEntry {
                tag: PosixTag::UserObj,
                permissions: PosixPermission::READ_WRITE_EXECUTE,
            },
            PosixAclEntry {
                tag: PosixTag::GroupObj,
                permissions: PosixPermission::READ_EXECUTE,
            },
            PosixAclEntry {
                tag: PosixTag::Group(20005),
                permissions: PosixPermission::READ_EXECUTE,
            },
            PosixAclEntry {
                tag: PosixTag::Mask,
                permissions: PosixPermission::READ_EXECUTE,
            },
            PosixAclEntry {
                tag: PosixTag::Other,
                permissions: PosixPermission::NONE,
            },
        ];
        let wire = to_agent_entries(&entries);
        assert_eq!(wire[2].tag, "group");
        assert_eq!(wire[2].id, Some(20005));
        assert_eq!(from_agent_entries(&wire), entries);
    }

    #[test]
    fn response_infers_the_preset_and_extra_groups() {
        let view = AgentAclView {
            path: "/var/mnt/tank/media".into(),
            owner: "10001".into(),
            group: "10000".into(),
            mode: "0770".into(),
            is_directory: true,
            access: vec![
                AgentAclEntry {
                    tag: "user".into(),
                    id: None,
                    read: true,
                    write: true,
                    execute: true,
                },
                AgentAclEntry {
                    tag: "group".into(),
                    id: None,
                    read: true,
                    write: true,
                    execute: true,
                },
                AgentAclEntry {
                    tag: "group".into(),
                    id: Some(20005),
                    read: true,
                    write: true,
                    execute: true,
                },
                AgentAclEntry {
                    tag: "mask".into(),
                    id: None,
                    read: true,
                    write: true,
                    execute: true,
                },
                AgentAclEntry {
                    tag: "other".into(),
                    id: None,
                    read: false,
                    write: false,
                    execute: false,
                },
            ],
            default_entries: None,
            acltype: "posixacl".into(),
            xattr: "sa".into(),
            acl_supported: true,
            acl_support_error: String::new(),
        };
        let response = AclResponse::from_view(Some("media".into()), view);
        assert_eq!(response.preset.as_deref(), Some("group-write"));
        assert_eq!(response.extra_groups, vec![20005]);
        assert!(response.is_directory);
    }

    #[test]
    fn responses_serialize_as_camel_case() {
        let response = AclResponse {
            share: Some("media".into()),
            path: "/var/mnt/tank/media".into(),
            owner: "10001".into(),
            group: "10000".into(),
            mode: "0770".into(),
            is_directory: true,
            preset: Some("group-write".into()),
            access: Vec::new(),
            default: None,
            extra_groups: vec![20005],
            extra_group_names: vec!["naslos_users".into()],
            acltype: "posixacl".into(),
            xattr: "sa".into(),
            acl_supported: true,
            acl_support_error: String::new(),
            dry_run: false,
        };
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["isDirectory"], true);
        assert!(value.get("is_directory").is_none());
        assert_eq!(value["extraGroups"][0], 20005);
        assert_eq!(value["extraGroupNames"][0], "naslos_users");
        assert_eq!(value["aclSupported"], true);
        assert!(value.get("aclSupportedError").is_none());
        assert_eq!(value["aclSupportError"], "");

        let preview = EffectiveAccess {
            uid: 10050,
            gids: vec![10000],
            acl_permission: "r-x".into(),
            share_allows: true,
            allowed: true,
            decided_by: "both".into(),
            layers: Vec::new(),
        };
        let value = serde_json::to_value(&preview).unwrap();
        assert_eq!(value["aclPermission"], "r-x");
        assert!(value.get("acl_permission").is_none());
        assert_eq!(value["shareAllows"], true);
        assert_eq!(value["decidedBy"], "both");
        assert!(value.get("decided_by").is_none());
    }

    #[test]
    fn live_owner_parses_numeric_getfacl_headers() {
        let view = AgentAclView {
            owner: "10001".into(),
            group: "10000".into(),
            ..Default::default()
        };
        assert_eq!(
            live_owner(&view),
            Ok(DatasetOwner {
                uid: 10001,
                gid: 10000
            })
        );
        // A real root group (gid 0) is valid, not a parse failure.
        let root = AgentAclView {
            owner: "0".into(),
            group: "0".into(),
            ..Default::default()
        };
        assert_eq!(live_owner(&root), Ok(DatasetOwner { uid: 0, gid: 0 }));
        // A non-numeric header is refused rather than mapped to 0.
        let named = AgentAclView {
            owner: "alice".into(),
            group: "naslos_users".into(),
            ..Default::default()
        };
        assert!(live_owner(&named).is_err());
    }

    #[test]
    fn guard_does_not_lock_out_the_service_account() {
        use crate::shares::acl::{AccessRequirement, ServiceAccount};
        // The real owner is an app-catalog dataset owned by another uid/gid.
        let owner = DatasetOwner {
            uid: 30000,
            gid: 30000,
        };
        let gids = [SERVICE_GID];
        let service = ServiceAccount::new(SERVICE_UID, &gids);

        // A private preset on that owner grants nothing to 10001:10000, so the
        // guard (with a live read/write baseline) must refuse it.
        let private = AclEntrySet::for_preset(AclPreset::Private, owner.gid, &[], false).unwrap();
        assert!(
            private
                .validate_for_service_account(owner, service, AccessRequirement::ReadWrite)
                .is_err(),
            "private must not be accepted"
        );

        // Group-write on the service gid is accepted.
        let group_owner = DatasetOwner {
            uid: SERVICE_UID,
            gid: SERVICE_GID,
        };
        let group_write =
            AclEntrySet::for_preset(AclPreset::GroupWrite, group_owner.gid, &[], false).unwrap();
        assert!(group_write
            .validate_for_service_account(group_owner, service, AccessRequirement::ReadWrite)
            .is_ok());
    }

    #[test]
    fn stricter_requirement_never_weakens_the_live_grant() {
        use crate::shares::acl::AccessRequirement;
        // Live grants write: the requirement must be read-write even if the
        // share is read-only, so a write cannot silently downgrade access.
        assert_eq!(
            stricter_requirement(
                AccessRequirement::ReadOnly,
                PosixPermission::READ_WRITE_EXECUTE
            ),
            AccessRequirement::ReadWrite
        );
        // Live grants only read: read-only is enough.
        assert_eq!(
            stricter_requirement(AccessRequirement::ReadOnly, PosixPermission::READ_EXECUTE),
            AccessRequirement::ReadOnly
        );
        // No live grant: fall back to the share's minimum.
        assert_eq!(
            stricter_requirement(AccessRequirement::ReadOnly, PosixPermission::NONE),
            AccessRequirement::ReadOnly
        );
        // A read-write share minimum is never weakened by a read-only live ACL.
        assert_eq!(
            stricter_requirement(AccessRequirement::ReadWrite, PosixPermission::READ_EXECUTE),
            AccessRequirement::ReadWrite
        );
    }

    #[test]
    fn ldap_group_gid_validation_accepts_canonical_primary_group_names() {
        assert!(valid_ldap_group_gid("naslos_users", 10000));
        assert!(valid_ldap_group_gid("naslos_admins", 23170));
        assert!(valid_ldap_group_gid("group10042", 10042));
        assert_eq!(crate::identity::canonical_group_gid("group10042"), 10042);
        assert!(!valid_ldap_group_gid("group10042", 10043));
        assert!(!valid_ldap_group_gid("naslos_users", 10001));
        assert!(!valid_ldap_group_gid("some_group", 10042));
        assert!(!valid_ldap_group_gid("naslos_users", 0));
    }

    #[test]
    fn share_allow_list_admits_a_named_group() {
        let share = Share {
            valid_groups: vec!["naslos_users".to_string()],
            ..Default::default()
        };
        let (allowed, reason) = share_allows_user(&share, "alice", &["naslos_users".to_string()]);
        assert!(allowed, "{reason}");
    }

    #[test]
    fn share_allow_list_denies_an_outsider() {
        let share = Share {
            valid_users: vec!["someoneelse".to_string()],
            ..Default::default()
        };
        let (allowed, reason) = share_allows_user(&share, "alice", &[]);
        assert!(!allowed, "{reason}");
    }
}
