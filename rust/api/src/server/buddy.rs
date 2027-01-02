//! Buddy receiver HTTP endpoints (port of `api/internal/buddy/http.go`).
//!
//! Peers authenticate with their own Ed25519 key; these routes are NOT behind
//! the owner/proxy auth (they are mounted on the public router).

use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::buddy::auth::{body_digest, Authenticator, RequestAuth};
use crate::buddy::envelope::{validate_manifest_shape, Manifest, ENVELOPE_VERSION};
use crate::buddy::keys::public_key_of;
use crate::buddy::peers::{validate_source, PeerAddError, PeerStore};
use crate::buddy::store::{Store, StoreError};
use crate::json;
use crate::state::AppState;

const MAX_MANIFEST_BYTES: usize = 16 << 20;
const DEFAULT_ENROLL_QUOTA_BYTES: i64 = 1i64 << 40;
/// Maximum invalid enrollment attempts per client IP before temporary lockout.
const ENROLL_MAX_FAILURES: usize = 5;
/// Distributed brute-force ceiling across all clients within the window so a
/// single attacker cannot trivially DoS legitimate peers in 5 attempts.
const ENROLL_GLOBAL_MAX_FAILURES: usize = 50;
/// Sliding window / lockout duration for invalid enrollment attempts.
const ENROLL_LOCKOUT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Cap tracked IP buckets so an attacker cannot exhaust memory with spoofed keys.
const ENROLL_MAX_BUCKETS: usize = 1024;

#[derive(Default)]
struct EnrollRateLimiter {
    failures: HashMap<String, Vec<Instant>>,
}

impl EnrollRateLimiter {
    fn check(&mut self, key: &str, max_failures: usize, now: Instant) -> Option<u64> {
        let cutoff = now.checked_sub(ENROLL_LOCKOUT_WINDOW).unwrap_or(now);
        self.failures.retain(|_, times| {
            times.retain(|t| *t >= cutoff);
            !times.is_empty()
        });
        let entries = self.failures.get(key)?;
        if entries.len() >= max_failures {
            let oldest = entries[0];
            let retry_after = ENROLL_LOCKOUT_WINDOW
                .saturating_sub(now.saturating_duration_since(oldest))
                .as_secs()
                .max(1);
            return Some(retry_after);
        }
        None
    }

    fn record_failure(&mut self, key: &str, now: Instant) {
        let cutoff = now.checked_sub(ENROLL_LOCKOUT_WINDOW).unwrap_or(now);
        self.failures.retain(|_, times| {
            times.retain(|t| *t >= cutoff);
            !times.is_empty()
        });
        if !self.failures.contains_key(key) && self.failures.len() >= ENROLL_MAX_BUCKETS {
            // Bounded table: fall back to a shared overflow bucket so memory stays bounded.
            self.failures
                .entry("_overflow".to_string())
                .or_default()
                .push(now);
            return;
        }
        self.failures.entry(key.to_string()).or_default().push(now);
    }

    fn clear(&mut self, key: &str) {
        self.failures.remove(key);
    }
}

/// The quota an enrolling peer gets: its request, capped by the receiver's
/// configured default (0/negative means "use the built-in 1 TiB default").
fn enrollment_quota(requested: i64, configured_default: i64) -> i64 {
    let ceiling = if configured_default > 0 {
        configured_default
    } else {
        DEFAULT_ENROLL_QUOTA_BYTES
    };
    if requested <= 0 {
        ceiling
    } else {
        requested.min(ceiling)
    }
}

/// The receiver's configuration.
pub struct Receiver {
    pub store: Arc<Store>,
    pub peers: Arc<PeerStore>,
    pub auth: Arc<Authenticator>,
    pub name: String,
    /// Audience that signed peer requests must name. It was the operator-chosen
    /// `name`, which is not unique, so two receivers called "naslos" accepted
    /// each other's replayed requests (R-017). A per-instance random id makes
    /// it unique; it is published by the read-only `/status` discovery call.
    pub audience: String,
    pub version: String,
    pub enroll_token: String,
    pub enroll_open: bool,
    pub default_quota_bytes: i64,
    enroll_used: Mutex<bool>,
    enroll_limiter: Mutex<EnrollRateLimiter>,
}

impl Receiver {
    pub fn new(
        store: Arc<Store>,
        peers: Arc<PeerStore>,
        auth: Arc<Authenticator>,
        name: &str,
    ) -> Self {
        Self {
            store,
            peers,
            auth,
            name: name.to_string(),
            audience: instance_audience(name),
            version: std::env::var("BUDDY_VERSION").unwrap_or_else(|_| "0.1.0".to_string()),
            enroll_token: String::new(),
            enroll_open: false,
            default_quota_bytes: 0,
            enroll_used: Mutex::new(false),
            enroll_limiter: Mutex::new(EnrollRateLimiter::default()),
        }
    }
}

/// A root that never exists, so the emergency receiver used in the tiny window
/// between a settings change and an in-flight request cannot write anywhere.
const DISABLED_STORE_ROOT: &str = "/naslos-buddy-disabled";

/// The live receiver, replaceable at runtime when the API-owned node settings
/// change. `None` means Buddy receive is not configured; the public peer routes
/// answer 503 until it is.
#[derive(Default)]
pub struct BuddyManager {
    inner: std::sync::RwLock<Option<Arc<Receiver>>>,
}

impl BuddyManager {
    pub fn new(receiver: Option<Arc<Receiver>>) -> Self {
        Self {
            inner: std::sync::RwLock::new(receiver),
        }
    }

    pub fn current(&self) -> Option<Arc<Receiver>> {
        self.inner.read().unwrap().clone()
    }

    pub fn is_configured(&self) -> bool {
        self.inner.read().unwrap().is_some()
    }

    /// Replace the receiver. In-flight requests keep their `Arc` to the old
    /// one, so a settings change never splits a chunk between two stores.
    pub fn set(&self, receiver: Option<Arc<Receiver>>) {
        *self.inner.write().unwrap() = receiver;
    }
}

