//! Base-domain handlers (port of `api/internal/server/domains.go`).

use crate::certs::Domain;
use crate::json;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use std::collections::HashMap;
use std::sync::Arc;

/// A domain create/update body: the domain fields plus the selected provider's
/// credential `fields`. `solver` is write-only in responses, so an update that
/// omits it must preserve the stored value; `solver_submitted` distinguishes
/// an omitted key from an explicit `null`/empty object.
#[derive(Default, serde::Deserialize)]
struct DomainRequest {
    #[serde(flatten)]
    domain: Domain,
    #[serde(default)]
    fields: Option<HashMap<String, String>>,
    #[serde(skip)]
    solver_submitted: bool,
    /// Presence flags for record fields whose omission must preserve the
    /// stored value. The serde defaults make an omitted key look like an
    /// empty one, so the raw body is inspected before decoding.
    #[serde(skip)]
    environment_submitted: bool,
    #[serde(skip)]
    acme_email_submitted: bool,
    #[serde(skip)]
    app_records_submitted: bool,
}

/// Decode a domain request while recording which omission-sensitive keys were
/// present.
#[allow(clippy::result_large_err)]
async fn read_domain_request(body: Body) -> Result<DomainRequest, Response> {
    let value: serde_json::Value = super::zfs::read_json(body).await?;
    let solver_submitted = value.get("solver").is_some();
    let environment_submitted = value.get("environment").is_some();
    let acme_email_submitted = value.get("acmeEmail").is_some();
    let app_records_submitted = value.get("appRecordsDdnsEntry").is_some();
    let mut req: DomainRequest = serde_json::from_value(value).map_err(|e| {
        json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": e.to_string() }),
        )
    })?;
    req.solver_submitted = solver_submitted;
    req.environment_submitted = environment_submitted;
    req.acme_email_submitted = acme_email_submitted;
    req.app_records_submitted = app_records_submitted;
    Ok(req)
}

fn solver_is_explicitly_empty(solver: &serde_json::Value) -> bool {
    solver.is_null() || solver.as_object().map(|m| m.is_empty()).unwrap_or(false)
}

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

/// The base domains an app exposure may use: the primary first, then every
/// registered domain, de-duplicated.
pub fn selectable_domains(state: &AppState) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut add = |d: String| {
        if d.is_empty() || !seen.insert(d.clone()) {
            return;
        }
        out.push(d);
    };
    add(state.base_domain.clone());
    for d in state.domains.list() {
        add(d.base_domain);
    }
    out
}

/// The domains Authelia protects: the primary plus the chart seed plus any
/// store domain promoted to SSO.
pub fn effective_sso_domains(state: &AppState) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut add = |d: String| {
        if d.is_empty() || !seen.insert(d.clone()) {
            return;
        }
        out.push(d);
    };
    add(state.base_domain.clone());
    for d in &state.sso_domains {
        add(d.clone());
    }
    for d in state.domains.list() {
        if d.sso {
            add(d.base_domain);
        }
    }
    out
}

/// Whether a non-empty base domain is one of the configured domains.
pub fn base_domain_selectable(state: &AppState, base_domain: &str) -> bool {
    selectable_domains(state).iter().any(|d| d == base_domain)
}

/// Installed apps whose exposure requires auth on the given base domain.
fn apps_using_auth(state: &AppState, base_domain: &str) -> Vec<String> {
    let Some(manager) = &state.app_manager else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for rec in manager.records() {
        if !rec.exposure.auth {
            continue;
        }
        let domain = if rec.base_domain.is_empty() {
            state.base_domain.clone()
        } else {
            rec.base_domain.clone()
        };
        if domain == base_domain {
            names.push(rec.name);
        }
    }
    names.sort();
    names
}

/// Exact non-domain hosts Authelia must also protect: the current NetBird IP
/// for the D8 raw-IP rescue dashboard (FR-NB-11).
pub fn effective_sso_raw_hosts(state: &AppState) -> Vec<String> {
    state
        .remote_access
        .raw_sso_host()
        .filter(|host| !host.trim().is_empty())
        .into_iter()
        .collect()
}

/// Re-render the Authelia cookies/rules fragments (domain or raw-host change).
pub(crate) async fn sync_sso_state(state: &AppState) -> Result<(), String> {
    let Some(sso) = &state.sso else {
        return Ok(());
    };
    sso.sync(
        &effective_sso_domains(state),
        &effective_sso_raw_hosts(state),
    )
    .await
}

/// Redact credential-bearing values from a runtime error before it is stored
/// or echoed. A failed cert-manager apply can quote the rendered Issuer, which
/// for a passthrough solver is the operator-supplied (credential-bearing)
/// solver object; provider config values that the GET projection already
/// treats as sensitive can leak the same way.
fn redact_error(domain: &Domain, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut needles: Vec<String> = Vec::new();
    if let Some(solver) = &domain.solver {
        collect_solver_strings(solver, &mut needles);
    }
    for (key, value) in &domain.provider_config {
        if crate::server::config_export::is_sensitive_key(key)
            || crate::server::config_export::is_free_form_value_key(key)
            || crate::server::config_export::value_looks_sensitive(value)
        {
            needles.push(value.clone());
        }
    }
    // Longest first, so a needle embedded in a longer one is replaced whole.
    needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
    let mut out = text.to_string();
    for needle in needles {
        // Very short values would corrupt ordinary words in the message.
        if needle.trim().len() >= 4 {
            out = out.replace(&needle, "[redacted]");
        }
    }
    out
}

fn collect_solver_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_solver_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_solver_strings(item, out);
            }
        }
        _ => {}
    }
}

/// The GET projection of a domain. The cert-manager `solver` and any
/// credential-bearing `providerConfig` values are never echoed; only their
/// presence is reported. `lastError` is sanitized against the stored solver
/// and provider values, because an apply error can quote them.
fn domain_view(domain: &Domain) -> serde_json::Value {
    let mut value = serde_json::to_value(domain).unwrap_or_default();
    let mut safe = serde_json::Map::new();
    let mut redacted: Vec<String> = Vec::new();
    for (key, val) in &domain.provider_config {
        if crate::server::config_export::is_sensitive_key(key)
            || crate::server::config_export::is_free_form_value_key(key)
            || crate::server::config_export::value_looks_sensitive(val)
        {
            redacted.push(key.clone());
        } else {
            safe.insert(key.clone(), serde_json::json!(val));
        }
    }
    redacted.sort();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("solver");
        obj.insert(
            "solverConfigured".to_string(),
            serde_json::json!(domain.solver.is_some()),
        );
        if safe.is_empty() {
            obj.remove("providerConfig");
        } else {
            obj.insert(
                "providerConfig".to_string(),
                serde_json::Value::Object(safe),
            );
        }
        if !redacted.is_empty() {
            obj.insert(
                "redactedProviderConfigKeys".to_string(),
                serde_json::json!(redacted),
            );
        }
        if !domain.last_error.is_empty() {
            obj.insert(
                "lastError".to_string(),
                serde_json::json!(redact_error(domain, &domain.last_error)),
            );
        }
    }
    value
}

