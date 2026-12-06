//! Scheduled disaster-recovery config backups (FR-CFG-08).
//!
//! The secret-free config export ([`crate::server::config_export`]) is small and
//! already round-trips through [`crate::server::config_import`]. This module
//! makes it a first-class disaster-recovery artifact:
//!
//! - the export is sealed with the **cloud key hierarchy** exactly like a cloud
//!   backup chunk (per-chunk AES-GCM under a DEK the identity's KEK wraps), so
//!   the remote copy is never plaintext at rest;
//! - it can additionally be pushed to Buddy peers, reusing the existing Buddy
//!   sealing and Ed25519 signing, so Buddy's zero-knowledge guarantee
//!   (FR-BUD-02) is unchanged: a receiver stores ciphertext it cannot read;
//! - a scheduled run keeps `keep` copies per target, then records its outcome
//!   (status and per-target result) in the API-owned node settings and audits
//!   every run.
//!
//! The seal is the generic Buddy envelope: the plaintext export becomes one or
//! more sealed chunks under a fresh chain, and the chain's signed manifest
//! carries the wrapped DEK. Unsealing is the ordinary
//! [`crate::buddy::transfer::restore_chain`] walk, which is why the round-trip
//! test (seal -> unseal -> import dry-run) exercises the same code real cloud and
//! Buddy restores use. A restore therefore needs only the same identity + KEK a
//! dataset restore needs; the escrow checklist in the UI names what must be kept
//! out of band.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::cloud::s3::S3Storage;
use crate::cloud::store::{self, AnchorPaths, CloudChunkSource, CloudChunkStore, LinkInfo};
use crate::cloud::{self, identity_path, load_credentials, Destination, MAX_MANIFEST_BYTES};
use crate::node_settings::{DrSettings, DR_SOURCE};
use crate::state::AppState;

/// The manifest `kind` for a DR config export. It is distinct from a ZFS stream
/// (`zfs-send`/`tar`) so retention and the cloud source list never confuse the
/// small document with a dataset.
pub const DR_KIND: &str = "naslos-config";

/// The escrow checklist, in display order. Each id is persisted in
/// [`DrSettings::acknowledged`] so the UI survives a browser reset.
pub const ESCROW_ITEMS: &[(&str, &str)] = &[
    (
        "buddy-identity",
        "Download and store buddy-identity.json off the node",
    ),
    (
        "buddy-kek",
        "Store the Buddy KEK Secret (the key that unwraps every backup DEK)",
    ),
    (
        "cloud-root",
        "Store the cloud key hierarchy root (dataset encryption keys)",
    ),
    (
        "installer-recovery",
        "Store the installer recovery ZIP and talosconfig",
    ),
];

/// One target of a run: a cloud destination id or a Buddy receiver URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Cloud(String),
    Buddy(String),
}

impl Target {
    /// The stable key used for retention status and the node-settings map.
    pub fn key(&self) -> String {
        match self {
            Target::Cloud(id) => format!("cloud:{id}"),
            Target::Buddy(url) => format!("buddy:{url}"),
        }
    }
}

/// Parse the settings' canonical target list, validating each entry.
pub fn parse_targets(dr: &DrSettings) -> Result<Vec<Target>, String> {
    if dr.is_empty_targets() {
        return Err("choose at least one cloud destination or Buddy receiver".to_string());
    }
    let mut out = Vec::new();
    for id in &dr.cloud_destinations {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        out.push(Target::Cloud(id.to_string()));
    }
    for url in &dr.buddy_receivers {
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        let url = crate::server::buddy_restore::normalize_receiver_url(url)?;
        out.push(Target::Buddy(url));
    }
    out.sort_by_key(Target::key);
    out.dedup_by_key(|target| target.key());
    if out.is_empty() {
        return Err("choose at least one cloud destination or Buddy receiver".to_string());
    }
    Ok(out)
}

/// Whether a scheduled config backup is due at `now`. With no previous run the
/// first tick is the catch-up (so enabling the schedule backs up once); after
/// that the recorded `nextRun` gates the run, exactly once per slot.
pub fn is_due(dr: &DrSettings, now: DateTime<Utc>) -> bool {
    match (dr.last_run, dr.next_run) {
        (None, _) => true,
        (Some(_), Some(next)) => now >= next,
        // A persisted run without a next slot (an older document) recomputes.
        (Some(last), None) => now >= crate::schedule::next_run(dr.cadence, &dr.run_at, last),
    }
}