/// Build a receiver from the environment and, when configured, a store root.
///
/// The receiver object exists even when Buddy receive is off so the chart can
/// always render the plumbing; the manager decides whether peers are served.
pub fn receiver_from_env(root: Option<&str>) -> Arc<Receiver> {
    use crate::buddy::{auth::Authenticator, peers::PeerStore};
    let peers_path = std::env::var("BUDDY_PEERS")
        .unwrap_or_else(|_| "/var/lib/naslos/buddy-peers.json".to_string());
    let peers = Arc::new(PeerStore::new(&peers_path));
    if let Some(e) = peers.load_error() {
        tracing::warn!("could not load buddy peers: {e}");
    }
    let store = Arc::new(Store::new(root.unwrap_or(DISABLED_STORE_ROOT)));
    let auth = Arc::new(Authenticator::new(peers.clone()));
    if let Some(root) = root.filter(|root| !root.trim().is_empty()) {
        auth.persist_nonces(root);
    }
    let name = std::env::var("BUDDY_NAME").unwrap_or_else(|_| "naslos".to_string());
    let mut receiver = Receiver::new(store, peers, auth, &name);
    receiver.enroll_token = std::env::var("BUDDY_ENROLL_TOKEN").unwrap_or_default();
    receiver.enroll_open = std::env::var("BUDDY_ENROLL_OPEN")
        .map(|v| v == "true")
        .unwrap_or(false);
    receiver.default_quota_bytes = std::env::var("BUDDY_DEFAULT_QUOTA_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Arc::new(receiver)
}

/// The emergency receiver for a request that passed the configured middleware
/// and then raced a disable. It points at a nonexistent path, so it answers
/// errors instead of writing to a real directory.
fn emergency_receiver() -> Arc<Receiver> {
    receiver_from_env(None)
}

/// Route middleware for the public peer routes: 503 until a receive dataset is
/// configured (matches the historical disabled shape).
pub async fn require_configured(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !state.buddy.is_configured() {
        return disabled_response();
    }
    next.run(request).await
}

/// `503` for every peer route while receive is not configured.
pub fn disabled_response() -> Response {
    crate::json(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": "Buddy Backup is disabled on this instance" }),
    )
}

/// Serialise setting writers (PUT and each startup-reconcile attempt) so the
/// persisted value, the dataset registry reservation and the live receiver are
/// published in one order. A stale writer is refused by the store's generation
/// check instead of overwriting an admin change.
static APPLY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Release a receive-dataset reservation when an apply fails. The registry
/// clears it on a successful `set_buddy_host_path`, so a committed guard is a
/// no-op.
struct BuddyReservation<'a> {
    registry: &'a crate::datasets::Registry,
    host_path: String,
    committed: bool,
}

impl Drop for BuddyReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.registry.release_buddy(&self.host_path);
        }
    }
}

/// Validate and apply a receive setting through the agent, then swap the live
/// receiver. Shared by `PUT /api/system/settings` and the startup reconciler.
///
/// `expected_generation` is `Some` for the startup reconciler: the write is
/// refused when an admin changed or disabled the setting while the agent was
/// unavailable. A `406`-like conflict is reported as `409`.
pub async fn apply_receive_setting(
    state: &AppState,
    enabled: bool,
    dataset: &str,
    expected_generation: Option<u64>,
) -> Result<crate::node_settings::BuddySettings, (StatusCode, String)> {
    let _apply = APPLY_LOCK.lock().await;
    state
        .node_settings
        .require_loaded()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let settings = &state.node_settings;

    if !enabled {
        // Keep the chosen dataset so re-enabling does not lose it, but never
        // serve peers while disabled. The dataset stays reserved against the
        // app-registry overlap guard.
        let mut buddy = settings.buddy();
        buddy.receive_enabled = false;
        settings
            .update_buddy_if(expected_generation, buddy)
            .map_err(update_error)?;
        state.buddy.set(None);
        return Ok(settings.buddy());
    }

    let dataset = dataset.trim();
    if dataset.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "receiveDataset is required when receive is enabled".to_string(),
        ));
    }
    let Some(agent) = state.agent.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent is unavailable; cannot validate the receive dataset".to_string(),
        ));
    };
    // Refuse a registered app dataset and a share-backed dataset before the
    // agent chowns the root. `prepare_buddy_store` chowns to the API user, so
    // checking afterwards would already break the app's ownership. The
    // registered-dataset check and the claim are one step under the registry's
    // reservation lock, so a concurrent `POST /api/datasets/registry` cannot
    // land on this mountpoint while the agent round-trip is in flight.
    let listed = agent.list_datasets().await.map_err(|e| {
        let status = if e.status == 0 || e.status >= 500 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::BAD_REQUEST
        };
        (status, e.message)
    })?;
    let mut reservation = None;
    if let Some(found) = listed.iter().find(|candidate| candidate.name == dataset) {
        state
            .datasets_registry
            .require_loaded()
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;
        let shares = {
            let manager = state.shares.lock().unwrap();
            if !manager.loaded() {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the share registry did not load; refusing to reserve a receive dataset".into(),
                ));
            }
            manager.list()
        };
        let share_paths: Vec<(String, String)> = shares
            .iter()
            .map(|share| (share.name.clone(), share.path.clone()))
            .collect();
        if let Some(conflict) =
            crate::datasets::buddy_store_conflict(&[], &share_paths, &found.mountpoint)
        {
            return Err((StatusCode::CONFLICT, conflict));
        }
        state
            .datasets_registry
            .reserve_buddy(&found.mountpoint)
            .map_err(|conflict| (StatusCode::CONFLICT, conflict))?;
        reservation = Some(BuddyReservation {
            registry: &state.datasets_registry,
            host_path: found.mountpoint.clone(),
            committed: false,
        });
    }
    let prepared = agent.prepare_buddy_store(dataset).await.map_err(|e| {
        let status = if e.status == 0 || e.status >= 500 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::BAD_REQUEST
        };
        (status, e.message)
    })?;
    let Some(path) = crate::node_settings::map_rooted(
        &prepared.mountpoint,
        settings.host_root(),
        settings.mount_root(),
    ) else {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "dataset {} is mounted at {} which is outside the pools root {}",
                prepared.dataset,
                prepared.mountpoint,
                settings.host_root()
            ),
        ));
    };
    // The agent validated and chowned the dataset root. The fixed pools mount
    // must actually expose it: if the parent mount or the dataset path is not
    // visible, refuse instead of writing into the container's overlay (the
    // mount-propagation trap) so a bad mount is reported, not hidden.
    if !std::path::Path::new(settings.mount_root()).is_dir() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "the pools mount {} is not present; cannot reach the receive dataset",
                settings.mount_root()
            ),
        ));
    }
    if !std::path::Path::new(&path).is_dir() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "the receive dataset {} is not visible at {path} yet; it may be mid-mount",
                prepared.dataset
            ),
        ));
    }
    // Fail at save time rather than on the first peer push when the API cannot
    // actually write into the (already chowned) dataset root.
    let probe = std::path::Path::new(&path).join(".naslos-write-probe");
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
        }
        Err(e) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("cannot write into the receive store at {path}: {e}"),
            ));
        }
    }

    let buddy = crate::node_settings::BuddySettings {
        receive_enabled: true,
        receive_dataset: prepared.dataset,
        receive_host_path: prepared.mountpoint,
        receive_path: path,
    };
    // Persist before publishing. The apply lock keeps another writer from
    // interleaving, and the generation check refuses a stale reconciler.
    settings
        .update_buddy_if(expected_generation, buddy.clone())
        .map_err(update_error)?;
    state
        .datasets_registry
        .set_buddy_host_path(&buddy.receive_host_path);
    if let Some(reservation) = reservation.as_mut() {
        reservation.committed = true;
    }
    state
        .buddy
        .set(Some(receiver_from_env(Some(&buddy.receive_path))));
    Ok(buddy)
}

fn update_error(error: crate::node_settings::UpdateError) -> (StatusCode, String) {
    match error {
        crate::node_settings::UpdateError::Stale => (StatusCode::CONFLICT, error.to_string()),
        crate::node_settings::UpdateError::Failed(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        }
    }
}

/// Clear a receiver that the startup reconciler could not validate, but only
/// when no writer changed the setting since the snapshot it started from.
///
/// The check and the clear both run under [`APPLY_LOCK`], so a concurrent
/// `PUT /api/system/settings` either completes first (bumping the generation,
/// which suppresses the clear) or waits until the stale receiver is gone.
async fn clear_receiver_if_current(state: &AppState, generation: u64) {
    let _apply = APPLY_LOCK.lock().await;
    if state.node_settings.generation() == generation && state.node_settings.buddy().receive_enabled
    {
        state.buddy.set(None);
    }
}