/// `GET|POST /api/domains`
pub async fn domains_get(State(state): State<Arc<AppState>>) -> Response {
    let domains: Vec<serde_json::Value> = state
        .domains
        .list()
        .iter()
        .map(|domain| {
            let mut value = domain_view(domain);
            value["appRecordsSupported"] =
                serde_json::json!(crate::dnsrecords::provider_supported(&domain.dns_provider));
            value
        })
        .collect();
    json(
        StatusCode::OK,
        serde_json::json!({
            "domains": domains,
            "certManager": state.certs.is_some(),
            "baseDomain": state.base_domain,
            "selectableDomains": selectable_domains(&state),
            "ssoDomains": effective_sso_domains(&state),
        }),
    )
}

/// 503 while the domain store did not load: mutations must fail closed
/// BEFORE any cluster side effect (credential Secrets, Issuers,
/// Certificates, DNS records), so a corrupt registry cannot leave partial
/// cluster state behind.
fn domain_store_unavailable(state: &AppState) -> Option<Response> {
    state.domains.require_loaded().err().map(|error| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": error }),
        )
    })
}

pub async fn domains_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Some(response) = domain_store_unavailable(&state) {
        return response;
    }
    let mut req = match read_domain_request(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    req.domain.primary = false;
    upsert_domain(&state, req, StatusCode::CREATED).await
}

/// `GET|PUT|DELETE /api/domains/{name}`
pub async fn domain_detail_get(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    match state.domains.get(&name) {
        Ok(d) => {
            let mut value = domain_view(&d);
            value["appRecordsSupported"] =
                serde_json::json!(crate::dnsrecords::provider_supported(&d.dns_provider));
            json(StatusCode::OK, value)
        }
        Err(e) => json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    }
}

pub async fn domain_detail_put(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    if let Some(response) = domain_store_unavailable(&state) {
        return response;
    }
    let mut req = match read_domain_request(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    // The path names the record; a body that renames the domain would create
    // or overwrite a different record than the URL and audit target claim.
    if !req.domain.base_domain.is_empty() && req.domain.base_domain != name {
        return bad_request("baseDomain in the request body must match the domain in the path");
    }
    req.domain.base_domain = name;
    upsert_domain(&state, req, StatusCode::OK).await
}

pub async fn domain_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    if let Some(response) = domain_store_unavailable(&state) {
        return response;
    }
    if let Err(e) = state.domains.get(&name) {
        return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e }));
    }
    let current_sso;
    {
        let _reconcile = state.remote_access.lock_reconcile().await;
        // Re-read under the reconcile lock: a concurrent DELETE may already
        // have removed the domain, and a concurrent upsert may have updated
        // its provider/solver. Never apply stale certificate resources.
        let current = match state.domains.get(&name) {
            Ok(d) => d,
            Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
        };
        current_sso = current.sso;
        // Remove owned app records before the domain (and its credentials) goes
        // away, so the provider API is still reachable. Serialize the whole
        // window with remote-access reconciliation so a poll cannot recreate
        // the management record after cleanup and before the domain disappears.
        if let Some(manager) = &state.app_manager {
            if let Err(e) = manager.remove_dns_for_domain(&name).await {
                restore_app_dns(&state, &name).await;
                drop(_reconcile);
                crate::remote_access::reconcile_now(&state).await;
                crate::server::share_links::reconcile_public_reach_after_domain_change(&state)
                    .await;
                return json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": format!(
                            "removing the owned app DNS records for {name} failed: {e}"
                        )
                    }),
                );
            }
        }
        if let Err(e) =
            crate::remote_access::remove_managed_dns_for_domain_locked(&state, &name).await
        {
            restore_app_dns(&state, &name).await;
            // If the provider delete succeeded but refresh/pending cleanup
            // failed, the management A is gone; re-reconcile it while the
            // domain is still present. When the live record still exists (a
            // plain delete failure), keep the surfaced error state untouched.
            let management_gone = match state.remote_access.dns_state() {
                Some(state) => !state.owned || state.record_id.is_empty(),
                None => true,
            };
            drop(_reconcile);
            if management_gone {
                crate::remote_access::reconcile_now(&state).await;
                crate::server::share_links::reconcile_public_reach_after_domain_change(&state)
                    .await;
            }
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!(
                        "removing the managed remote-access DNS record for {name} failed: {e}"
                    )
                }),
            );
        }
        if let Err(e) =
            crate::server::share_links::remove_share_public_dns_for_domain_locked(&state, &name)
                .await
        {
            restore_app_dns(&state, &name).await;
            drop(_reconcile);
            crate::remote_access::reconcile_now(&state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(&state).await;
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!(
                        "removing the owned share public DNS record for {name} failed: {e}"
                    )
                }),
            );
        }
        if let Some(certs) = &state.certs {
            if let Err(e) = certs.delete(&current).await {
                // Roll back while still holding the reconcile lock, using the
                // current stored entry (never a stale pre-lock snapshot or a
                // domain another request already deleted).
                if let Ok(stored) = state.domains.get(&name) {
                    if let Err(apply_err) = certs.apply(&stored).await {
                        tracing::warn!(
                            "could not restore cert-manager resources for domain {}: {}",
                            crate::logsafe::field(&name),
                            crate::logsafe::field(&redact_error(&stored, &apply_err))
                        );
                    }
                }
                restore_app_dns(&state, &name).await;
                drop(_reconcile);
                crate::remote_access::reconcile_now(&state).await;
                crate::server::share_links::reconcile_public_reach_after_domain_change(&state)
                    .await;
                return json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e }));
            }
        }
        if let Err(e) = state.domains.delete(&name) {
            // Store::delete restores the entry on a persistence failure, so a
            // re-read gives the current domain; apply while still locked.
            if let Some(certs) = &state.certs {
                if let Ok(stored) = state.domains.get(&name) {
                    if let Err(apply_err) = certs.apply(&stored).await {
                        tracing::warn!(
                            "could not restore cert-manager resources for domain {}: {}",
                            crate::logsafe::field(&name),
                            crate::logsafe::field(&redact_error(&stored, &apply_err))
                        );
                    }
                }
            }
            restore_app_dns(&state, &name).await;
            drop(_reconcile);
            crate::remote_access::reconcile_now(&state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(&state).await;
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    }
    if current_sso || name == state.base_domain {
        if let Err(e) = sync_sso_state(&state).await {
            tracing::warn!(
                "Authelia SSO sync after removing {} failed: {e}",
                crate::logsafe::field(&name)
            );
        }
    }
    crate::remote_access::reconcile_now(&state).await;
    crate::server::share_links::reconcile_public_reach_after_domain_change(&state).await;
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "domain removed", "name": name }),
    )
}