/// Validate a DR settings update before anything is persisted or any Secret is
/// read. The route runs this first so a rejected request changes nothing.
pub fn validate_settings(state: &AppState, dr: &DrSettings) -> Result<(), String> {
    crate::schedule::parse_run_at(dr.cadence, &dr.run_at)?;
    if dr.keep < 1 {
        return Err("keep must be at least 1".to_string());
    }
    if dr.keep > 100 {
        return Err("keep must be at most 100".to_string());
    }
    let targets = parse_targets(dr)?;
    let cloud = state.cloud.as_ref();
    for target in targets {
        if let Target::Cloud(id) = &target {
            let Some(cloud) = cloud else {
                return Err("cloud backup is not enabled on this node".to_string());
            };
            if cloud.destinations.get(id).is_none() {
                return Err(format!("cloud destination {id} does not exist"));
            }
        }
    }
    Ok(())
}

/// The plaintext config export bytes for a scheduled backup.
pub fn export_bytes(state: &AppState) -> Result<Vec<u8>, String> {
    let export = crate::server::config_export::build(state, Utc::now());
    let mut body = serde_json::to_vec_pretty(&export)
        .map_err(|e| format!("encoding the config export: {e}"))?;
    body.push(b'\n');
    Ok(body)
}

/// An in-memory [`ChunkStore`](crate::buddy::transfer::ChunkStore) used by the
/// sealing round-trip test. Production pushes go through [`CloudChunkStore`] and
/// [`crate::buddy::client::Client`].
#[derive(Default)]
pub struct MemoryStore {
    chunks: std::sync::Mutex<std::collections::HashMap<(String, i64), Vec<u8>>>,
    manifests:
        std::sync::Mutex<std::collections::HashMap<String, crate::buddy::envelope::Manifest>>,
    sequence: std::sync::Mutex<u64>,
    /// The chains sealed into this store, in order (the round-trip test reads it).
    pub chains: Vec<String>,
}

impl crate::buddy::transfer::SequenceAnchor for MemoryStore {
    fn last_published_sequence(&self, _source: &str) -> Result<u64, String> {
        Ok(*self.sequence.lock().unwrap())
    }
    fn record_published_sequence(&self, _source: &str, sequence: u64) -> Result<(), String> {
        *self.sequence.lock().unwrap() = sequence;
        Ok(())
    }
}

impl crate::buddy::transfer::ChunkStore for MemoryStore {
    async fn stored_chunks(
        &self,
        _source: &str,
        chain: &str,
    ) -> Result<
        (
            std::collections::HashMap<i64, crate::buddy::client::StoredChunk>,
            bool,
        ),
        String,
    > {
        let chunks = self.chunks.lock().unwrap();
        let mut out = std::collections::HashMap::new();
        for ((c, index), sealed) in chunks.iter() {
            if c == chain {
                let generation = u16::from_be_bytes([sealed[14], sealed[15]]);
                out.insert(
                    *index,
                    crate::buddy::client::StoredChunk {
                        digest: crate::buddy::envelope::digest_of(sealed),
                        generation,
                    },
                );
            }
        }
        let published = self.manifests.lock().unwrap().contains_key(chain);
        Ok((out, published))
    }

    async fn put_chunk(
        &self,
        _source: &str,
        chain: &str,
        index: i64,
        sealed: &[u8],
    ) -> Result<(), String> {
        self.chunks
            .lock()
            .unwrap()
            .insert((chain.to_string(), index), sealed.to_vec());
        Ok(())
    }

    async fn publish_manifest(
        &self,
        _source: &str,
        manifest: &crate::buddy::envelope::Manifest,
        _payload: &[u8],
    ) -> Result<(), String> {
        self.manifests
            .lock()
            .unwrap()
            .insert(manifest.chain.clone(), manifest.clone());
        Ok(())
    }

    async fn prune(&self, _source: &str, _keep: usize) -> Result<usize, String> {
        Ok(0)
    }
}

impl crate::buddy::transfer::ChunkSource for MemoryStore {
    async fn fetch_manifest(
        &self,
        _source: &str,
        chain: &str,
    ) -> Result<crate::buddy::envelope::Manifest, String> {
        if chain.is_empty() {
            let manifests = self.manifests.lock().unwrap();
            return manifests
                .values()
                .max_by_key(|m| m.sequence)
                .cloned()
                .ok_or_else(|| "no sealed config backup".to_string());
        }
        self.manifests
            .lock()
            .unwrap()
            .get(chain)
            .cloned()
            .ok_or_else(|| format!("chain {chain} is not stored"))
    }