/// Keep a seeded (or previously configured) receive alive after a restart:
/// revalidate through the agent and rebuild the receiver with the live
/// mountpoint. A failure leaves receive off (503) but keeps the saved setting
/// so the UI can show what is wrong.
///
/// A seed can carry only the host mountpoint; the dataset name is resolved
/// through the agent on each attempt. The reconciler re-reads the settings
/// before every retry and stops the moment an admin changes or disables them,
/// so it can never re-enable a receiver an operator just turned off.
pub async fn reconcile_startup(state: Arc<AppState>) {
    let initial = state.node_settings.buddy();
    if !initial.receive_enabled {
        return;
    }
    let generation = state.node_settings.generation();
    // The API pod can start before the agent DaemonSet is ready (or before a
    // dataset mount has propagated). Retry a transient unavailability for about
    // a minute; a validation failure (bad/locked dataset) is not retried.
    for attempt in 0..30 {
        let current = state.node_settings.buddy();
        if !current.receive_enabled {
            tracing::info!("buddy receive was disabled while waiting for the agent");
            return;
        }
        if state.node_settings.generation() != generation || current != initial {
            tracing::info!("buddy receive settings changed while waiting for the agent; leaving the new state to its writer");
            return;
        }
        let dataset = if !current.receive_dataset.is_empty() {
            current.receive_dataset.clone()
        } else if !current.receive_host_path.is_empty() {
            match state.agent.as_ref() {
                Some(agent) => match agent.list_datasets().await {
                    Ok(datasets) => crate::node_settings::dataset_for_mountpoint(
                        &datasets,
                        &current.receive_host_path,
                    )
                    .unwrap_or_default(),
                    Err(e) => {
                        if attempt < 29 {
                            tracing::warn!("buddy receive is waiting for the agent: {e}");
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            continue;
                        }
                        String::new()
                    }
                },
                None => String::new(),
            }
        } else {
            String::new()
        };
        if dataset.is_empty() {
            if attempt < 29 {
                tracing::warn!(
                    "buddy receive has no dataset at {} yet; waiting for the agent",
                    current.receive_host_path
                );
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            tracing::warn!(
                "buddy receive is configured at {} but the dataset could not be resolved",
                current.receive_host_path
            );
            clear_receiver_if_current(&state, generation).await;
            return;
        }
        match apply_receive_setting(&state, true, &dataset, Some(generation)).await {
            Ok(applied) => {
                tracing::info!(
                    "buddy receive reconciled at {} ({})",
                    applied.receive_path,
                    applied.receive_dataset
                );
                return;
            }
            Err((StatusCode::CONFLICT, e)) => {
                tracing::info!("buddy receive settings changed while reconciling: {e}");
                return;
            }
            Err((StatusCode::SERVICE_UNAVAILABLE, e)) if attempt < 29 => {
                tracing::warn!("buddy receive is waiting for the agent: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err((_, e)) => {
                tracing::warn!("buddy receive is configured but unavailable: {e}");
                clear_receiver_if_current(&state, generation).await;
                return;
            }
        }
    }
}

fn instance_audience(name: &str) -> String {
    let name = match name.trim() {
        "" => "receiver",
        name => name,
    };
    let mut id = [0u8; 16];
    if getrandom::fill(&mut id).is_err() {
        return format!(
            "naslos-buddy:{name}:{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
    }
    let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
    format!("naslos-buddy:{name}:{id}")
}

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

fn peer_add_error(e: &PeerAddError) -> Response {
    match e {
        PeerAddError::Invalid(msg) => bad_request(msg),
        PeerAddError::Load(_) | PeerAddError::Save(_) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "error": format!("the peer registry could not be loaded or written ({e}); fix the state volume and retry"),
            }),
        ),
    }
}

fn store_status(err: &StoreError) -> StatusCode {
    match err {
        StoreError::Quota { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        StoreError::NoSpace => StatusCode::INSUFFICIENT_STORAGE,
        StoreError::Invalid(_) => StatusCode::BAD_REQUEST,
        StoreError::Other(_) => StatusCode::CONFLICT,
    }
}

fn auth_from_headers(headers: &HeaderMap) -> RequestAuth {
    let get = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    RequestAuth {
        key_id: get(crate::buddy::auth::HEADER_KEY_ID),
        timestamp: get(crate::buddy::auth::HEADER_TIMESTAMP),
        nonce: get(crate::buddy::auth::HEADER_NONCE),
        signature: get(crate::buddy::auth::HEADER_SIGNATURE),
    }
}

/// Authenticate a request against the receiver's own identity, returning the
/// peer (or a ready-to-send 401).
#[allow(clippy::result_large_err)]
fn authenticate(
    receiver: &Receiver,
    headers: &HeaderMap,
    body_digest: &str,
    method: &str,
    uri: &str,
) -> Result<crate::buddy::Peer, Response> {
    let auth = auth_from_headers(headers);
    receiver
        .auth
        .verify(
            &auth,
            body_digest,
            method,
            uri,
            &receiver.audience,
            chrono::Utc::now(),
        )
        .map_err(|e| json(StatusCode::UNAUTHORIZED, serde_json::json!({ "error": e })))
}

/// Authenticate and check the key may write `source`.
#[allow(clippy::result_large_err)]
fn peer_for(
    receiver: &Receiver,
    headers: &HeaderMap,
    body_digest: &str,
    method: &str,
    uri: &str,
    source: &str,
) -> Result<crate::buddy::Peer, Response> {
    let peer = authenticate(receiver, headers, body_digest, method, uri)?;
    if !peer.allows(source) {
        return Err(json(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": format!("key {:?} is not allowed to write {source}", peer.name) }),
        ));
    }
    receiver.peers.touch_seen(&peer.name, chrono::Utc::now());
    Ok(peer)
}

#[allow(clippy::result_large_err)]
async fn read_limited(body: Body, limit: usize) -> Result<bytes::Bytes, Response> {
    match axum::body::to_bytes(body, limit).await {
        Ok(b) => Ok(b),
        Err(_) => Err(json(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({ "error": format!("request body exceeds {limit} bytes") }),
        )),
    }
}

fn declared_body_len(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

fn uri_path(uri: &axum::http::Uri) -> String {
    match uri.path_and_query() {
        Some(pq) => pq.as_str().to_string(),
        None => uri.path().to_string(),
    }
}

/// `GET /api/buddy/v1/status`
pub async fn status(
    State(receiver): State<BuddyState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let digest = body_digest(b"");
    let peer = match authenticate(&receiver, &headers, &digest, "GET", &uri_path(&uri)) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    receiver.peers.touch_seen(&peer.name, chrono::Utc::now());
    let free = match receiver.store.free_space() {
        Ok(v) => v,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": format!("cannot read free space: {e}") }),
            )
        }
    };
    let used = match receiver.store.usage(&peer.fingerprint) {
        Ok(v) => v,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": format!("cannot read usage: {e}") }),
            )
        }
    };
    let last = receiver.store.last_backup(&peer.fingerprint).ok().flatten();
    let sources = receiver
        .store
        .sources(&peer.fingerprint)
        .unwrap_or_default();
    let mut chains = serde_json::Map::new();
    for source in &sources {
        if let Ok(m) = receiver.store.manifest(&peer.fingerprint, source) {
            chains.insert(source.clone(), serde_json::Value::String(m.chain));
        }
    }
    // Return only the authenticated caller's own peer name so an enrolled peer
    // cannot enumerate every other peer registered on the receiver.
    let peer_names = vec![peer.name.clone()];
    json(
        StatusCode::OK,
        serde_json::json!({
            "version": receiver.version,
            "receiver": receiver.name,
            "audience": receiver.audience,
            "keyId": peer.fingerprint,
            "freeBytes": free,
            "usedBytes": used,
            "quotaBytes": peer.quota_bytes,
            "lastBackup": last,
            "sources": sources,
            "chains": chains,
            "enrollOpen": !receiver.enroll_token.is_empty(),
            "peers": peer_names,
            "serverTime": chrono::Utc::now(),
            "protocolVersion": ENVELOPE_VERSION,
        }),
    )
}