/// `POST /api/domains/{name}/sso`
pub async fn domain_sso_post(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    if let Some(response) = domain_store_unavailable(&state) {
        return response;
    }
    #[derive(Default, serde::Deserialize)]
    struct Req {
        #[serde(default)]
        enabled: bool,
    }
    let req: Req = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if name == state.base_domain {
        return bad_request("the primary domain is always an SSO domain");
    }
    if let Err(e) = state.domains.get(&name) {
        return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e }));
    }
    if !req.enabled {
        if state.sso_domains.iter().any(|d| d == &name) {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": "this domain is declared in the chart's SSO list (SSO_DOMAINS); remove it from values before demoting" }),
            );
        }
        let apps = apps_using_auth(&state, &name);
        if !apps.is_empty() {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!("cannot disable SSO: installed apps still require auth on {name}: {}", apps.join(", ")) }),
            );
        }
    }
    let domain = match state.domains.update(&name, |d| {
        d.sso = req.enabled;
        d.updated_at = Some(chrono::Utc::now());
    }) {
        Ok(d) => d,
        Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    };
    if let Err(e) = sync_sso_state(&state).await {
        tracing::warn!("Authelia SSO sync failed: {e}");
    }
    crate::remote_access::reconcile_now(&state).await;
    crate::server::share_links::reconcile_public_reach_after_domain_change(&state).await;
    json(
        StatusCode::OK,
        serde_json::json!({
            "domain": domain_view(&domain),
            "domains": state.domains.list().iter().map(domain_view).collect::<Vec<_>>(),
            "ssoDomains": effective_sso_domains(&state),
        }),
    )
}

/// `GET /api/domains/{name}/certificate`
pub async fn domain_certificate_get(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let domain = match state.domains.get(&name) {
        Ok(d) => d,
        Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    };
    let Some(certs) = &state.certs else {
        return json(
            StatusCode::OK,
            serde_json::json!({
                "status": "unavailable",
                "reason": "cert-manager is not installed",
                "secretName": domain.secret_name(),
            }),
        );
    };
    match certs.status(&domain).await {
        Ok(status) => json(StatusCode::OK, status),
        Err(e) => json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e })),
    }
}