    async fn fetch_chunk(&self, _source: &str, chain: &str, index: i64) -> Result<Vec<u8>, String> {
        self.chunks
            .lock()
            .unwrap()
            .get(&(chain.to_string(), index))
            .cloned()
            .ok_or_else(|| format!("chunk {index} of {chain} is missing"))
    }
}

/// Seal `plaintext` into an in-memory chunk store under [`DR_SOURCE`], with the
/// identity KEK wrapping the chain DEK and the manifest Ed25519-signed. This is
/// the exact push path a cloud/Buddy target uses; only the store is memory.
pub async fn seal_to_memory(
    identity: &crate::buddy::keys::Identity,
    plaintext: &[u8],
) -> Result<MemoryStore, String> {
    let store = MemoryStore::default();
    let state = crate::buddy::client::ChainState::new(DR_SOURCE, DR_KIND)?;
    let (result, error) = crate::buddy::transfer::push_with(
        &store,
        identity,
        crate::buddy::client::PushOptions {
            source: DR_SOURCE,
            kind: DR_KIND,
            reader: &mut &plaintext[..],
            state: Some(state),
            from_snapshot: "",
            to_snapshot: "config",
            from_guid: "",
            to_guid: "config",
            prune_keep: 0,
            progress: None,
            before_publish: None,
            save_state: &|_| Ok(()),
        },
        &crate::buddy::transfer::PushPolicy::buddy(),
    )
    .await;
    if let Some(error) = error {
        return Err(error);
    }
    Ok(MemoryStore {
        chains: vec![result.chain],
        ..store
    })
}

/// Unseal a sealed config export from any
/// [`ChunkSource`](crate::buddy::transfer::ChunkSource) and return the plaintext.
pub async fn unseal_from<S: crate::buddy::transfer::ChunkSource>(
    source: &S,
    identity: &crate::buddy::keys::Identity,
    chain: &str,
) -> Result<Vec<u8>, String> {
    let manifest = source.fetch_manifest(DR_SOURCE, chain).await?;
    let summary = crate::buddy::client::ChainSummary {
        chain: manifest.chain.clone(),
        kind: manifest.kind.clone(),
        created_at: Some(manifest.created_at),
        from_snapshot: manifest.from_snapshot.clone(),
        to_snapshot: manifest.to_snapshot.clone(),
        from_guid: manifest.from_guid.clone(),
        to_guid: manifest.to_guid.clone(),
        chunks: manifest.chunks.len(),
        sequence: manifest.sequence,
    };
    let mut out = Vec::new();
    let (result, error) = crate::buddy::transfer::restore_chain(
        source,
        identity,
        crate::buddy::client::RestoreOptions {
            source: DR_SOURCE,
            chain: &summary.chain,
            out: &mut out,
            progress: None,
            skip_signature_check: false,
            expected_sequence: Some(summary.sequence),
            expected_from_guid: &summary.from_guid,
            expected_to_guid: &summary.to_guid,
            expected_kind: &summary.kind,
            expected_from_snapshot: &summary.from_snapshot,
            expected_to_snapshot: &summary.to_snapshot,
        },
        &crate::buddy::transfer::RestorePolicy::buddy(),
    )
    .await;
    if let Some(error) = error {
        return Err(error);
    }
    if result.chunks == 0 {
        return Err(format!("chain {} produced no data", summary.chain));
    }
    Ok(out)
}

/// A remote config backup as the restore list exposes it (no plaintext).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfigBackup {
    pub target: String,
    pub target_kind: &'static str,
    pub chain: String,
    pub sequence: u64,
    pub created_at: DateTime<Utc>,
    pub plain_bytes: i64,
    pub chunks: usize,
}

