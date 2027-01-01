//! User and group handlers (port of `api/internal/server/users*.go`).

use crate::json;
use crate::shares::PosixIdentity;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use std::sync::Arc;

/// 503 when the identity/LDAP client is not configured.
fn identity_unavailable(state: &AppState) -> Option<Response> {
    if state.identity.is_none() {
        return Some(json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "Identity/LDAP is not configured (check LDAP_HOST, LDAP_BIND_PASS_FILE, and that OpenLDAP is running)" }),
        ));
    }
    None
}

#[allow(clippy::result_large_err)]
fn identity(state: &AppState) -> Result<Arc<crate::identity::Client>, Response> {
    state.identity.clone().ok_or_else(|| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "Identity/LDAP is not configured" }),
        )
    })
}

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

// ---- Users ---------------------------------------------------------------

pub async fn users_get(State(state): State<Arc<AppState>>) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_people().await {
        Ok(people) => json(StatusCode::OK, serde_json::to_value(people).unwrap()),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

#[derive(Default, serde::Deserialize)]
struct CreateUserBody {
    #[serde(default)]
    uid: String,
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default)]
    email: String,
    #[serde(default, rename = "firstName")]
    first_name: String,
    #[serde(default, rename = "lastName")]
    last_name: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    groups: Vec<String>,
}

pub async fn users_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let req: CreateUserBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.uid.is_empty() || req.last_name.is_empty() {
        return bad_request("uid and lastName are required");
    }
    if req.password.is_empty() {
        return bad_request("password is required");
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let person = match client
        .create_person(
            &req.uid,
            &req.display_name,
            &req.email,
            &req.first_name,
            &req.last_name,
        )
        .await
    {
        Ok(p) => p,
        Err(e) => return bad_request(&e),
    };
    // Resolve POSIX ids before setting the LDAP password: a transient lookup
    // failure then cannot leave LDAP and Samba out of sync.
    let posix_ids = match resolve_posix_ids(&state, &req.uid).await {
        Ok(ids) => ids,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e, "partial": true }),
            )
        }
    };
    match client.set_password(&req.uid, &req.password).await {
        Ok(nt_hash) => {
            if let Err(e) = sync_smb_password_with_ids(&state, &req.uid, &nt_hash, posix_ids).await
            {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": e }),
                );
            }
        }
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    }
    for group in &req.groups {
        if let Err(e) = client.add_member(group, &req.uid).await {
            // The account exists now; a later group add failed. Report a
            // partial failure (500) so the caller cannot mistake it for a
            // clean create (R-077).
            tracing::error!(
                "user {} created but group membership failed: {e}",
                crate::logsafe::field(&req.uid)
            );
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e, "partial": true }),
            );
        }
    }
    if let Err(e) = super::shares::apply_shares_config(&state).await {
        tracing::warn!("user created but pushing the share access mirror failed: {e}");
    }
    json(StatusCode::CREATED, serde_json::to_value(person).unwrap())
}

pub async fn user_detail_get(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.get_person(&uid).await {
        Ok(p) => json(StatusCode::OK, serde_json::to_value(p).unwrap()),
        Err(e) => json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    }
}

#[derive(Default, serde::Deserialize)]
struct UpdateUserBody {
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default)]
    email: String,
    #[serde(default, rename = "firstName")]
    first_name: String,
    #[serde(default, rename = "lastName")]
    last_name: String,
    #[serde(default)]
    groups: Option<Vec<String>>,
}

pub async fn user_detail_put(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
    body: Body,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let req: UpdateUserBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(e) = client
        .update_person(
            &uid,
            &req.display_name,
            &req.email,
            &req.first_name,
            &req.last_name,
        )
        .await
    {
        return bad_request(&e);
    }

    if let Some(groups) = &req.groups {
        let person = match client.get_person(&uid).await {
            Ok(p) => p,
            Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
        };
        let mut desired = Vec::with_capacity(groups.len());
        for group in groups {
            match crate::identity::normalize_group_name(group) {
                Ok(normalized) => desired.push(normalized),
                Err(e) => return bad_request(&e),
            }
        }
        let (add, remove) = membership_delta(&person.groups, &desired, normalize_group);
        if !add.is_empty() || !remove.is_empty() {
            let membership_err = apply_membership_changes(
                &client,
                &MembershipTarget::UserGroups { uid: uid.clone() },
                &add,
                &remove,
            )
            .await;
            if let Err(e) = super::shares::apply_shares_config(&state).await {
                tracing::warn!("user updated but pushing the share access mirror failed: {e}");
            }
            if let Err(e) = membership_err {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": e }),
                );
            }
        }
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "user updated" }),
    )
}