async fn upsert_domain(state: &Arc<AppState>, req: DomainRequest, status: StatusCode) -> Response {
    let DomainRequest {
        mut domain,
        fields,
        solver_submitted,
        environment_submitted,
        acme_email_submitted,
        app_records_submitted,
    } = req;
    // An explicitly submitted blank app-record target clears the link; an
    // omitted key is restored from the stored record below.
    if domain
        .app_records_ddns_entry
        .as_deref()
        .map(str::trim)
        .map(|id| id.is_empty())
        .unwrap_or(false)
    {
        domain.app_records_ddns_entry = None;
    }
    let existing = state.domains.get(&domain.base_domain).ok();
    // Reject a malformed name before touching provider fields or a Secret, and
    // keep the DNS error ahead of the provider-field errors.
    if !crate::certs::is_dns1123_subdomain(&domain.base_domain) {
        return bad_request(&format!(
            "base domain {:?} is not a valid DNS name",
            domain.base_domain
        ));
    }
    let provider_changed = existing
        .as_ref()
        .map(|prev| prev.dns_provider != domain.dns_provider)
        .unwrap_or(false);
    // A provider change swaps the credential model. Demand the new provider's
    // fields unless the target renders no provider-supplied credentials:
    // passthrough uses the submitted raw solver, a provider with no secret
    // credential fields (rfc2136) renders from config/defaults, and a caller
    // may name an out-of-band credentials Secret with its providerConfig (the
    // MCP `domain_update` path). Everything else would point the new solver at
    // the old provider's Secret keys.
    let no_fields = fields.as_ref().map(|f| f.is_empty()).unwrap_or(true);
    let submitted_credentials = !domain.credentials_secret.is_empty();
    if provider_changed {
        let solver_ready = solver_submitted
            && domain
                .solver
                .as_ref()
                .map(|solver| !solver_is_explicitly_empty(solver))
                .unwrap_or(false);
        if let Some(provider) = state.providers.get(&domain.dns_provider) {
            if provider.is_passthrough() {
                // The raw solver is the whole credential model: never fall back
                // to a stale solver from the previous provider.
                if !solver_ready {
                    return bad_request(
                        "changing dnsProvider to passthrough requires submitting a solver",
                    );
                }
            } else if no_fields
                && !submitted_credentials
                && provider_change_requires_fields(provider)
            {
                return bad_request(
                    "changing dnsProvider requires submitting the new provider's fields",
                );
            }
        }
    }
    // Preserve write-only fields that an update omitted. The UI never receives
    // the solver or credential values back, so omission must not erase them.
    // The MCP tools send a partial body, so an omitted environment/acmeEmail/
    // app-record link must keep the stored value instead of resetting the
    // record (the UI sends them explicitly; explicit values still apply).
    if let Some(prev) = &existing {
        if !environment_submitted {
            domain.environment = prev.environment.clone();
        }
        if !acme_email_submitted {
            domain.acme_email = prev.acme_email.clone();
        }
        if !app_records_submitted {
            domain.app_records_ddns_entry = prev.app_records_ddns_entry.clone();
        }
        // Primary and SSO are server-owned (the chart owns the primary domain
        // and POST /api/domains/{domain}/sso owns SSO); neither UI nor MCP
        // sends them on update.
        domain.primary = prev.primary;
        domain.sso = prev.sso;
        if domain.credentials_secret.is_empty() {
            domain.credentials_secret = prev.credentials_secret.clone();
        }
        if !solver_submitted {
            domain.solver = prev.solver.clone();
        }
        // A provider change never inherits the old provider's config: the
        // submitted config is either used as-is (out-of-band Secret) or
        // recomputed from the new provider's fields/defaults.
        if fields.is_none() && !provider_changed {
            domain.provider_config = prev.provider_config.clone();
        }
    }
    // Default a blank environment only after omission preservation: an omitted
    // value on an update keeps the stored server/PKI environment, while an
    // explicit empty value still takes the documented staging default.
    if domain.environment.is_empty() {
        domain.environment = "staging".to_string();
    }
    // An explicit empty solver clears it only for provider-rendered solvers;
    // passthrough still needs one and is rejected by `validate` below.
    if solver_submitted
        && domain
            .solver
            .as_ref()
            .map(solver_is_explicitly_empty)
            .unwrap_or(false)
    {
        domain.solver = None;
    }
    if let Err(e) = validate_app_records(state, &domain) {
        return bad_request(&e);
    }
    // A create or provider change may name a credentials Secret the operator
    // already provisioned out of band (the documented MCP `domain_create` and
    // `domain_update` paths: credentialsSecret plus providerConfig, no fields).
    // In that case the Secret name and the submitted config are validated, but
    // the provider's fields are not required because the resolver cannot write
    // the Secret it cannot see.
    let supplied_credentials_only =
        no_fields && submitted_credentials && (existing.is_none() || provider_changed);
    // Resolve the provider fields on every write, not only when `fields` was
    // submitted: an omitted key preserves the stored config, but a create or a
    // provider change must still satisfy the provider's required secret fields
    // and the effective solver must be re-validated (I-3).
    let submitted_fields = fields.unwrap_or_default();
    let enforce_credentials =
        !supplied_credentials_only && (existing.is_none() || provider_changed);
    // Resolve and validate EVERYTHING before taking the reconcile lock or
    // deleting any live managed DNS record: a rejected update must be
    // non-destructive (review findings 3/4).
    let resolved = match resolve_domain_fields(
        state,
        &mut domain,
        &submitted_fields,
        existing.as_ref(),
        enforce_credentials,
        provider_changed,
        supplied_credentials_only,
    ) {
        Ok(resolved) => resolved,
        Err(e) => return bad_request(&e),
    };
    if let Err(e) = domain.validate() {
        return bad_request(&e);
    }
    let cleanup_managed_dns = existing.is_some() && resolved.changes_secret_or_config;
    let secret_will_change =
        !resolved.secret_values.is_empty() || !resolved.removed_secret_keys.is_empty();
    // Hold the reconcile lock across cleanup, credential Secret writes,
    // cert-manager apply and the store upsert so poll/status cannot race a
    // provider/credential switch with the old or new credentials.
    let reconcile_guard = state.remote_access.lock_reconcile().await;
    let secret_snapshot = if secret_will_change {
        match snapshot_domain_secret(state, &resolved.secret_name).await {
            Ok(snapshot) => snapshot,
            Err(e) => {
                return json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": format!("snapshotting the credentials before writing: {e}")
                    }),
                );
            }
        }
    } else {
        SecretSnapshot::empty()
    };
    if cleanup_managed_dns {
        // Owned app records (Public CNAMEs and Private A records) capture the
        // old provider/credentials identity. Delete them while the old Secret
        // is still in place, BEFORE writing the new provider/credentials.
        if let Some(manager) = &state.app_manager {
            if let Err(e) = manager.remove_dns_for_domain(&domain.base_domain).await {
                restore_app_dns(state, &domain.base_domain).await;
                drop(reconcile_guard);
                crate::remote_access::reconcile_now(state).await;
                crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
                return json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": format!(
                            "removing the owned app DNS records before changing the domain failed: {e}"
                        )
                    }),
                );
            }
        }
        if let Err(e) =
            crate::remote_access::remove_managed_dns_for_domain_locked(state, &domain.base_domain)
                .await
        {
            restore_app_dns(state, &domain.base_domain).await;
            drop(reconcile_guard);
            crate::remote_access::reconcile_now(state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!(
                        "removing the managed remote-access DNS record before changing the domain failed: {e}"
                    )
                }),
            );
        }
        if let Err(e) = crate::server::share_links::remove_share_public_dns_for_domain_locked(
            state,
            &domain.base_domain,
        )
        .await
        {
            restore_app_dns(state, &domain.base_domain).await;
            drop(reconcile_guard);
            crate::remote_access::reconcile_now(state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!(
                        "removing the owned share public DNS record before changing the domain failed: {e}"
                    )
                }),
            );
        }
    }
    if let Err(e) = write_resolved_domain_fields(state, &mut domain, &resolved).await {
        restore_domain_secret(state, &secret_snapshot).await;
        if cleanup_managed_dns {
            restore_app_dns(state, &domain.base_domain).await;
        }
        drop(reconcile_guard);
        if cleanup_managed_dns {
            crate::remote_access::reconcile_now(state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
        }
        return bad_request(&e);
    }
    let now = chrono::Utc::now();
    if let Some(prev) = &existing {
        domain.created_at = prev.created_at;
    } else {
        domain.created_at = Some(now);
    }
    domain.updated_at = Some(now);

    match &state.certs {
        Some(certs) => match certs.apply(&domain).await {
            Ok(()) => domain.last_error.clear(),
            Err(e) => domain.last_error = redact_error(&domain, &e),
        },
        None => domain.last_error = "cert-manager is not installed".to_string(),
    }
    if let Err(e) = state.domains.upsert(domain.clone()) {
        restore_domain_secret(state, &secret_snapshot).await;
        if let Some(certs) = &state.certs {
            match &existing {
                Some(previous) => {
                    let _ = certs.apply(previous).await;
                }
                None => {
                    if let Err(delete_err) = certs.delete(&domain).await {
                        tracing::warn!(
                            "could not roll back cert-manager resources for domain {}: {delete_err}",
                            crate::logsafe::field(&domain.base_domain)
                        );
                    }
                }
            }
        }
        if cleanup_managed_dns {
            restore_app_dns(state, &domain.base_domain).await;
        }
        drop(reconcile_guard);
        if cleanup_managed_dns {
            crate::remote_access::reconcile_now(state).await;
            crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
        }
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    drop(reconcile_guard);
    if let Some(manager) = &state.app_manager {
        manager.reconcile_dns_for_domain(&domain.base_domain).await;
    }
    crate::remote_access::reconcile_now(state).await;
    crate::server::share_links::reconcile_public_reach_after_domain_change(state).await;
    let mut value = domain_view(&domain);
    value["appRecordsSupported"] =
        serde_json::json!(crate::dnsrecords::provider_supported(&domain.dns_provider));
    json(status, value)
}

/// Validate the opt-in link between a domain and a DDNS entry.
fn validate_app_records(state: &AppState, domain: &Domain) -> Result<(), String> {
    let Some(entry_id) = domain
        .app_records_ddns_entry
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(());
    };
    if !crate::dnsrecords::provider_supported(&domain.dns_provider) {
        return Err(format!(
            "provider {:?} cannot create app DNS records; use ovh or cloudflare",
            domain.dns_provider
        ));
    }
    let Some(manager) = &state.ddns else {
        return Err("dynamic DNS is not enabled; app DNS records need a DDNS entry".to_string());
    };
    let entry = manager.store().get(entry_id)?;
    if entry.record.trim().starts_with("*.") {
        return Err("a wildcard DDNS entry cannot be an app-record target".to_string());
    }
    Ok(())
}