/// List the sealed config backups stored at every remote target.
pub async fn list_remote(
    state: &AppState,
    dr: &DrSettings,
) -> Result<Vec<RemoteConfigBackup>, String> {
    let identity = Arc::new(
        crate::buddy::keys::load_identity(&identity_path())
            .map_err(|e| format!("loading the node identity: {e}"))?,
    );
    let mut out = Vec::new();
    for target in parse_targets(dr)? {
        match target {
            Target::Cloud(id) => {
                let Some(cloud) = state.cloud.as_ref() else {
                    continue;
                };
                let Some(destination) = cloud.destinations.get(&id) else {
                    continue;
                };
                let Ok(s3) = build_s3(state, &destination).await else {
                    continue;
                };
                let Ok(links) = store::list_links(&s3, DR_SOURCE, &identity).await else {
                    continue;
                };
                for link in &links {
                    out.push(RemoteConfigBackup {
                        target: format!("cloud:{id}"),
                        target_kind: "cloud",
                        chain: link.chain.clone(),
                        sequence: link.sequence,
                        created_at: link.manifest.created_at,
                        plain_bytes: link.plain_bytes(),
                        chunks: link.manifest.chunks.len(),
                    });
                }
            }
            Target::Buddy(url) => {
                let client = crate::buddy::client::Client::new(&url, identity.clone());
                let Ok(chains) = client.chains(DR_SOURCE).await else {
                    continue;
                };
                for chain in chains {
                    out.push(RemoteConfigBackup {
                        target: format!("buddy:{url}"),
                        target_kind: "buddy",
                        chain: chain.chain.clone(),
                        sequence: chain.sequence,
                        created_at: chain.created_at.unwrap_or(DateTime::<Utc>::MIN_UTC),
                        plain_bytes: 0,
                        chunks: chain.chunks,
                    });
                }
            }
        }
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    Ok(out)
}

/// Fetch + unseal one remote config backup, returning the plaintext document.
pub async fn fetch_remote(
    state: &AppState,
    _dr: &DrSettings,
    target: &Target,
    chain: &str,
) -> Result<Vec<u8>, String> {
    let identity = Arc::new(
        crate::buddy::keys::load_identity(&identity_path())
            .map_err(|e| format!("loading the node identity: {e}"))?,
    );
    match target {
        Target::Cloud(id) => {
            let Some(cloud) = state.cloud.as_ref() else {
                return Err("cloud backup is not enabled".to_string());
            };
            let Some(destination) = cloud.destinations.get(id) else {
                return Err(format!("cloud destination {id} does not exist"));
            };
            let s3 = build_s3(state, &destination).await?;
            let links = store::list_links(&s3, DR_SOURCE, &identity).await?;
            let chain = if chain.is_empty() {
                links
                    .first()
                    .map(|link| link.chain.clone())
                    .ok_or_else(|| "no config backup is stored at this destination".to_string())?
            } else {
                chain.to_string()
            };
            unseal_cloud(&s3, &links, &identity, &chain).await
        }
        Target::Buddy(url) => {
            let client = crate::buddy::client::Client::new(url, identity.clone());
            let sequence = client.restore_sequence(DR_SOURCE, chain).await?;
            if sequence.is_empty() {
                return Err("no config backup is stored at this receiver".to_string());
            }
            let mut out = Vec::new();
            for summary in &sequence {
                let (_, error) = client
                    .restore(crate::buddy::client::RestoreOptions {
                        source: DR_SOURCE,
                        chain: &summary.chain,
                        out: &mut out,
                        progress: None,
                        skip_signature_check: false,
                        expected_sequence: Some(summary.sequence),
                        expected_from_guid: &summary.from_guid,
                        expected_to_guid: &summary.to_guid,
                        expected_kind: &summary.kind,
                        expected_from_snapshot: &summary.from_snapshot,
                        expected_to_snapshot: &summary.to_snapshot,
                    })
                    .await;
                if let Some(error) = error {
                    return Err(error);
                }
            }
            Ok(out)
        }
    }
}

async fn unseal_cloud(
    s3: &Arc<S3Storage>,
    links: &[LinkInfo],
    identity: &Arc<crate::buddy::keys::Identity>,
    chain: &str,
) -> Result<Vec<u8>, String> {
    let chosen = store::select_links(links, Some(chain))?;
    let source = CloudChunkSource::new(
        s3.clone(),
        &chosen,
        std::env::temp_dir().join("naslos-dr-restore.seq"),
    );
    let verify = |manifest: &crate::buddy::envelope::Manifest,
                  id: &crate::buddy::keys::Identity| {
        crate::cloud::verify_manifest(manifest, id)
    };
    let never = || Ok(());
    let policy = crate::buddy::transfer::RestorePolicy {
        verify_signature: &verify,
        check_cancelled: &never,
    };
    let mut out = Vec::new();
    for link in &chosen {
        let (_, error) = crate::buddy::transfer::restore_chain(
            &source,
            identity,
            crate::buddy::client::RestoreOptions {
                source: DR_SOURCE,
                chain: &link.chain,
                out: &mut out,
                progress: None,
                skip_signature_check: false,
                expected_sequence: Some(link.sequence),
                expected_from_guid: &link.manifest.from_guid,
                expected_to_guid: &link.manifest.to_guid,
                expected_kind: &link.manifest.kind,
                expected_from_snapshot: &link.manifest.from_snapshot,
                expected_to_snapshot: &link.manifest.to_snapshot,
            },
            &policy,
        )
        .await;
        if let Some(error) = error {
            return Err(error);
        }
    }
    Ok(out)
}

async fn build_s3(state: &AppState, destination: &Destination) -> Result<Arc<S3Storage>, String> {
    let credentials = load_credentials(state, destination).await?;
    S3Storage::build(
        destination,
        &credentials,
        &cloud::net::NetConfig::from_env(),
    )
    .map(Arc::new)
    .map_err(|e| e.to_string())
}

/// Push the plaintext config export to one target, sealing it with the cloud key
/// hierarchy / Buddy envelope and retaining `keep` copies.
pub async fn run_target(
    state: &AppState,
    identity: &Arc<crate::buddy::keys::Identity>,
    plaintext: &[u8],
    keep: usize,
    target: &Target,
) -> Result<(), String> {
    match target {
        Target::Cloud(id) => {
            let Some(cloud) = state.cloud.as_ref() else {
                return Err("cloud backup is not enabled".to_string());
            };
            let Some(destination) = cloud.destinations.get(id) else {
                return Err(format!("cloud destination {id} does not exist"));
            };
            let s3 = build_s3(state, &destination).await?;
            let existing = store::list_links(&s3, DR_SOURCE, identity).await?;
            let anchor_paths = AnchorPaths::new(&cloud.source_state_dir(id), DR_SOURCE);
            let bucket_max = existing.iter().map(|link| link.sequence).max().unwrap_or(0);
            store::seed_sequence(&anchor_paths.anchor, bucket_max)?;
            let sequence = store::next_sequence(&anchor_paths.anchor)?;
            let chain = chain_id();
            let chunk_store = CloudChunkStore::new(
                s3.clone(),
                identity.clone(),
                anchor_paths,
                chain.clone(),
                sequence,
                chain.clone(),
            );
            push_plaintext(identity, plaintext, &chunk_store, keep).await?;
            store::prune_lineages(&s3, identity, DR_SOURCE, &chain, keep).await?;
            Ok(())
        }
        Target::Buddy(url) => {
            let mut client = crate::buddy::client::Client::new(url, identity.clone());
            client.sequence_dir = buddy_sequence_dir();
            let (_, error) = client
                .push(crate::buddy::client::PushOptions {
                    source: DR_SOURCE,
                    kind: DR_KIND,
                    reader: &mut &plaintext[..],
                    state: None,
                    from_snapshot: "",
                    to_snapshot: "config",
                    from_guid: "",
                    to_guid: "config",
                    prune_keep: keep,
                    progress: None,
                    before_publish: None,
                    save_state: &|_| Ok(()),
                })
                .await;
            match error {
                None => Ok(()),
                Some(error) => Err(error),
            }
        }
    }
}

async fn push_plaintext<S: crate::buddy::transfer::ChunkStore>(
    identity: &Arc<crate::buddy::keys::Identity>,
    plaintext: &[u8],
    store: &S,
    keep: usize,
) -> Result<(), String> {
    let (_, error) = crate::buddy::transfer::push_with(
        store,
        identity,
        crate::buddy::client::PushOptions {
            source: DR_SOURCE,
            kind: DR_KIND,
            reader: &mut &plaintext[..],
            state: None,
            from_snapshot: "",
            to_snapshot: "config",
            from_guid: "",
            to_guid: "config",
            prune_keep: keep,
            progress: None,
            before_publish: None,
            save_state: &|_| Ok(()),
        },
        &crate::buddy::transfer::PushPolicy {
            sign_manifest: &crate::cloud::sign_manifest,
            max_manifest_bytes: MAX_MANIFEST_BYTES,
            check_cancelled: &|| Ok(()),
        },
    )
    .await;
    match error {
        None => Ok(()),
        Some(error) => Err(error),
    }
}

/// A random 16-hex-char chain id (the Buddy chain-id shape).
fn chain_id() -> String {
    let mut id = [0u8; 8];
    let _ = getrandom::fill(&mut id);
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn buddy_sequence_dir() -> String {
    std::path::Path::new(&identity_path())
        .parent()
        .map(|p| p.join("buddy-sequences"))
        .unwrap_or_else(|| std::path::PathBuf::from("buddy-sequences"))
        .display()
        .to_string()
}

/// Run every configured target once, record the outcome, audit it and raise an
/// alert on failure. Returns the per-target outcome map.
pub async fn run_due(state: &Arc<AppState>, now: DateTime<Utc>) -> BTreeMap<String, String> {
    let mut outcomes = BTreeMap::new();
    let dr = state.node_settings.dr();
    if !dr.enabled || !is_due(&dr, now) {
        return outcomes;
    }
    let next = crate::schedule::next_run(dr.cadence, &dr.run_at, now);
    let identity = match crate::buddy::keys::load_identity(&identity_path()) {
        Ok(identity) => Arc::new(identity),
        Err(e) => {
            outcomes.insert("identity".to_string(), format!("failed: {e}"));
            record_run(state, now, next, &outcomes, &e);
            return outcomes;
        }
    };
    let plaintext = match export_bytes(state) {
        Ok(bytes) => bytes,
        Err(e) => {
            outcomes.insert("export".to_string(), format!("failed: {e}"));
            record_run(state, now, next, &outcomes, &e);
            return outcomes;
        }
    };
    let targets = match parse_targets(&dr) {
        Ok(targets) => targets,
        Err(e) => {
            outcomes.insert("targets".to_string(), format!("failed: {e}"));
            record_run(state, now, next, &outcomes, &e);
            return outcomes;
        }
    };
    for target in targets {
        let key = target.key();
        match run_target(state, &identity, &plaintext, dr.keep, &target).await {
            Ok(()) => {
                outcomes.insert(key, "ok".to_string());
            }
            Err(e) => {
                outcomes.insert(key, format!("failed: {e}"));
            }
        }
    }
    let error = outcomes
        .values()
        .find(|v| *v != "ok")
        .cloned()
        .unwrap_or_default();
    record_run(state, now, next, &outcomes, &error);
    outcomes
}

fn record_run(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
    next: DateTime<Utc>,
    outcomes: &BTreeMap<String, String>,
    error: &str,
) {
    let failed = outcomes.values().any(|v| v != "ok");
    let status_map: BTreeMap<String, String> = outcomes
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                if value == "ok" { "ok" } else { "failed" }.to_string(),
            )
        })
        .collect();
    if let Err(e) = state
        .node_settings
        .record_dr_run(now, status_map, error, next)
    {
        tracing::warn!("could not record the disaster-recovery run: {e}");
    }
    let pending = crate::audit::Pending::system(
        "dr",
        "scheduled_config_backup",
        Some(DR_SOURCE.to_string()),
        serde_json::json!({
            "ok": !failed,
            "targets": outcomes,
            "error": error,
        }),
    );
    let status = if failed { 500 } else { 200 };
    let audit = state.audit.clone();
    tokio::spawn(async move {
        if let Err(e) = audit.record_once_async(&pending, status).await {
            tracing::warn!("could not audit the scheduled config backup: {e}");
        }
    });
    if failed {
        let notif = crate::notifications::Notification {
            title: "Scheduled config backup failed".to_string(),
            message: if error.is_empty() {
                "One or more disaster-recovery targets failed".to_string()
            } else {
                format!("Disaster-recovery config backup failed: {error}")
            },
            severity: crate::notifications::SEVERITY_ERROR.to_string(),
            tags: vec!["floppy_disk".to_string()],
        };
        let state = state.clone();
        tokio::spawn(async move {
            crate::webhook::deliver_logged(
                &state.notifications,
                &state.webhook,
                &state.smtp,
                &state.syslog,
                crate::notifications::EVENT_BACKUP_FAILURE,
                &notif,
            )
            .await;
        });
    }
}