pub async fn user_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    // Revoke the SMB account first: if the node rejects the new mirror, the
    // user must not be reported as deleted while still able to mount shares
    // (AUD-2611-T10-1).
    if let Err(e) = remove_smb_user(&state, &uid).await {
        return json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("user was not deleted: {e}") }),
        );
    }
    if let Err(e) = client.delete_person(&uid).await {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "error": format!("SMB access was removed but deleting the LDAP user failed: {e}")
            }),
        );
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "user deleted" }),
    )
}

#[derive(Default, serde::Deserialize)]
struct PasswordBody {
    #[serde(default)]
    password: String,
}

pub async fn user_password_post(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
    body: Body,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let req: PasswordBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.password.is_empty() {
        return bad_request("password is required");
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    // Resolve POSIX ids before changing LDAP, so a transient lookup failure
    // leaves both stores untouched.
    let posix_ids = match resolve_posix_ids(&state, &uid).await {
        Ok(ids) => ids,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };
    let nt_hash = match client.set_password(&uid, &req.password).await {
        Ok(h) => h,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };
    if let Err(e) = sync_smb_password_with_ids(&state, &uid, &nt_hash, posix_ids).await {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "password updated" }),
    )
}

pub async fn user_enable_post(
    State(state): State<Arc<AppState>>,
    Path((uid, action)): Path<(String, String)>,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let enabled = match action.as_str() {
        "enable" => true,
        "disable" => false,
        _ => return bad_request("invalid action"),
    };
    let result = if enabled {
        client.enable_person(&uid).await
    } else {
        client.disable_person(&uid).await
    };
    if let Err(e) = result {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    if let Err(e) = set_smb_user_enabled(&state, &uid, enabled).await {
        tracing::warn!(
            "could not mirror SMB account state for {}: {e}",
            crate::logsafe::field(&uid)
        );
        return json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "error": format!("the LDAP account was updated but the SMB mirror failed: {e}")
            }),
        );
    }
    let status = if enabled {
        "user enabled"
    } else {
        "user disabled"
    };
    json(StatusCode::OK, serde_json::json!({ "status": status }))
}

// ---- Groups --------------------------------------------------------------

pub async fn groups_get(State(state): State<Arc<AppState>>) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_groups().await {
        Ok(groups) => json(StatusCode::OK, serde_json::to_value(groups).unwrap()),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

#[derive(Default, serde::Deserialize)]
struct CreateGroupBody {
    #[serde(default)]
    cn: String,
    #[serde(default)]
    description: String,
}

pub async fn groups_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let req: CreateGroupBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.create_group(&req.cn, &req.description).await {
        Ok(g) => json(StatusCode::CREATED, serde_json::to_value(g).unwrap()),
        Err(e) => bad_request(&e),
    }
}

pub async fn group_detail_get(
    State(state): State<Arc<AppState>>,
    Path(cn): Path<String>,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.get_group(&cn).await {
        Ok(g) => json(StatusCode::OK, serde_json::to_value(g).unwrap()),
        Err(e) => json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    }
}

#[derive(Default, serde::Deserialize)]
struct UpdateGroupBody {
    #[serde(default)]
    members: Vec<String>,
}

pub async fn group_detail_put(
    State(state): State<Arc<AppState>>,
    Path(cn): Path<String>,
    body: Body,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let req: UpdateGroupBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let group = match client.get_group(&cn).await {
        Ok(g) => g,
        Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    };
    let (add, remove) = membership_delta(&group.members, &req.members, extract_uid);
    let membership_err = apply_membership_changes(
        &client,
        &MembershipTarget::GroupMembers { cn: cn.clone() },
        &add,
        &remove,
    )
    .await;
    // A partially applied membership change still has to reach the node so
    // the share mirror matches LDAP, but the request must not report success
    // (R-077): the end record and the response both carry the failure.
    if let Err(e) = super::shares::apply_shares_config(&state).await {
        tracing::warn!("group membership changed but pushing it to the node failed: {e}");
        return json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "error": format!("group membership changed in LDAP but the node was not updated: {e}")
            }),
        );
    }
    if let Err(e) = membership_err {
        tracing::error!(
            "group {} membership update failed (partial): {e}",
            crate::logsafe::field(&cn)
        );
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "error": format!("group membership updated only partially: {e}"),
                "partial": true
            }),
        );
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "group updated" }),
    )
}