/// Whether a provider's solver renders credentials from its fields. Such a
/// provider needs a `fields` submission (or an out-of-band Secret) when it is
/// the target of a provider change.
fn provider_change_requires_fields(provider: &crate::providers::Provider) -> bool {
    provider.fields_for("cert").iter().any(|field| field.secret)
}

/// Resolved provider fields/config before any Secret write or DNS cleanup.
struct ResolvedDomainFields {
    secret_name: String,
    secret_values: HashMap<String, String>,
    removed_secret_keys: Vec<String>,
    changes_secret_or_config: bool,
}

/// Resolve and validate the provider, providerConfig, solver and credential
/// Secret name WITHOUT writing the Secret, certs, DNS or the domain store.
/// Callers must run this and `domain.validate()` before taking the reconcile
/// lock or deleting any existing managed DNS record (review findings 3/4).
fn resolve_domain_fields(
    state: &Arc<AppState>,
    domain: &mut Domain,
    fields: &HashMap<String, String>,
    existing: Option<&Domain>,
    create_or_changed: bool,
    provider_changed: bool,
    supplied_credentials_only: bool,
) -> Result<ResolvedDomainFields, String> {
    let previous_config = existing.map(|d| d.provider_config.clone());
    let previous_credentials = existing
        .map(|d| d.credentials_secret.clone())
        .unwrap_or_default();
    let previous_provider = existing.map(|d| d.dns_provider.clone()).unwrap_or_default();
    let p = state
        .providers
        .get(&domain.dns_provider)
        .ok_or_else(|| format!("unsupported DNS provider {:?}", domain.dns_provider))?;
    if !p.supports_certificates() {
        return Err(format!(
            "provider {:?} does not support certificates",
            p.name
        ));
    }
    if p.is_passthrough() {
        if provider_changed {
            // The raw solver replaces any provider-rendered credential config.
            domain.provider_config.clear();
        }
        let config_changed = previous_config
            .as_ref()
            .is_some_and(|prev| *prev != domain.provider_config);
        return Ok(ResolvedDomainFields {
            secret_name: String::new(),
            secret_values: HashMap::new(),
            removed_secret_keys: Vec::new(),
            changes_secret_or_config: provider_changed
                || previous_provider != domain.dns_provider
                || previous_credentials != domain.credentials_secret
                || config_changed,
        });
    }
    // An operator-supplied Secret name must stay inside the Naslos convention
    // (SEC-2026-D12). Validate it before resolving fields or writing a Secret,
    // including the omission path where no resolver used to run at all.
    if !domain.credentials_secret.is_empty() {
        crate::kube::validate_credentials_secret(&domain.credentials_secret)?;
    }
    // An out-of-band Secret keeps and validates the submitted providerConfig.
    // Otherwise a provider switch never inherits the previous provider's config
    // (its keys mean something else to the new provider), and a plain update
    // falls back to the stored config.
    let existing_config = if supplied_credentials_only {
        Some(domain.provider_config.clone())
    } else if provider_changed {
        None
    } else {
        previous_config.clone()
    };
    let secret_fields_submitted = fields.keys().any(|key| {
        p.fields_for("cert")
            .iter()
            .any(|field| field.secret && &field.key == key)
    });
    let resolved = p.resolve_fields(
        "cert",
        fields,
        existing_config.as_ref(),
        &[],
        create_or_changed,
    )?;
    domain.provider_config = resolved.config.clone();
    let secret_name = if domain.credentials_secret.is_empty() {
        format!("naslos-domain-{}-creds", sanitize_name(&domain.base_domain))
    } else {
        domain.credentials_secret.clone()
    };
    p.validate_solver(&secret_name, &resolved.config)?;
    if !resolved.secret_values.is_empty() {
        domain.credentials_secret = secret_name.clone();
    }
    if (!resolved.secret_values.is_empty() || !resolved.removed_secret_keys.is_empty())
        && state.kube.is_none()
    {
        return Err("cannot reach the Kubernetes API to store credentials".to_string());
    }
    let config_changed = previous_config
        .as_ref()
        .is_some_and(|prev| *prev != domain.provider_config);
    Ok(ResolvedDomainFields {
        secret_name,
        secret_values: resolved.secret_values,
        removed_secret_keys: resolved.removed_secret_keys,
        changes_secret_or_config: provider_changed
            || previous_provider != domain.dns_provider
            || previous_credentials != domain.credentials_secret
            || config_changed
            || secret_fields_submitted,
    })
}

#[derive(Default)]
struct SecretSnapshot {
    name: String,
    object: Option<serde_json::Value>,
    wrote_possible: bool,
}

impl SecretSnapshot {
    fn empty() -> Self {
        Self::default()
    }
}

/// Strip server-managed metadata from a fetched Secret before storing the
/// rollback snapshot. Re-applying a raw fetched object would replay its old
/// `resourceVersion`/`uid`/`creationTimestamp`/`managedFields` and conflict
/// with the write it is meant to undo.
fn snapshot_secret_object(object: &serde_json::Value) -> serde_json::Value {
    let mut clean = serde_json::Map::new();
    clean.insert(
        "apiVersion".to_string(),
        object
            .get("apiVersion")
            .cloned()
            .unwrap_or_else(|| serde_json::json!("v1")),
    );
    clean.insert(
        "kind".to_string(),
        object
            .get("kind")
            .cloned()
            .unwrap_or_else(|| serde_json::json!("Secret")),
    );
    let mut metadata = serde_json::Map::new();
    if let Some(source) = object.get("metadata") {
        for key in ["name", "namespace", "labels", "annotations"] {
            if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
                metadata.insert(key.to_string(), value.clone());
            }
        }
    }
    clean.insert("metadata".to_string(), serde_json::Value::Object(metadata));
    if let Some(kind) = object.get("type") {
        clean.insert("type".to_string(), kind.clone());
    }
    clean.insert(
        "data".to_string(),
        object
            .get("data")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    );
    serde_json::Value::Object(clean)
}