fn enroll_client_key(
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
    trusted_cidrs: &[crate::state::Cidr],
) -> String {
    let from_trusted_proxy = peer_ip.is_some_and(|ip| {
        !trusted_cidrs.is_empty() && trusted_cidrs.iter().any(|cidr| cidr.contains(&ip))
    });
    if from_trusted_proxy || peer_ip.is_none() {
        // When arriving through a trusted proxy (e.g. Traefik), key on the
        // proxy-appended client IP so all callers do not share the proxy pod's
        // single bucket. Use the last hop of X-Forwarded-For (or X-Real-Ip) so
        // a client cannot spoof an earlier XFF entry.
        if let Some(xff) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return xff.to_string();
        }
        if let Some(real_ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return real_ip.to_string();
        }
    }
    if let Some(ip) = peer_ip {
        return ip.to_string();
    }
    "unknown".to_string()
}

/// `POST /api/buddy/v1/enroll`
pub async fn enroll(
    State(receiver): State<BuddyState>,
    headers: HeaderMap,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Body,
) -> Response {
    if receiver.enroll_token.is_empty() {
        return json(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": "enrollment is disabled on this receiver: authorize the key on the receiver instead" }),
        );
    }
    let peer_ip = connect.map(|Extension(c)| c.0.ip());
    let trusted = receiver
        .app
        .as_ref()
        .map(|app| app.trusted_cidrs.as_slice())
        .unwrap_or(&[]);
    let client_key = enroll_client_key(&headers, peer_ip, trusted);
    let now = Instant::now();
    {
        let mut limiter = receiver.enroll_limiter.lock().unwrap();
        if let Some(retry_after) = limiter
            .check(&client_key, ENROLL_MAX_FAILURES, now)
            .or_else(|| limiter.check("_global", ENROLL_GLOBAL_MAX_FAILURES, now))
        {
            let mut resp = json(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({
                    "error": "too many failed enrollment attempts; try again later",
                    "retryAfterSeconds": retry_after,
                }),
            );
            if let Ok(val) = axum::http::HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, val);
            }
            return resp;
        }
    }
    let body = match read_limited(body, 64 << 10).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    #[derive(Default, serde::Deserialize)]
    struct EnrollRequest {
        #[serde(default)]
        token: String,
        #[serde(default)]
        name: String,
        #[serde(default, rename = "publicKey")]
        public_key: String,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default, rename = "quotaBytes")]
        quota_bytes: i64,
    }
    let req: EnrollRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return bad_request(&format!("invalid enrollment request: {e}")),
    };
    use subtle::ConstantTimeEq;
    if req
        .token
        .as_bytes()
        .ct_eq(receiver.enroll_token.as_bytes())
        .unwrap_u8()
        != 1
    {
        let mut limiter = receiver.enroll_limiter.lock().unwrap();
        limiter.record_failure(&client_key, Instant::now());
        limiter.record_failure("_global", Instant::now());
        return json(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "invalid enrollment token" }),
        );
    }
    {
        let mut limiter = receiver.enroll_limiter.lock().unwrap();
        limiter.clear(&client_key);
        limiter.clear("_global");
    }
    if req.name.trim().is_empty() || req.public_key.trim().is_empty() {
        return bad_request("name and publicKey are required");
    }
    if let Err(e) = public_key_of(&req.public_key) {
        return bad_request(&e);
    }
    for source in &req.sources {
        if let Err(e) = validate_source(source) {
            return bad_request(&e);
        }
    }

    {
        // Fast path. The authoritative single-use check is the one below,
        // inside the enrollment lock.
        let used = receiver.enroll_used.lock().unwrap();
        if (*used || receiver.store.enrollment_used()) && !receiver.enroll_open {
            return json(
                StatusCode::FORBIDDEN,
                serde_json::json!({ "error": "this enrollment token has already been used" }),
            );
        }
    }
    // A peer may not grant itself more than the receiver's configured default
    // (PF-M10 / SEC-2026-C9).
    let quota = enrollment_quota(req.quota_bytes, receiver.default_quota_bytes);
    let actor = match public_key_of(&req.public_key) {
        Ok((_, fingerprint)) => fingerprint,
        Err(e) => return bad_request(&e),
    };
    let pending = match receiver
        .begin_mutation(
            &actor,
            "buddy.enroll",
            Some(req.name.clone()),
            serde_json::json!({ "quotaBytes": quota, "sources": req.sources }),
        )
        .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let peer = crate::buddy::Peer {
        name: req.name.clone(),
        public_key: req.public_key.clone(),
        allowed_sources: req.sources.clone(),
        quota_bytes: quota,
        enabled: true,
        ..Default::default()
    };
    // The check, the spent-token marker and the key insertion are one atomic
    // step under the enrollment lock: two enroll requests with the same token
    // can never both pass. The block is synchronous, so the guard is released
    // before any later `.await` and the handler future stays Send.
    let outcome: Result<crate::buddy::Peer, Response> = {
        let mut used = receiver.enroll_used.lock().unwrap();
        if (*used || receiver.store.enrollment_used()) && !receiver.enroll_open {
            Err(json(
                StatusCode::FORBIDDEN,
                serde_json::json!({ "error": "this enrollment token has already been used" }),
            ))
        } else {
            // Record single use before the key is authorized. If the marker
            // cannot be written the enrollment fails closed (SEC-2026-C21).
            let marker = if receiver.enroll_open {
                Ok(())
            } else {
                receiver.store.mark_enrollment_used()
            };
            match marker {
                Err(e) => Err(json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": format!("cannot record the enrollment token as used: {e}") }),
                )),
                Ok(()) => match receiver.peers.add(peer) {
                    Ok(()) => {
                        if !receiver.enroll_open {
                            *used = true;
                        }
                        Ok(receiver.peers.get(&req.name).unwrap_or_default())
                    }
                    Err(e) => Err(peer_add_error(&e)),
                },
            }
        }
    };
    match outcome {
        Ok(added) => {
            if let Err(resp) = receiver.finish_mutation(pending, StatusCode::CREATED).await {
                return resp;
            }
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "enrolled", "name": added.name, "fingerprint": added.fingerprint }),
            )
        }
        Err(resp) => {
            let status = resp.status();
            let _ = receiver.finish_mutation(pending, status).await;
            resp
        }
    }
}