pub async fn group_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(cn): Path<String>,
) -> Response {
    if let Some(resp) = identity_unavailable(&state) {
        return resp;
    }
    let client = match identity(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(e) = client.delete_group(&cn).await {
        return bad_request(&e);
    }
    if let Err(e) = super::shares::apply_shares_config(&state).await {
        tracing::warn!("group deleted but pushing it to the node failed: {e}");
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "group deleted" }),
    )
}

// ---- Helpers -------------------------------------------------------------

/// The entries to add/remove so that `current` becomes `desired`.
pub fn membership_delta(
    current: &[String],
    desired: &[String],
    normalize: impl Fn(&str) -> String,
) -> (Vec<String>, Vec<String>) {
    let mut present = std::collections::HashSet::new();
    for v in current {
        let v = normalize(v);
        if !v.is_empty() {
            present.insert(v);
        }
    }
    let mut wanted = std::collections::HashSet::new();
    for v in desired {
        let v = normalize(v);
        if !v.is_empty() {
            wanted.insert(v);
        }
    }

    let mut add = Vec::new();
    for v in desired {
        let v = normalize(v);
        if v.is_empty() || !present.insert(v.clone()) {
            continue;
        }
        add.push(v);
    }
    let mut remove = Vec::new();
    for v in current {
        let v = normalize(v);
        if v.is_empty() || !wanted.insert(v.clone()) {
            continue;
        }
        remove.push(v);
    }
    (add, remove)
}

/// Canonicalise an LDAP short group name (lowercase, trim, allowlist).
pub fn normalize_group(g: &str) -> String {
    match crate::identity::normalize_group_name(g) {
        Ok(n) => n,
        Err(_) => g.trim().to_lowercase(),
    }
}

use super::shares::extract_uid;