async fn snapshot_domain_secret(
    state: &Arc<AppState>,
    name: &str,
) -> Result<SecretSnapshot, String> {
    let Some(kube) = &state.kube else {
        return Err("cannot reach the Kubernetes API to snapshot credentials".to_string());
    };
    let object = kube
        .get_json("secret", name, &state.apps_namespace)
        .await?
        .map(|object| snapshot_secret_object(&object));
    Ok(SecretSnapshot {
        name: name.to_string(),
        object,
        wrote_possible: true,
    })
}

/// Reconcile app DNS records after an aborted domain change restored the old
/// domain/Secret, so records deleted by pre-overwrite cleanup come back.
async fn restore_app_dns(state: &Arc<AppState>, base_domain: &str) {
    if let Some(manager) = &state.app_manager {
        manager.reconcile_dns_for_domain(base_domain).await;
    }
}

async fn restore_domain_secret(state: &Arc<AppState>, snapshot: &SecretSnapshot) {
    if snapshot.name.is_empty() || !snapshot.wrote_possible {
        return;
    }
    let Some(kube) = &state.kube else {
        return;
    };
    match &snapshot.object {
        Some(object) => {
            if let Err(e) = kube.apply(object).await {
                tracing::warn!(
                    "restoring the previous credentials Secret {} failed: {e}",
                    crate::logsafe::field(&snapshot.name)
                );
            }
        }
        None => {
            if let Err(e) = kube
                .delete("secret", &snapshot.name, &state.apps_namespace)
                .await
            {
                tracing::warn!(
                    "removing a newly written credentials Secret {} failed: {e}",
                    crate::logsafe::field(&snapshot.name)
                );
            }
        }
    }
}

/// Write the resolved credential Secret keys AFTER validation and AFTER any
/// old owned management DNS record has been deleted.
async fn write_resolved_domain_fields(
    state: &Arc<AppState>,
    domain: &mut Domain,
    resolved: &ResolvedDomainFields,
) -> Result<(), String> {
    if resolved.secret_values.is_empty() && resolved.removed_secret_keys.is_empty() {
        return Ok(());
    }
    let Some(kube) = &state.kube else {
        return Err("cannot reach the Kubernetes API to store credentials".to_string());
    };
    if !resolved.secret_values.is_empty() {
        kube.write_secret(
            &state.apps_namespace,
            &resolved.secret_name,
            &resolved.secret_values,
        )
        .await
        .map_err(|e| format!("storing credentials: {e}"))?;
        domain.credentials_secret = resolved.secret_name.clone();
    }
    if !resolved.removed_secret_keys.is_empty() {
        crate::ddns::remove_secret_keys(
            kube,
            &state.apps_namespace,
            &resolved.secret_name,
            &resolved.removed_secret_keys,
        )
        .await
        .map_err(|e| format!("revoking credentials: {e}"))?;
    }
    Ok(())
}