/// `GET /api/buddy/v1/backups`
pub async fn backups(
    State(receiver): State<BuddyState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let digest = body_digest(b"");
    let peer = match authenticate(&receiver, &headers, &digest, "GET", &uri_path(&uri)) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    receiver.peers.touch_seen(&peer.name, chrono::Utc::now());
    match receiver.store.summary(&peer.fingerprint) {
        Ok(backups) => json(StatusCode::OK, serde_json::json!({ "backups": backups })),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e.to_string() }),
        ),
    }
}

/// `GET|PUT /api/buddy/v1/chunks/{source}`
pub async fn chunks(
    State(receiver): State<BuddyState>,
    Path(source): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: Body,
) -> Response {
    let chain = query.get("chain").cloned().unwrap_or_default();
    let index_param = query.get("index").cloned().unwrap_or_default();
    if method == axum::http::Method::GET {
        let digest = body_digest(b"");
        let peer = match peer_for(
            &receiver,
            &headers,
            &digest,
            "GET",
            &uri_path(&uri),
            &source,
        ) {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        if chain.is_empty() {
            return bad_request("chain is required");
        }
        if !index_param.is_empty() {
            let index: i64 = match index_param.parse() {
                Ok(i) if i >= 0 => i,
                _ => return bad_request(&format!("invalid chunk index {index_param:?}")),
            };
            return match receiver
                .store
                .chunk(&peer.fingerprint, &source, &chain, index)
            {
                Ok(sealed) => (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
                    sealed,
                )
                    .into_response(),
                Err(e) => json(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": e.to_string() }),
                ),
            };
        }
        let stored = match receiver
            .store
            .chunk_digests(&peer.fingerprint, &source, &chain)
        {
            Ok(s) => s,
            Err(e) => {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": e.to_string() }),
                )
            }
        };
        let published = receiver
            .store
            .is_chain_published(&peer.fingerprint, &source, &chain)
            .unwrap_or(false);
        let mut list: Vec<(i64, String, u16)> = stored
            .into_iter()
            .map(|(i, c)| (i, c.digest, c.generation))
            .collect();
        list.sort_by_key(|(i, _, _)| *i);
        let chunks: Vec<serde_json::Value> = list
            .into_iter()
            .map(|(i, d, g)| serde_json::json!({ "index": i, "digest": d, "generation": g }))
            .collect();
        return json(
            StatusCode::OK,
            serde_json::json!({ "source": source, "chain": chain, "published": published, "chunks": chunks }),
        );
    }

    // PUT
    let body = match read_limited(body, crate::buddy::envelope::MAX_SEALED_CHUNK_SIZE).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let digest = body_digest(&body);
    let peer = match peer_for(
        &receiver,
        &headers,
        &digest,
        "PUT",
        &uri_path(&uri),
        &source,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let index: i64 = match index_param.parse() {
        Ok(i) if i >= 0 => i,
        _ => return bad_request(&format!("invalid chunk index {index_param:?}")),
    };
    if chain.is_empty() {
        return bad_request("chain is required");
    }
    let pending = match receiver.pending_mutation(
        &peer.fingerprint,
        "buddy.chunk.put",
        Some(format!("{source}@{chain}#{index}")),
        serde_json::json!({ "index": index, "sealedBytes": body.len() }),
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match receiver.store.put_chunk_within(
        &peer.fingerprint,
        &source,
        &chain,
        index,
        &body,
        peer.quota_bytes,
    ) {
        Ok(()) => {
            if let Err(resp) = receiver.record_mutation(pending, StatusCode::CREATED).await {
                return resp;
            }
            json(
                StatusCode::CREATED,
                serde_json::json!({ "source": source, "chain": chain, "index": index, "storedBytes": body.len() }),
            )
        }
        Err(e) => {
            let status = store_status(&e);
            let _ = receiver.record_mutation(pending, status).await;
            let msg = match &e {
                StoreError::Quota { .. } | StoreError::NoSpace => e.to_string(),
                StoreError::Invalid(m) | StoreError::Other(m) => m.clone(),
            };
            json(status, serde_json::json!({ "error": msg }))
        }
    }
}

use axum::response::IntoResponse;

fn chain_summaries(manifests: &[Manifest]) -> Vec<serde_json::Value> {
    manifests
        .iter()
        .map(|m| {
            serde_json::json!({
                "chain": m.chain, "kind": m.kind, "createdAt": m.created_at,
                "fromSnapshot": m.from_snapshot, "toSnapshot": m.to_snapshot,
                "fromGUID": m.from_guid, "toGUID": m.to_guid, "chunks": m.chunks.len(),
                "sequence": m.sequence,
            })
        })
        .collect()
}

/// `GET /api/buddy/v1/chains/{source}`
pub async fn chains(
    State(receiver): State<BuddyState>,
    Path(source): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let digest = body_digest(b"");
    let peer = match peer_for(
        &receiver,
        &headers,
        &digest,
        "GET",
        &uri_path(&uri),
        &source,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let manifests = match receiver
        .store
        .chains_limited(&peer.fingerprint, &source, 500)
    {
        Ok(m) => m,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e.to_string() }),
            )
        }
    };
    let total = receiver
        .store
        .chain_count(&peer.fingerprint, &source)
        .unwrap_or(0);
    json(
        StatusCode::OK,
        serde_json::json!({
            "source": source, "chains": chain_summaries(&manifests),
            "total": total, "truncated": total > manifests.len(),
        }),
    )
}

/// `GET /api/buddy/v1/sequence/{source}`
pub async fn sequence(
    State(receiver): State<BuddyState>,
    Path(source): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let digest = body_digest(b"");
    let peer = match peer_for(
        &receiver,
        &headers,
        &digest,
        "GET",
        &uri_path(&uri),
        &source,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let chain = query.get("chain").cloned().unwrap_or_default();
    match receiver.store.sequence(&peer.fingerprint, &source, &chain) {
        Ok(m) => json(
            StatusCode::OK,
            serde_json::json!({ "source": source, "chains": chain_summaries(&m) }),
        ),
        Err(e) => json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": e.to_string() }),
        ),
    }
}