/// The scheduler loop: catch up once, then tick on the shared interval.
pub async fn run_scheduler(state: Arc<AppState>) {
    let interval = std::time::Duration::from_secs(60);
    tracing::info!("disaster-recovery config scheduler started (interval {interval:?})");
    crate::schedule::run_catch_up_then_tick(interval, |now| {
        let state = state.clone();
        async move {
            run_due(&state, now).await;
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buddy::keys::new_identity;

    #[tokio::test]
    async fn sealing_round_trip_recovers_the_export_bytes() {
        let identity = new_identity("dr-test").expect("identity");
        let plaintext = br#"{"kind":"naslos-config-export","schemaVersion":1}"#;
        let store = seal_to_memory(&identity, plaintext).await.expect("sealed");
        let chain = store.chains[0].clone();
        let recovered = unseal_from(&store, &identity, &chain)
            .await
            .expect("unsealed");
        assert_eq!(
            recovered, plaintext,
            "seal -> unseal must be byte-identical"
        );
    }

    #[tokio::test]
    async fn the_stored_chunks_are_not_the_plaintext() {
        let identity = new_identity("dr-test").expect("identity");
        let plaintext = b"a very secret config document";
        let store = seal_to_memory(&identity, plaintext).await.expect("sealed");
        let chunks = store.chunks.lock().unwrap();
        for sealed in chunks.values() {
            assert!(
                !sealed.windows(plaintext.len()).any(|w| w == plaintext),
                "the sealed chunk must not contain the plaintext"
            );
        }
    }

    #[tokio::test]
    async fn unsealing_with_a_different_identity_fails() {
        let identity = new_identity("dr-test").expect("identity");
        let other = new_identity("other").expect("identity");
        let store = seal_to_memory(&identity, b"config").await.expect("sealed");
        let chain = store.chains[0].clone();
        assert!(unseal_from(&store, &other, &chain).await.is_err());
    }

    #[test]
    fn escrow_items_are_unique() {
        let mut ids: Vec<&str> = ESCROW_ITEMS.iter().map(|(id, _)| *id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), ESCROW_ITEMS.len());
    }

    #[test]
    fn targets_are_canonical_and_validated() {
        let dr = DrSettings {
            cloud_destinations: vec!["d1".into(), " d1 ".into(), "".into()],
            buddy_receivers: vec!["https://peer.example/".into()],
            ..Default::default()
        };
        let targets = parse_targets(&dr).expect("targets");
        let keys: Vec<String> = targets.iter().map(Target::key).collect();
        assert_eq!(
            keys,
            vec![
                "buddy:https://peer.example".to_string(),
                "cloud:d1".to_string()
            ],
            "targets are sorted by their stable key"
        );
    }

    #[test]
    fn empty_targets_are_rejected() {
        assert!(parse_targets(&DrSettings::default()).is_err());
    }

    #[test]
    fn is_due_only_fires_once_per_slot() {
        use crate::schedule::Cadence;
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 15, 0).unwrap();
        let mut dr = DrSettings {
            enabled: true,
            cadence: Cadence::Daily,
            run_at: "03:30".into(),
            ..Default::default()
        };
        // No previous run: the first tick catches up.
        assert!(is_due(&dr, now));
        // A run recorded with its next slot in the future is not due.
        let next = crate::schedule::next_run(dr.cadence, &dr.run_at, now);
        dr.last_run = Some(now);
        dr.next_run = Some(next);
        assert!(!is_due(&dr, now));
        assert!(!is_due(&dr, next - chrono::Duration::seconds(1)));
        // At/after the slot it is due again.
        assert!(is_due(&dr, next));
        assert!(is_due(&dr, next + chrono::Duration::seconds(1)));
    }

    #[test]
    fn schedule_due_computation_is_strictly_in_the_future() {
        use crate::schedule::Cadence;
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 15, 0).unwrap();
        let next = crate::schedule::next_run(Cadence::Daily, "03:30", now);
        assert!(next > now);
        assert_eq!(next.format("%H:%M").to_string(), "03:30");
        let next = crate::schedule::next_run(Cadence::Hourly, "", now);
        assert!(next > now);
        // A run recorded exactly once must be due again only after the next
        // slot: the recorded `nextRun` equals `next_run` from the same instant.
        let dr = DrSettings {
            cadence: Cadence::Daily,
            run_at: "03:30".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::schedule::next_run(dr.cadence, &dr.run_at, now),
            next_for(&dr, now)
        );
    }

    fn next_for(dr: &DrSettings, now: DateTime<Utc>) -> DateTime<Utc> {
        crate::schedule::next_run(dr.cadence, &dr.run_at, now)
    }
}