/// Reduce a domain to a DNS-1123-safe component.
fn sanitize_name(name: &str) -> String {
    let mapped: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    mapped.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_view_redacts_solver_and_credentials() {
        let domain = Domain {
            base_domain: "example.com".into(),
            solver: Some(serde_json::json!({ "webhook": { "token": "leak" } })),
            provider_config: HashMap::from([
                ("endpoint".to_string(), "ovh-eu".to_string()),
                ("applicationKey".to_string(), "legacy-key".to_string()),
            ]),
            ..Default::default()
        };
        let value = domain_view(&domain);
        let text = value.to_string();
        assert!(!text.contains("leak"), "{text}");
        assert!(!text.contains("legacy-key"), "{text}");
        assert_eq!(value["solverConfigured"], true);
        assert_eq!(value["providerConfig"]["endpoint"], "ovh-eu");
        assert!(value.get("solver").is_none(), "{text}");
    }

    #[test]
    fn provider_change_decision_tracks_resolved_credentials_and_config() {
        // Guard that a same-provider credential rotation or non-secret config
        // change (e.g. endpoint) is treated as a change, while an unchanged
        // omission is not.
        let mut state = AppState::for_test("test-secret");
        state.kube = Some(Arc::new(crate::kube::Client::with_binary(
            "true",
            "naslos-apps",
        )));
        let state = Arc::new(state);
        let prev = Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            ..Default::default()
        };
        let mut same = prev.clone();
        let resolved_same = resolve_domain_fields(
            &state,
            &mut same,
            &std::collections::HashMap::new(),
            Some(&prev),
            false,
            false,
            false,
        )
        .unwrap();
        assert!(!resolved_same.changes_secret_or_config);

        let mut rotated = prev.clone();
        let fields = std::collections::HashMap::from([
            ("applicationKey".to_string(), "new-key".to_string()),
            ("applicationSecret".to_string(), "new-secret".to_string()),
            ("consumerKey".to_string(), "new-consumer".to_string()),
        ]);
        let resolved_rotation = resolve_domain_fields(
            &state,
            &mut rotated,
            &fields,
            Some(&prev),
            false,
            false,
            false,
        )
        .unwrap();
        assert!(resolved_rotation.changes_secret_or_config);

        let mut endpoint = prev.clone();
        let endpoint_fields =
            std::collections::HashMap::from([("endpoint".to_string(), "ovh-ca".to_string())]);
        let resolved_endpoint = resolve_domain_fields(
            &state,
            &mut endpoint,
            &endpoint_fields,
            Some(&prev),
            false,
            false,
            false,
        )
        .unwrap();
        assert!(resolved_endpoint.changes_secret_or_config);
    }

    #[test]
    fn secret_snapshot_strips_server_managed_metadata() {
        let fetched = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": "naslos-domain-example-test-creds",
                "namespace": "naslos-apps",
                "uid": "abc-123",
                "resourceVersion": "42",
                "creationTimestamp": "2026-12-27T00:00:00Z",
                "managedFields": [{ "manager": "kubectl" }],
                "labels": { "app": "naslos" },
                "annotations": { "naslos.io/keep": "yes" }
            },
            "type": "Opaque",
            "data": { "applicationKey": "b2xkLWtleQ==" }
        });
        let clean = snapshot_secret_object(&fetched);
        let metadata = clean["metadata"].as_object().unwrap();
        assert_eq!(metadata["name"], "naslos-domain-example-test-creds");
        assert_eq!(metadata["namespace"], "naslos-apps");
        assert_eq!(metadata["labels"]["app"], "naslos");
        assert_eq!(metadata["annotations"]["naslos.io/keep"], "yes");
        for server_managed in [
            "uid",
            "resourceVersion",
            "creationTimestamp",
            "managedFields",
        ] {
            assert!(!metadata.contains_key(server_managed), "{clean}");
        }
        assert_eq!(clean["data"]["applicationKey"], "b2xkLWtleQ==");
        assert_eq!(clean["type"], "Opaque");
    }

    #[test]
    fn sanitize_name_reduces_domains() {
        assert_eq!(sanitize_name("Example.COM"), "example-com");
        assert_eq!(sanitize_name("media.example.com"), "media-example-com");
    }

    #[test]
    fn domain_view_redacts_solver_values_from_last_error() {
        const CANARY: &str = "CANARY-SOLVER-TOKEN-4f9a";
        let domain = Domain {
            base_domain: "example.com".into(),
            solver: Some(serde_json::json!({
                "webhook": { "token": CANARY, "groupName": "example.com" }
            })),
            provider_config: HashMap::from([("apiKey".to_string(), CANARY.to_string())]),
            last_error: format!(
                "applying the Issuer failed: admission rejected {{\"token\":\"{CANARY}\"}} for {CANARY}"
            ),
            ..Default::default()
        };
        let value = domain_view(&domain);
        let text = value.to_string();
        assert!(!text.contains(CANARY), "{text}");
        assert!(
            value["lastError"]
                .as_str()
                .unwrap()
                .contains("applying the Issuer failed"),
            "{text}"
        );
        assert_eq!(redact_error(&domain, ""), "");
    }

    #[test]
    fn redaction_keeps_an_error_without_solver_values() {
        let domain = Domain {
            base_domain: "example.com".into(),
            solver: Some(serde_json::json!({"webhook": {"token": "abcd-secret"}})),
            ..Default::default()
        };
        assert_eq!(
            redact_error(&domain, "the cluster refused the Issuer"),
            "the cluster refused the Issuer"
        );
    }

    /// A reconciler that echoes the solver in its error, like a Kubernetes
    /// admission rejection that quotes the rendered Issuer.
    struct EchoSolverReconciler;

    #[async_trait::async_trait]
    impl crate::certs::Reconciler for EchoSolverReconciler {
        async fn apply(&self, d: &Domain) -> Result<(), String> {
            let solver = d
                .solver
                .as_ref()
                .map(serde_json::Value::to_string)
                .unwrap_or_default();
            Err(format!("the cluster rejected the Issuer: {solver}"))
        }

        async fn delete(&self, _d: &Domain) -> Result<(), String> {
            Ok(())
        }

        async fn status(&self, _d: &Domain) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
    }

    #[derive(Default)]
    struct RecordingReconciler {
        applied: std::sync::Mutex<Vec<String>>,
        deleted: std::sync::Mutex<Vec<String>>,
        fail_delete: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::certs::Reconciler for RecordingReconciler {
        async fn apply(&self, d: &Domain) -> Result<(), String> {
            self.applied.lock().unwrap().push(d.base_domain.clone());
            Ok(())
        }

        async fn delete(&self, d: &Domain) -> Result<(), String> {
            self.deleted.lock().unwrap().push(d.base_domain.clone());
            if self.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("issuer delete failed after removing the certificate".into());
            }
            Ok(())
        }

        async fn status(&self, _d: &Domain) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test]
    async fn upsert_failure_for_a_new_domain_deletes_its_certificate_resources() {
        let dir = tempfile::tempdir().unwrap();
        let domains_path = dir.path().join("domains.json").display().to_string();
        let domains = Arc::new(crate::certs::Store::new(&domains_path));
        domains.load().unwrap();
        // Force the store's save (after cert-manager apply) to fail.
        std::fs::create_dir(&domains_path).unwrap();
        let recorder = Arc::new(RecordingReconciler::default());
        let mut state = AppState::for_test("test-secret");
        state.domains = domains;
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);
        let req = DomainRequest {
            domain: Domain {
                base_domain: "new.example.test".into(),
                dns_provider: "passthrough".into(),
                solver: Some(serde_json::json!({"webhook": {"token": "token"}})),
                environment: "staging".into(),
                ..Default::default()
            },
            fields: None,
            solver_submitted: true,
            environment_submitted: true,
            ..Default::default()
        };
        let response = upsert_domain(&state, req, StatusCode::CREATED).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(state.domains.get("new.example.test").is_err());
        assert_eq!(
            *recorder.applied.lock().unwrap(),
            vec!["new.example.test".to_string()]
        );
        assert_eq!(
            *recorder.deleted.lock().unwrap(),
            vec!["new.example.test".to_string()],
            "a failed new-domain upsert must remove its Certificate/Issuer"
        );
    }

    #[tokio::test]
    async fn apply_errors_are_redacted_before_they_are_stored() {
        const CANARY: &str = "CANARY-APPLY-TOKEN-77aa";
        let mut state = AppState::for_test("test-secret");
        state.certs = Some(Arc::new(EchoSolverReconciler));
        let state = Arc::new(state);
        let req = DomainRequest {
            domain: Domain {
                base_domain: "example.test".into(),
                dns_provider: "passthrough".into(),
                solver: Some(serde_json::json!({"webhook": {"token": CANARY}})),
                environment: "staging".into(),
                ..Default::default()
            },
            fields: None,
            solver_submitted: true,
            ..Default::default()
        };
        let response = upsert_domain(&state, req, StatusCode::CREATED).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let stored = state.domains.get("example.test").unwrap();
        assert!(
            !stored.last_error.contains(CANARY),
            "stored lastError leaked the solver: {}",
            stored.last_error
        );
        assert!(stored.last_error.contains("rejected the Issuer"));
    }

    #[tokio::test]
    async fn domain_delete_restores_certificate_resources_when_cert_delete_fails() {
        let recorder = Arc::new(RecordingReconciler::default());
        recorder
            .fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut state = AppState::for_test("test-secret");
        state
            .domains
            .upsert(Domain {
                base_domain: "old.example.test".into(),
                dns_provider: "passthrough".into(),
                environment: "staging".into(),
                ..Default::default()
            })
            .unwrap();
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);
        let response = domain_detail_delete(
            axum::extract::State(state.clone()),
            axum::extract::Path("old.example.test".to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(state.domains.get("old.example.test").is_ok());
        assert_eq!(
            *recorder.deleted.lock().unwrap(),
            vec!["old.example.test".to_string()]
        );
        assert_eq!(
            *recorder.applied.lock().unwrap(),
            vec!["old.example.test".to_string()],
            "aborting cert delete must re-apply the certificate/issuer"
        );
    }

    #[tokio::test]
    async fn domain_delete_restores_certificate_resources_when_store_save_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("domains.json");
        let store = Arc::new(crate::certs::Store::new(&path.display().to_string()));
        store.load().unwrap();
        store
            .upsert(Domain {
                base_domain: "old.example.test".into(),
                dns_provider: "passthrough".into(),
                environment: "staging".into(),
                ..Default::default()
            })
            .unwrap();
        // Replace the file with a directory so the post-delete save fails.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let recorder = Arc::new(RecordingReconciler::default());
        let mut state = AppState::for_test("test-secret");
        state.domains = store.clone();
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);
        let response = domain_detail_delete(
            axum::extract::State(state.clone()),
            axum::extract::Path("old.example.test".to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            store.get("old.example.test").is_ok(),
            "the store entry must survive a failed delete save"
        );
        assert_eq!(
            *recorder.applied.lock().unwrap(),
            vec!["old.example.test".to_string()],
            "a failed store delete must re-apply the certificate/issuer"
        );
    }

    struct GoneOnDeleteReconciler {
        store: Arc<crate::certs::Store>,
        applied: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::certs::Reconciler for GoneOnDeleteReconciler {
        async fn apply(&self, d: &Domain) -> Result<(), String> {
            self.applied.lock().unwrap().push(d.base_domain.clone());
            Ok(())
        }

        async fn delete(&self, d: &Domain) -> Result<(), String> {
            // Simulate a concurrent DELETE removing the store entry while
            // cert-manager cleanup is in flight.
            let _ = self.store.delete(&d.base_domain);
            Err("certificate delete failed after the domain disappeared".into())
        }

        async fn status(&self, _d: &Domain) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
    }

    #[derive(Default)]
    struct DetailReconciler {
        applied: std::sync::Mutex<Vec<(String, Option<serde_json::Value>)>>,
        deleted: std::sync::Mutex<Vec<(String, Option<serde_json::Value>)>>,
        fail_delete: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::certs::Reconciler for DetailReconciler {
        async fn apply(&self, d: &Domain) -> Result<(), String> {
            self.applied
                .lock()
                .unwrap()
                .push((d.dns_provider.clone(), d.solver.clone()));
            Ok(())
        }

        async fn delete(&self, d: &Domain) -> Result<(), String> {
            self.deleted
                .lock()
                .unwrap()
                .push((d.dns_provider.clone(), d.solver.clone()));
            if self.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("issuer delete failed after removing the certificate".into());
            }
            Ok(())
        }

        async fn status(&self, _d: &Domain) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn domain_delete_reapplies_the_current_domain_after_a_concurrent_upsert() {
        let mut state = AppState::for_test("test-secret");
        state
            .domains
            .upsert(Domain {
                base_domain: "old.example.test".into(),
                dns_provider: "passthrough".into(),
                solver: Some(serde_json::json!({
                    "webhook": { "token": "old" }
                })),
                environment: "staging".into(),
                ..Default::default()
            })
            .unwrap();
        let recorder = Arc::new(DetailReconciler {
            fail_delete: std::sync::atomic::AtomicBool::new(true),
            ..Default::default()
        });
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);

        let guard = state.remote_access.lock_reconcile().await;
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            domain_detail_delete(
                axum::extract::State(task_state),
                axum::extract::Path("old.example.test".to_string()),
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "DELETE must block on the held reconcile lock"
        );
        // A concurrent PUT lands while DELETE is blocked on the lock.
        state
            .domains
            .update("old.example.test", |d| {
                d.dns_provider = "rfc2136".into();
                d.solver = Some(serde_json::json!({
                    "webhook": { "token": "new" }
                }));
            })
            .unwrap();
        drop(guard);
        let response = task.await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let expected = (
            "rfc2136".to_string(),
            Some(serde_json::json!({ "webhook": { "token": "new" } })),
        );
        assert_eq!(
            recorder.deleted.lock().unwrap().as_slice(),
            std::slice::from_ref(&expected),
            "certificate cleanup must use the under-lock re-read entry"
        );
        assert_eq!(
            recorder.applied.lock().unwrap().as_slice(),
            std::slice::from_ref(&expected),
            "rollback must apply the under-lock re-read entry, not the stale pre-lock snapshot"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn domain_delete_store_abort_reapplies_the_current_domain_after_a_concurrent_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("domains.json");
        let store = Arc::new(crate::certs::Store::new(&path.display().to_string()));
        store.load().unwrap();
        store
            .upsert(Domain {
                base_domain: "old.example.test".into(),
                dns_provider: "passthrough".into(),
                solver: Some(serde_json::json!({
                    "webhook": { "token": "old" }
                })),
                environment: "staging".into(),
                ..Default::default()
            })
            .unwrap();
        let recorder = Arc::new(DetailReconciler::default());
        let mut state = AppState::for_test("test-secret");
        state.domains = store.clone();
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);

        let guard = state.remote_access.lock_reconcile().await;
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            domain_detail_delete(
                axum::extract::State(task_state),
                axum::extract::Path("old.example.test".to_string()),
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "DELETE must block on the held reconcile lock"
        );
        // A concurrent PUT lands while DELETE is blocked on the lock; the
        // store write still succeeds before the path is sabotaged.
        store
            .update("old.example.test", |d| {
                d.dns_provider = "rfc2136".into();
                d.solver = Some(serde_json::json!({
                    "webhook": { "token": "new" }
                }));
            })
            .unwrap();
        // Make the post-delete save fail so the in-memory entry is restored.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        drop(guard);
        let response = task.await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(store.get("old.example.test").is_ok());
        let expected = (
            "rfc2136".to_string(),
            Some(serde_json::json!({ "webhook": { "token": "new" } })),
        );
        assert_eq!(
            recorder.applied.lock().unwrap().as_slice(),
            &[expected],
            "store-delete rollback must apply the under-lock re-read entry"
        );
    }

    #[tokio::test]
    async fn domain_delete_does_not_reapply_certificates_when_the_domain_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("domains.json");
        let store = Arc::new(crate::certs::Store::new(&path.display().to_string()));
        store.load().unwrap();
        store
            .upsert(Domain {
                base_domain: "old.example.test".into(),
                dns_provider: "passthrough".into(),
                environment: "staging".into(),
                ..Default::default()
            })
            .unwrap();
        let recorder = Arc::new(GoneOnDeleteReconciler {
            store: store.clone(),
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let mut state = AppState::for_test("test-secret");
        state.domains = store;
        state.certs = Some(recorder.clone());
        let state = Arc::new(state);
        let response = domain_detail_delete(
            axum::extract::State(state.clone()),
            axum::extract::Path("old.example.test".to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(
            recorder.applied.lock().unwrap().is_empty(),
            "a domain removed concurrently must not have its Certificate/Issuer re-applied"
        );
    }
}