/// `GET|PUT /api/buddy/v1/manifest/{source}`
pub async fn manifest(
    State(receiver): State<BuddyState>,
    Path(source): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: Body,
) -> Response {
    if let Err(e) = validate_source(&source) {
        return bad_request(&e);
    }
    let chain = query.get("chain").cloned().unwrap_or_default();
    if method == axum::http::Method::GET {
        let digest = body_digest(b"");
        let peer = match peer_for(
            &receiver,
            &headers,
            &digest,
            "GET",
            &uri_path(&uri),
            &source,
        ) {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        let current = match receiver.store.manifest(&peer.fingerprint, &source) {
            Ok(m) => m,
            Err(e) => {
                return json(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": e.to_string() }),
                )
            }
        };
        if !chain.is_empty() && chain != current.chain {
            return match receiver
                .store
                .manifest_for_chain(&peer.fingerprint, &source, &chain)
            {
                Ok(m) => json(StatusCode::OK, serde_json::to_value(m).unwrap()),
                Err(_) => json(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": format!("chain {chain} is not stored for {source} (current: {})", current.chain) }),
                ),
            };
        }
        return json(StatusCode::OK, serde_json::to_value(current).unwrap());
    }

    // PUT
    if declared_body_len(&headers).is_some_and(|len| len > MAX_MANIFEST_BYTES as u64) {
        return json(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({ "error": format!("request body exceeds {MAX_MANIFEST_BYTES} bytes") }),
        );
    }
    let body = match read_limited(body, MAX_MANIFEST_BYTES).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let digest = body_digest(&body);
    let peer = match peer_for(
        &receiver,
        &headers,
        &digest,
        "PUT",
        &uri_path(&uri),
        &source,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => return bad_request(&format!("invalid manifest: {e}")),
    };
    if manifest.version != ENVELOPE_VERSION {
        return bad_request(&format!(
            "protocol version mismatch: the manifest is v{}, this receiver speaks v{ENVELOPE_VERSION}",
            manifest.version
        ));
    }
    if manifest.source != source {
        return bad_request(&format!(
            "manifest is for {:?} but was sent to {source:?}",
            manifest.source
        ));
    }
    if manifest.chain.is_empty() {
        return bad_request("manifest has no chain id");
    }
    if manifest.chunks.is_empty() {
        return bad_request("manifest lists no chunks");
    }
    if let Err(e) = manifest.verify_signature(&peer.public_key) {
        return json(StatusCode::FORBIDDEN, serde_json::json!({ "error": e }));
    }
    if let Err(e) = validate_manifest_shape(&manifest) {
        return bad_request(&e);
    }
    let stored = match receiver
        .store
        .list_chunks(&peer.fingerprint, &source, &manifest.chain)
    {
        Ok(s) => s,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e.to_string() }),
            )
        }
    };
    let have: std::collections::HashSet<i64> = stored.into_iter().collect();
    let mut missing = Vec::new();
    for chunk in &manifest.chunks {
        if !have.contains(&chunk.index) {
            missing.push(chunk.index);
            if missing.len() >= 20 {
                break;
            }
        }
    }
    if !missing.is_empty() {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!("{} of {} chunks of chain {} are missing", missing.len(), manifest.chunks.len(), manifest.chain),
                "missingChunks": missing,
            }),
        );
    }
    let pending = match receiver
        .begin_mutation(
            &peer.fingerprint,
            "buddy.manifest.put",
            Some(format!("{source}@{}", manifest.chain)),
            serde_json::json!({
                "sequence": manifest.sequence,
                "chunks": manifest.chunks.len(),
                "fromSnapshot": manifest.from_snapshot,
                "toSnapshot": manifest.to_snapshot,
            }),
        )
        .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(e) =
        receiver
            .store
            .put_manifest_within(&peer.fingerprint, &source, &manifest, peer.quota_bytes)
    {
        let status = store_status(&e);
        let _ = receiver.finish_mutation(pending, status).await;
        return json(status, serde_json::json!({ "error": e.to_string() }));
    }
    let sealed: i64 = manifest.chunks.iter().map(|c| c.sealed_bytes).sum();
    if let Err(resp) = receiver.finish_mutation(pending, StatusCode::OK).await {
        return resp;
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "source": source, "chain": manifest.chain, "chunks": manifest.chunks.len(), "storedByte": sealed }),
    )
}

/// `POST /api/buddy/v1/prune/{source}`
pub async fn prune(
    State(receiver): State<BuddyState>,
    Path(source): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Body,
) -> Response {
    if let Err(e) = validate_source(&source) {
        return bad_request(&e);
    }
    let body = match read_limited(body, 64 << 10).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let digest = body_digest(&body);
    let peer = match peer_for(
        &receiver,
        &headers,
        &digest,
        "POST",
        &uri_path(&uri),
        &source,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    #[derive(Default, serde::Deserialize)]
    struct PruneRequest {
        #[serde(default)]
        keep: usize,
    }
    let req: PruneRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return bad_request(&format!("invalid prune request: {e}")),
    };
    if req.keep < 1 {
        return bad_request("keep must be at least 1");
    }
    let pending = match receiver
        .begin_mutation(
            &peer.fingerprint,
            "buddy.prune",
            Some(source.clone()),
            serde_json::json!({ "keep": req.keep }),
        )
        .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match receiver.store.prune(&peer.fingerprint, &source, req.keep) {
        Ok(removed) => {
            // Deleting chains changes the on-disk total; drop the cached
            // usage so the sender's next quota check is not based on the
            // pre-prune number (B-2).
            receiver.store.invalidate_usage(&peer.fingerprint);
            if let Err(resp) = receiver.finish_mutation(pending, StatusCode::OK).await {
                return resp;
            }
            json(
                StatusCode::OK,
                serde_json::json!({ "source": source, "keep": req.keep, "removedChains": removed }),
            )
        }
        Err(e) => {
            let _ = receiver
                .finish_mutation(pending, StatusCode::INTERNAL_SERVER_ERROR)
                .await;
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e.to_string() }),
            )
        }
    }
}

/// Per-router state for the buddy handlers.
///
/// The API mounts them under the full `AppState`; the standalone receiver
/// mounts them with just the receiver and has no audit log. A local wrapper
/// keeps the `FromRef` impl legal (both `Arc` and axum's trait are foreign).
#[derive(Clone)]
pub struct BuddyState {
    pub receiver: Arc<Receiver>,
    app: Option<Arc<AppState>>,
}

impl BuddyState {
    pub fn new(receiver: Arc<Receiver>) -> Self {
        Self {
            receiver,
            app: None,
        }
    }

    fn audit(&self) -> Option<&crate::audit::AuditLog> {
        self.app.as_ref().map(|state| &state.audit)
    }

    /// Refuse a receiver mutation before it happens when the audit log cannot
    /// record it (R-027). The standalone receiver has no audit log, so it is
    /// unaffected. The durable append runs on the blocking pool (FR-AUD-08):
    /// the receiver handlers are async and must not fsync on a Tokio worker.
    #[allow(clippy::result_large_err)]
    async fn begin_mutation(
        &self,
        actor: &str,
        action: &str,
        target: Option<String>,
        params: serde_json::Value,
    ) -> Result<Option<crate::audit::Pending>, Response> {
        let Some(audit) = self.audit() else {
            return Ok(None);
        };
        if let Some(reason) = audit.degraded_reason() {
            return Err(json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({ "error": format!("the audit log is degraded ({reason}); refusing the receiver mutation") }),
            ));
        }
        let pending = crate::audit::Pending::system(actor, action, target, params);
        audit.begin_async(pending.clone()).await.map_err(|e| {
            audit.mark_degraded(&e);
            json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({ "error": format!("audit unavailable: {e}") }),
            )
        })?;
        Ok(Some(pending))
    }

    /// Like `begin_mutation` but for high-volume mutations (chunk uploads):
    /// check the log before the write and record one end record afterwards.
    #[allow(clippy::result_large_err)]
    fn pending_mutation(
        &self,
        actor: &str,
        action: &str,
        target: Option<String>,
        params: serde_json::Value,
    ) -> Result<Option<crate::audit::Pending>, Response> {
        let Some(audit) = self.audit() else {
            return Ok(None);
        };
        if let Some(reason) = audit.degraded_reason() {
            return Err(json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({ "error": format!("the audit log is degraded ({reason}); refusing the receiver mutation") }),
            ));
        }
        Ok(Some(crate::audit::Pending::system(
            actor, action, target, params,
        )))
    }

    #[allow(clippy::result_large_err)]
    async fn record_mutation(
        &self,
        pending: Option<crate::audit::Pending>,
        status: StatusCode,
    ) -> Result<(), Response> {
        let (Some(audit), Some(pending)) = (self.audit(), pending) else {
            return Ok(());
        };
        audit
            .record_once_async(&pending, status.as_u16())
            .await
            .map_err(|e| {
                audit.mark_degraded(&e);
                json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": format!("the audit record failed ({e}); the mutation may have applied") }),
                )
            })
    }

    #[allow(clippy::result_large_err)]
    async fn finish_mutation(
        &self,
        pending: Option<crate::audit::Pending>,
        status: StatusCode,
    ) -> Result<(), Response> {
        let (Some(audit), Some(pending)) = (self.audit(), pending) else {
            return Ok(());
        };
        audit
            .finish_async(&pending, status.as_u16())
            .await
            .map_err(|e| {
                audit.mark_degraded(&e);
                json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": format!("the audit end record failed ({e}); the mutation may have applied") }),
                )
            })
    }
}