/// Apply every add then every remove, returning the first error.
async fn apply_membership_changes(
    client: &crate::identity::Client,
    target: &MembershipTarget,
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for item in add {
        let result = match target {
            MembershipTarget::UserGroups { uid } => client.add_member(item, uid).await,
            MembershipTarget::GroupMembers { cn } => client.add_member(cn, item).await,
        };
        if let Err(e) = result {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }
    for item in remove {
        let result = match target {
            MembershipTarget::UserGroups { uid } => client.remove_member(item, uid).await,
            MembershipTarget::GroupMembers { cn } => client.remove_member(cn, item).await,
        };
        if let Err(e) = result {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Which side of a membership change an item is: the user's groups, or a
/// group's members.
pub enum MembershipTarget {
    UserGroups { uid: String },
    GroupMembers { cn: String },
}

/// Resolve a user's POSIX uid/gid from LDAP before any password write.
pub(super) async fn resolve_posix_ids(state: &AppState, uid: &str) -> Result<(i32, i32), String> {
    let Some(identity) = state.identity.clone() else {
        return Err(format!(
            "cannot sync the SMB account for {uid}: Identity/LDAP is not configured to resolve POSIX ids"
        ));
    };
    identity.get_posix_ids(uid).await.map_err(|e| {
        tracing::warn!(
            "could not read POSIX ids for {}: {e}",
            crate::logsafe::field(uid)
        );
        format!("cannot sync the SMB account for {uid}: could not read POSIX ids: {e}")
    })
}

/// Restore the Samba mirror to its previous record (or remove a newly created
/// one) when a password sync fails after the upsert.
fn restore_smb_record(
    state: &AppState,
    uid: &str,
    previous: Option<&crate::shares::smbusers::SambaUser>,
) -> Result<(), String> {
    let mut store = state.samba_users.lock().unwrap();
    match previous {
        Some(prev) => {
            store.upsert(
                &PosixIdentity {
                    uid: prev.uid.clone(),
                    uid_num: prev.uid_number,
                    gid_num: prev.gid_number,
                    gecos: prev.gecos.clone(),
                    home_dir: String::new(),
                    shell: String::new(),
                },
                &prev.nt_hash,
            )?;
            store.set_enabled(&prev.uid, prev.enabled)?;
            Ok(())
        }
        None => store.remove(uid),
    }
}

/// Record the NT hash for already-resolved POSIX ids, persist it, and push the
/// account file to the node. On a push failure the previous Samba record is
/// restored/removed so a later share reconcile cannot resurrect the new hash.
pub(super) async fn sync_smb_password_with_ids(
    state: &AppState,
    uid: &str,
    nt_hash: &str,
    posix_ids: (i32, i32),
) -> Result<(), String> {
    if uid.is_empty() || nt_hash.is_empty() {
        return Err("uid and NT hash are required to sync an SMB account".to_string());
    }
    let (uid_number, gid_number) = posix_ids;
    let previous = state.samba_users.lock().unwrap().get(uid).cloned();
    state.samba_users.lock().unwrap().upsert(
        &PosixIdentity {
            uid: uid.to_string(),
            uid_num: uid_number,
            gid_num: gid_number,
            gecos: uid.to_string(),
            home_dir: String::new(),
            shell: String::new(),
        },
        nt_hash,
    )?;
    if let Err(e) = super::shares::apply_shares_config(state).await {
        let restored = restore_smb_record(state, uid, previous.as_ref());
        return Err(match restored {
            Ok(()) => format!("SMB account recorded but pushing it to the node failed: {e}"),
            Err(restore_error) => format!(
                "SMB account recorded but pushing it to the node failed: {e}; restoring the previous SMB account also failed: {restore_error}"
            ),
        });
    }
    Ok(())
}

/// Record the NT hash, persist it, and push the account file to the node.
pub(super) async fn sync_smb_password(
    state: &AppState,
    uid: &str,
    nt_hash: &str,
) -> Result<(), String> {
    let posix_ids = resolve_posix_ids(state, uid).await?;
    sync_smb_password_with_ids(state, uid, nt_hash, posix_ids).await
}

async fn remove_smb_user(state: &AppState, uid: &str) -> Result<(), String> {
    state.samba_users.lock().unwrap().remove(uid)?;
    if let Err(e) = super::shares::apply_shares_config(state).await {
        return Err(format!(
            "SMB account removed but pushing it to the node failed: {e}"
        ));
    }
    Ok(())
}

async fn set_smb_user_enabled(state: &AppState, uid: &str, enabled: bool) -> Result<(), String> {
    state
        .samba_users
        .lock()
        .unwrap()
        .set_enabled(uid, enabled)?;
    if let Err(e) = super::shares::apply_shares_config(state).await {
        return Err(format!(
            "SMB account state recorded but pushing it to the node failed: {e}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        membership_delta, sync_smb_password, sync_smb_password_with_ids, user_password_post,
    };
    use crate::state::AppState;
    use axum::body::Body;
    use axum::extract::{Path, State};
    use std::sync::Arc;

    #[tokio::test]
    async fn smb_sync_refuses_instead_of_writing_uid_zero_when_identity_fails() {
        let mut state = AppState::for_test("test-secret");
        let error = sync_smb_password(&state, "alice", "0123456789abcdef0123456789abcdef")
            .await
            .expect_err("a missing identity client must not write uid/gid 0");
        assert!(error.contains("POSIX ids"), "{error}");
        assert!(state.samba_users.lock().unwrap().list().is_empty());

        let cfg = crate::identity::Config {
            host: "127.0.0.1".into(),
            port: 1,
            base_dn: "dc=example,dc=test".into(),
            bind_dn: "cn=admin,dc=example,dc=test".into(),
            bind_pass: "unused".into(),
            ca_cert_path: String::new(),
            use_tls: false,
        };
        state.identity = Some(Arc::new(
            crate::identity::Client::new(&cfg).expect("identity client"),
        ));
        let error = sync_smb_password(&state, "alice", "0123456789abcdef0123456789abcdef")
            .await
            .expect_err("a failed POSIX id lookup must not write uid/gid 0");
        assert!(error.contains("POSIX ids"), "{error}");
        assert!(
            state.samba_users.lock().unwrap().list().is_empty(),
            "no SMB record may be written without real POSIX ids"
        );
    }

    fn normalize(s: &str) -> String {
        s.trim().to_lowercase()
    }

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn case_whitespace_duplicates_and_empties_are_normalized() {
        let current = owned(&[" Alice ", "bob", ""]);
        let desired = owned(&["alice", "CAROL", "carol"]);
        let (add, remove) = membership_delta(&current, &desired, normalize);
        assert_eq!(
            add,
            vec!["carol".to_string()],
            "only the new normalized name should be added: {add:?}"
        );
        assert_eq!(
            remove,
            vec!["bob".to_string()],
            "only the missing normalized name should be removed: {remove:?}"
        );
    }

    #[test]
    fn identical_sets_produce_empty_deltas() {
        let current = owned(&["a", "b"]);
        let desired = owned(&["b", "a"]);
        let (add, remove) = membership_delta(&current, &desired, normalize);
        assert!(add.is_empty(), "no additions expected: {add:?}");
        assert!(remove.is_empty(), "no removals expected: {remove:?}");
    }

    #[test]
    fn additions_only_report_new_names() {
        let desired = owned(&["alpha", "Beta"]);
        let (add, remove) = membership_delta(&[], &desired, normalize);
        assert_eq!(
            add,
            vec!["alpha".to_string(), "beta".to_string()],
            "new names should be added normalized: {add:?}"
        );
        assert!(
            remove.is_empty(),
            "nothing to remove from an empty set: {remove:?}"
        );
    }

    #[test]
    fn removals_only_report_missing_names() {
        let current = owned(&["alpha", "Beta"]);
        let (add, remove) = membership_delta(&current, &[], normalize);
        assert!(
            add.is_empty(),
            "nothing to add when the desired set is empty: {add:?}"
        );
        assert_eq!(
            remove,
            vec!["alpha".to_string(), "beta".to_string()],
            "removed names should be reported normalized: {remove:?}"
        );
    }

    #[test]
    fn empty_inputs_produce_empty_deltas() {
        let (add, remove) = membership_delta(&[], &[], normalize);
        assert!(
            add.is_empty() && remove.is_empty(),
            "empty inputs should yield empty deltas: add={add:?} remove={remove:?}"
        );
    }
    fn samba_store_with_previous(path: &str, uid: &str, hash: &str) {
        let record = serde_json::json!([{
            "uid": uid,
            "uidNumber": 1000,
            "gidNumber": 1000,
            "gecos": "Alice",
            "ntHash": hash,
            "passwordSetAt": null,
            "enabled": true
        }]);
        std::fs::write(path, record.to_string()).unwrap();
    }

    #[tokio::test]
    async fn a_failed_smb_push_restores_the_previous_samba_record() {
        let dir = tempfile::tempdir().unwrap();
        let smb_path = dir.path().join("smbusers.json");
        samba_store_with_previous(
            &smb_path.display().to_string(),
            "alice",
            "00000000000000000000000000000001",
        );
        let shares_path = dir.path().join("shares.json");
        std::fs::write(&shares_path, b"{not json").unwrap();

        let mut state = AppState::for_test("test-secret");
        state.samba_users = std::sync::Mutex::new(crate::shares::SambaUserStore::new(
            &smb_path.display().to_string(),
        ));
        state.shares = std::sync::Mutex::new(crate::shares::Manager::new(
            &shares_path.display().to_string(),
            "/var/mnt",
        ));
        let error = sync_smb_password_with_ids(
            &state,
            "alice",
            "ffffffffffffffffffffffffffffffff",
            (1001, 1001),
        )
        .await
        .expect_err("the corrupt share store makes the push fail");
        assert!(error.contains("pushing it to the node failed"), "{error}");
        let store = state.samba_users.lock().unwrap();
        let restored = store
            .get("alice")
            .expect("the previous account is restored");
        assert_eq!(restored.nt_hash, "00000000000000000000000000000001");
        assert_eq!(restored.uid_number, 1000);
        assert_eq!(restored.gid_number, 1000);
    }

    #[tokio::test]
    async fn a_failed_smb_push_removes_a_newly_created_samba_record() {
        let dir = tempfile::tempdir().unwrap();
        let smb_path = dir.path().join("smbusers.json");
        let shares_path = dir.path().join("shares.json");
        std::fs::write(&shares_path, b"{not json").unwrap();
        let mut state = AppState::for_test("test-secret");
        state.samba_users = std::sync::Mutex::new(crate::shares::SambaUserStore::new(
            &smb_path.display().to_string(),
        ));
        state.shares = std::sync::Mutex::new(crate::shares::Manager::new(
            &shares_path.display().to_string(),
            "/var/mnt",
        ));
        let error = sync_smb_password_with_ids(
            &state,
            "bob",
            "ffffffffffffffffffffffffffffffff",
            (1001, 1001),
        )
        .await
        .expect_err("the corrupt share store makes the push fail");
        assert!(error.contains("pushing it to the node failed"), "{error}");
        assert!(state.samba_users.lock().unwrap().get("bob").is_none());
    }

    #[tokio::test]
    async fn admin_password_change_resolves_posix_ids_before_setting_the_ldap_password() {
        let mut state = AppState::for_test("test-secret");
        let cfg = crate::identity::Config {
            host: "127.0.0.1".into(),
            port: 1,
            base_dn: "dc=example,dc=test".into(),
            bind_dn: "cn=admin,dc=example,dc=test".into(),
            bind_pass: "unused".into(),
            ca_cert_path: String::new(),
            use_tls: false,
        };
        state.identity = Some(Arc::new(
            crate::identity::Client::new(&cfg).expect("identity client"),
        ));
        let response = user_password_post(
            State(Arc::new(state)),
            Path("alice".to_string()),
            Body::from(r#"{"password":"NewPass1"}"#),
        )
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            body.contains("POSIX ids"),
            "the lookup must run before set_password: {body}"
        );
    }
}