impl std::ops::Deref for BuddyState {
    type Target = Receiver;
    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

impl axum::extract::FromRef<Arc<AppState>> for BuddyState {
    fn from_ref(state: &Arc<AppState>) -> Self {
        BuddyState {
            // The route middleware has already answered 503 when no receiver is
            // configured. This fallback only covers the tiny window where a
            // settings change disables receive after the middleware ran; it
            // points at a nonexistent path so it can never write.
            receiver: state.buddy.current().unwrap_or_else(emergency_receiver),
            app: Some(state.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chain_summaries, clear_receiver_if_current, enrollment_quota, instance_audience, Receiver,
    };
    use crate::buddy::envelope::{Manifest, ManifestChunk, ENVELOPE_VERSION};
    use crate::node_settings::BuddySettings;
    use crate::state::AppState;
    use std::sync::Arc;

    fn receiver_named(name: &str) -> Receiver {
        let peers = Arc::new(crate::buddy::peers::PeerStore::new(""));
        let auth = Arc::new(crate::buddy::auth::Authenticator::new(peers.clone()));
        let store = Arc::new(crate::buddy::store::Store::new("/nonexistent-buddy-test"));
        Receiver::new(store, peers, auth, name)
    }

    fn chunk(index: i64) -> ManifestChunk {
        ManifestChunk {
            index,
            plain_bytes: 1024,
            sealed_bytes: 1088,
            generation: 1,
            sha256_plain: format!("sha-{index}"),
        }
    }

    fn manifest(chain: &str) -> Manifest {
        Manifest {
            version: ENVELOPE_VERSION,
            source: "peer-a".to_string(),
            chain: chain.to_string(),
            kind: "snapshot".to_string(),
            from_snapshot: String::new(),
            to_snapshot: format!("{chain}-snap"),
            from_guid: String::new(),
            to_guid: format!("{chain}-guid"),
            created_at: "2026-01-02T03:04:05Z".parse().unwrap(),
            key_id: "key-1".to_string(),
            sequence: 7,
            generation: 1,
            stream_prefix: "prefix".to_string(),
            chunk_plain_size: 1024,
            chunks: vec![chunk(0), chunk(1)],
            dek_wrapped: "dek".to_string(),
            signature: String::new(),
        }
    }

    #[test]
    fn two_receivers_with_the_same_name_get_distinct_audiences() {
        let a = receiver_named("naslos");
        let b = receiver_named("naslos");
        assert_eq!(a.name, b.name);
        assert_ne!(
            a.audience, b.audience,
            "equal operator names must not share a signing audience"
        );
        assert!(!a.audience.is_empty());
        assert_eq!(instance_audience("  ").matches(':').count(), 2);
    }

    #[test]
    fn enrollment_cannot_raise_its_own_quota() {
        assert_eq!(enrollment_quota(0, 100), 100);
        assert_eq!(enrollment_quota(50, 100), 50);
        assert_eq!(enrollment_quota(10_000, 100), 100);
        assert_eq!(enrollment_quota(i64::MAX, 0), 1i64 << 40);
    }

    fn receive_settings(dataset: &str, host_path: &str) -> BuddySettings {
        BuddySettings {
            receive_enabled: true,
            receive_dataset: dataset.into(),
            receive_host_path: host_path.into(),
            receive_path: String::new(),
        }
    }

    #[tokio::test]
    async fn a_reconciler_clear_does_not_wipe_a_newly_published_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::for_test("secret");
        state.node_settings = Arc::new(crate::node_settings::Store::with_roots(
            &dir.path().join("node-settings.json").display().to_string(),
            "/var/mnt",
            "/pools",
        ));
        state
            .node_settings
            .update_buddy(receive_settings("tank/buddy", "/var/mnt/tank/buddy"))
            .unwrap();
        let stale = state.node_settings.generation();

        // An admin PUT (or another writer) replaces the setting and publishes a
        // receiver while the reconciler is resolving the old one.
        state
            .node_settings
            .update_buddy(receive_settings("tank/other", "/var/mnt/tank/other"))
            .unwrap();
        state.buddy.set(Some(Arc::new(receiver_named("naslos"))));

        clear_receiver_if_current(&state, stale).await;
        assert!(
            state.buddy.is_configured(),
            "a stale reconciler must not clear a receiver the admin just published"
        );

        // The current generation still clears a receiver the reconciler could
        // not validate.
        let current = state.node_settings.generation();
        clear_receiver_if_current(&state, current).await;
        assert!(!state.buddy.is_configured());
    }

    #[tokio::test]
    async fn a_receive_apply_reserves_the_mountpoint_before_the_agent_chowns_it() {
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let host_root = dir.path().join("host");
        let mount_root = dir.path().join("pools");
        let host_dataset = host_root.join("tank/buddy");
        let mounted = mount_root.join("tank/buddy");
        std::fs::create_dir_all(&host_dataset).unwrap();
        std::fs::create_dir_all(&mounted).unwrap();

        let registry = Arc::new(crate::datasets::Registry::new("", ""));
        // What the registry had claimed at the moment the agent was asked to
        // chown the root: an empty value means the reservation came too late.
        let observed = Arc::new(std::sync::Mutex::new(None::<String>));
        let observed_handler = observed.clone();
        let registry_handler = registry.clone();
        let dataset = host_dataset.display().to_string();
        let dataset_for_store = dataset.clone();
        let app = Router::new()
            .route(
                "/api/v1/datasets",
                get(move || {
                    let dataset = dataset.clone();
                    async move {
                        axum::Json(serde_json::json!([{
                            "name": "tank/buddy",
                            "mountpoint": dataset,
                            "mounted": true,
                        }]))
                    }
                }),
            )
            .route(
                "/api/v1/buddy/store",
                axum::routing::post(move |body: axum::body::Body| {
                    let dataset = dataset_for_store.clone();
                    let observed = observed_handler.clone();
                    let registry = registry_handler.clone();
                    async move {
                        let _ = axum::body::to_bytes(body, usize::MAX).await;
                        *observed.lock().unwrap() = registry.buddy_reservation();
                        axum::Json(serde_json::json!({
                            "dataset": "tank/buddy",
                            "mountpoint": dataset,
                            "relative": "tank/buddy",
                        }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut state = AppState::for_test("secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&format!("http://{addr}"), "", "").unwrap(),
        ));
        state.datasets_registry = registry;
        state.node_settings = Arc::new(crate::node_settings::Store::with_roots(
            &dir.path().join("node-settings.json").display().to_string(),
            &host_root.display().to_string(),
            &mount_root.display().to_string(),
        ));
        state.shares = std::sync::Mutex::new(crate::shares::Manager::new("", "/var/mnt"));

        let applied = super::apply_receive_setting(&state, true, "tank/buddy", None)
            .await
            .expect("the agent validated the dataset");
        assert_eq!(applied.receive_dataset, "tank/buddy");
        assert_eq!(
            observed.lock().unwrap().as_deref(),
            Some(host_dataset.to_str().unwrap()),
            "the mountpoint must be claimed before prepare_buddy_store runs"
        );
        // The claim is committed, not released: the registry now guards the
        // live receive path instead of the in-flight reservation.
        assert!(state.datasets_registry.buddy_reservation().is_none());
        assert_eq!(
            state.datasets_registry.receive_buddy_path().as_deref(),
            Some(host_dataset.to_str().unwrap())
        );
    }

    #[test]
    fn chain_summaries_use_camel_case_keys_and_manifest_values() {
        let summaries = chain_summaries(&[manifest("one"), manifest("two")]);
        assert_eq!(summaries.len(), 2, "one summary per manifest");

        let first = &summaries[0];
        assert_eq!(first["chain"], serde_json::json!("one"), "chain");
        assert_eq!(first["kind"], serde_json::json!("snapshot"), "kind");
        assert_eq!(
            first["createdAt"],
            serde_json::json!("2026-01-02T03:04:05Z"),
            "createdAt should be the RFC 3339 timestamp"
        );
        assert_eq!(
            first["fromSnapshot"],
            serde_json::json!(""),
            "fromSnapshot should be present even when empty"
        );
        assert_eq!(
            first["toSnapshot"],
            serde_json::json!("one-snap"),
            "toSnapshot"
        );
        assert_eq!(first["fromGUID"], serde_json::json!(""), "fromGUID");
        assert_eq!(first["toGUID"], serde_json::json!("one-guid"), "toGUID");
        assert_eq!(
            first["chunks"],
            serde_json::json!(2),
            "chunks should be the chunk count, not the chunk list"
        );
        assert_eq!(first["sequence"], serde_json::json!(7), "sequence");

        let second = &summaries[1];
        assert_eq!(second["chain"], serde_json::json!("two"), "second chain");
        assert_eq!(
            second["toGUID"],
            serde_json::json!("two-guid"),
            "second toGUID"
        );
    }

    #[tokio::test]
    async fn enroll_locks_out_after_five_invalid_tokens() {
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let peers = Arc::new(crate::buddy::peers::PeerStore::new(
            dir.path().join("peers.json").to_str().unwrap(),
        ));
        let auth = Arc::new(crate::buddy::auth::Authenticator::new(peers.clone()));
        let store = Arc::new(crate::buddy::store::Store::new(
            dir.path().join("store").to_str().unwrap(),
        ));
        let mut receiver = Receiver::new(store, peers, auth, "naslos");
        receiver.enroll_token = "correct-token".to_string();
        let state = super::BuddyState {
            receiver: Arc::new(receiver),
            app: None,
        };
        let connect = Some(axum::extract::Extension(axum::extract::ConnectInfo(
            std::net::SocketAddr::from(([192, 0, 2, 10], 43210u16)),
        )));

        for attempt in 0..5 {
            let resp = super::enroll(
                axum::extract::State(state.clone()),
                axum::http::HeaderMap::new(),
                connect,
                axum::body::Body::from(r#"{"token":"wrong","name":"p","publicKey":"bad"}"#),
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "attempt {attempt} should be 401"
            );
        }

        let locked = super::enroll(
            axum::extract::State(state.clone()),
            axum::http::HeaderMap::new(),
            connect,
            axum::body::Body::from(r#"{"token":"correct-token","name":"p","publicKey":"bad"}"#),
        )
        .await;
        assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            locked
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER),
            "429 must include Retry-After"
        );

        // A distinct peer IP must NOT be locked out by one client's 5 failures.
        let other = Some(axum::extract::Extension(axum::extract::ConnectInfo(
            std::net::SocketAddr::from(([198, 51, 100, 20], 43211u16)),
        )));
        let other_resp = super::enroll(
            axum::extract::State(state),
            axum::http::HeaderMap::new(),
            other,
            axum::body::Body::from(r#"{"token":"wrong","name":"p","publicKey":"bad"}"#),
        )
        .await;
        assert_eq!(
            other_resp.status(),
            StatusCode::UNAUTHORIZED,
            "a single client's 5 failures must not DoS other client IPs"
        );
    }

    #[tokio::test]
    async fn status_returns_only_calling_peer_name() {
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let peers = Arc::new(crate::buddy::peers::PeerStore::new(
            dir.path().join("peers.json").to_str().unwrap(),
        ));
        let id_a = crate::buddy::keys::new_identity("peer-alpha").unwrap();
        let id_b = crate::buddy::keys::new_identity("peer-secret-other").unwrap();
        peers
            .add(crate::buddy::Peer {
                name: "peer-alpha".into(),
                public_key: id_a.public_key.clone(),
                allowed_sources: vec!["tank/a".into()],
                quota_bytes: 0,
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        peers
            .add(crate::buddy::Peer {
                name: "peer-secret-other".into(),
                public_key: id_b.public_key.clone(),
                allowed_sources: vec!["tank/b".into()],
                quota_bytes: 0,
                enabled: true,
                ..Default::default()
            })
            .unwrap();

        let auth = Arc::new(crate::buddy::auth::Authenticator::new(peers.clone()));
        let store = Arc::new(crate::buddy::store::Store::new(store_dir.to_str().unwrap()));
        let receiver = Arc::new(Receiver::new(store, peers, auth, "naslos"));

        let uri = "/api/buddy/v1/status";
        let digest = crate::buddy::auth::body_digest(b"");
        let signed = crate::buddy::auth::sign_request_for(
            &id_a,
            "GET",
            uri,
            &digest,
            &receiver.audience,
            chrono::Utc::now(),
        )
        .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            crate::buddy::auth::HEADER_KEY_ID,
            signed.key_id.parse().unwrap(),
        );
        headers.insert(
            crate::buddy::auth::HEADER_TIMESTAMP,
            signed.timestamp.parse().unwrap(),
        );
        headers.insert(
            crate::buddy::auth::HEADER_NONCE,
            signed.nonce.parse().unwrap(),
        );
        headers.insert(
            crate::buddy::auth::HEADER_SIGNATURE,
            signed.signature.parse().unwrap(),
        );

        let state = super::BuddyState {
            receiver,
            app: None,
        };
        let resp = super::status(axum::extract::State(state), headers, uri.parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["peers"], serde_json::json!(["peer-alpha"]));
    }
}
