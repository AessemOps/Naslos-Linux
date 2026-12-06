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

/// If the node-settings write that records a run fails (a read-only or full
/// state volume), running every target again every tick would hammer the
/// remotes indefinitely. This process-wide backoff holds the earliest time a
/// scheduled run may retry after such a failure; it clears once a write lands.
/// It is deliberately in-memory: a restart after a persisted failure can retry.
static RECORD_BACKOFF_UNTIL: std::sync::OnceLock<std::sync::Mutex<Option<DateTime<Utc>>>> =
    std::sync::OnceLock::new();

fn record_backoff() -> &'static std::sync::Mutex<Option<DateTime<Utc>>> {
    RECORD_BACKOFF_UNTIL.get_or_init(|| std::sync::Mutex::new(None))
}

/// How long the scheduler waits after a failed state write before retrying.
const RECORD_BACKOFF: chrono::Duration = chrono::Duration::hours(1);

fn in_record_backoff(now: DateTime<Utc>) -> bool {
    match *record_backoff().lock().unwrap() {
        Some(until) => now < until,
        None => false,
    }
}

fn set_record_backoff(now: DateTime<Utc>) {
    let mut guard = record_backoff().lock().unwrap();
    if guard.is_none() {
        tracing::warn!(
            "the disaster-recovery run could not be persisted; backing off for {} minutes",
            RECORD_BACKOFF.num_minutes()
        );
    }
    *guard = Some(now + RECORD_BACKOFF);
}

fn clear_record_backoff() {
    *record_backoff().lock().unwrap() = None;
}

/// Serializes DR runs so two overlapping runs (a manual "Back up now" during a
/// scheduled tick) cannot race the per-destination sequence read-modify-write
/// and publish two chains at one sequence. `try_lock` makes an overlapping
/// manual request a clean 409 instead of queuing.
static RUN_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

fn run_lock() -> &'static tokio::sync::Mutex<()> {
    RUN_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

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
///
/// Only the schedule's own shape is always checked. Target existence is
/// required only when the schedule is enabled (FR-CFG-08 scopes it to
/// enabling), so a fresh node can save an empty disabled section and a section
/// whose cloud destination was deleted can still be disabled or cleared.
pub fn validate_settings(state: &AppState, dr: &DrSettings) -> Result<(), String> {
    crate::schedule::parse_run_at(dr.cadence, &dr.run_at)?;
    if dr.keep < 1 {
        return Err("keep must be at least 1".to_string());
    }
    if dr.keep > 100 {
        return Err("keep must be at most 100".to_string());
    }
    if dr.enabled {
        // An enabled schedule needs at least one target and every named cloud
        // destination to exist, so it cannot be saved in a state where every
        // run must fail (FR-CFG-08).
        let targets = parse_targets(dr)?;
        let cloud = state.cloud.as_ref();
        for target in &targets {
            if let Target::Cloud(id) = target {
                match cloud {
                    Some(cloud) if cloud.destinations.get(id).is_some() => {}
                    _ => return Err(format!("cloud destination {id} does not exist")),
                }
            }
        }
    } else {
        // Still reject a malformed URL so a typo cannot be saved silently.
        for url in &dr.buddy_receivers {
            let url = url.trim();
            if !url.is_empty() {
                crate::server::buddy_restore::normalize_receiver_url(url)?;
            }
        }
    }
    Ok(())
}

/// Soft problems with a saved DR section that must not block a save: a named
/// cloud destination that no longer exists, or an enabled schedule with a
/// dangling target. Returned to the UI as `dr.warnings`.
pub fn warnings(state: &AppState, dr: &DrSettings) -> Vec<String> {
    let mut out = Vec::new();
    let cloud = state.cloud.as_ref();
    for id in &dr.cloud_destinations {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        match cloud {
            Some(cloud) if cloud.destinations.get(id).is_some() => {}
            _ => out.push(format!(
                "cloud destination {id:?} no longer exists; the schedule cannot be enabled and, if it were, every run would fail until you remove or recreate the destination"
            )),
        }
    }
    out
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

/// Build the Buddy restore client for a receiver. The `sequence_dir` is set so
/// the anti-withholding check sees this node's last published sequence and
/// refuses a peer that hides its newest chains (the same wiring the regular
/// Buddy restore path uses).
fn restore_client(
    url: &str,
    identity: Arc<crate::buddy::keys::Identity>,
) -> crate::buddy::client::Client {
    let mut client = crate::buddy::client::Client::new(url, identity);
    client.sequence_dir = buddy_sequence_dir();
    client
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
            let client = restore_client(url, identity.clone());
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
            let anchor_dir = cloud.source_state_dir(id);
            cloud_push(
                &s3,
                identity,
                plaintext,
                keep,
                std::path::Path::new(&anchor_dir),
            )
            .await
        }
        Target::Buddy(url) => {
            let mut client = crate::buddy::client::Client::new(url, identity.clone());
            client.sequence_dir = buddy_sequence_dir();
            // No `state`: Buddy's client mints the chain itself and signs the
            // manifest with the same chain, so the sealed chain and the
            // published manifest always agree.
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

/// Seal and push the config export to one cloud destination. The `ChainState`
/// is minted first and threaded through `push_with`, so the DEK it wraps,
/// the lineage, the store's chain/sequence guard and the signed manifest are
/// all the same chain (the bug the memory-only round-trip test missed).
async fn cloud_push(
    s3: &Arc<S3Storage>,
    identity: &Arc<crate::buddy::keys::Identity>,
    plaintext: &[u8],
    keep: usize,
    anchor_dir: &std::path::Path,
) -> Result<(), String> {
    let chain_state = crate::buddy::client::ChainState::new(DR_SOURCE, DR_KIND)?;
    let chain = chain_state.chain.clone();
    let existing = store::list_links(s3, DR_SOURCE, identity).await?;
    let anchor_paths = AnchorPaths::new(anchor_dir, DR_SOURCE);
    let bucket_max = existing.iter().map(|link| link.sequence).max().unwrap_or(0);
    store::seed_sequence(&anchor_paths.anchor, bucket_max)?;
    let sequence = store::next_sequence(&anchor_paths.anchor)?;
    let chunk_store = CloudChunkStore::new(
        s3.clone(),
        identity.clone(),
        anchor_paths,
        chain.clone(),
        sequence,
        chain.clone(),
    );
    push_plaintext(identity, plaintext, &chunk_store, keep, Some(chain_state)).await?;
    store::prune_lineages(s3, identity, DR_SOURCE, &chain, keep).await?;
    Ok(())
}

async fn push_plaintext<S: crate::buddy::transfer::ChunkStore>(
    identity: &Arc<crate::buddy::keys::Identity>,
    plaintext: &[u8],
    store: &S,
    keep: usize,
    chain_state: Option<crate::buddy::client::ChainState>,
) -> Result<(), String> {
    let (_, error) = crate::buddy::transfer::push_with(
        store,
        identity,
        crate::buddy::client::PushOptions {
            source: DR_SOURCE,
            kind: DR_KIND,
            reader: &mut &plaintext[..],
            state: chain_state,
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
    let dr = state.node_settings.dr();
    // The scheduled tick is gated on the enable flag, the recorded slot and the
    // state-write backoff (so a failing settings write cannot cause a run to
    // every target, an audit and an alert every minute).
    if !dr.enabled || in_record_backoff(now) || !is_due(&dr, now) {
        return BTreeMap::new();
    }
    // A run already in flight: skip this tick; the next one retries.
    let Ok(_guard) = run_lock().try_lock() else {
        return BTreeMap::new();
    };
    run_once(state, now, &dr, false).await
}

/// Run every configured target once, regardless of the schedule slot. Used by
/// "Back up now"; it reports the real result and can retry a failed run. It
/// still requires DR to be enabled (otherwise there is nothing to run and the
/// route refuses with a clear message).
pub async fn run_manual(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
) -> Result<BTreeMap<String, String>, String> {
    let dr = state.node_settings.dr();
    if !dr.enabled {
        return Err("enable the schedule (or add a target) before running a backup".to_string());
    }
    // A run already in flight is refused rather than racing its sequence write.
    let Ok(_guard) = run_lock().try_lock() else {
        return Err(
            "a disaster-recovery backup is already running; wait for it to finish".to_string(),
        );
    };
    Ok(run_once(state, now, &dr, true).await)
}

/// The shared body of a run: seal + push every target and record the outcome.
/// The schedule gate is the caller's; the recorded `next_run` is computed from
/// the current cadence so a changed schedule takes effect immediately.
async fn run_once(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
    dr: &DrSettings,
    manual: bool,
) -> BTreeMap<String, String> {
    let mut outcomes = BTreeMap::new();
    let identity = match crate::buddy::keys::load_identity(&identity_path()) {
        Ok(identity) => Arc::new(identity),
        Err(e) => {
            outcomes.insert("identity".to_string(), format!("failed: {e}"));
            record_run(state, now, &outcomes, &e, manual).await;
            return outcomes;
        }
    };
    let plaintext = match export_bytes(state) {
        Ok(bytes) => bytes,
        Err(e) => {
            outcomes.insert("export".to_string(), format!("failed: {e}"));
            record_run(state, now, &outcomes, &e, manual).await;
            return outcomes;
        }
    };
    let targets = match parse_targets(dr) {
        Ok(targets) => targets,
        Err(e) => {
            outcomes.insert("targets".to_string(), format!("failed: {e}"));
            record_run(state, now, &outcomes, &e, manual).await;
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
    record_run(state, now, &outcomes, &error, manual).await;
    outcomes
}

/// Raise a one-off `backup_failure` alert for a failed run whose state could
/// not be persisted. Deduped by latching `config_backup` so a repeated failure
/// with a broken settings volume pages once, not every tick.
async fn alert_unrecordable_failure(
    state: &Arc<AppState>,
    error: &str,
    manual: bool,
) -> Result<(), String> {
    let previous = state.alert_policy.fired().config_backup;
    if previous.latched {
        return Ok(());
    }
    let next = crate::alert_policy::ConfigBackupFired {
        last_run: previous.last_run,
        failures: previous.failures.saturating_add(1),
        latched: true,
    };
    state.alert_policy.set_config_backup(next)?;
    let notif = crate::notifications::Notification {
        title: if manual {
            "Manual config backup failed"
        } else {
            "Scheduled config backup failed"
        }
        .to_string(),
        message: if error.is_empty() {
            "A disaster-recovery config backup failed and its result could not be saved".to_string()
        } else {
            format!(
                "Disaster-recovery config backup failed and its result could not be saved: {error}"
            )
        },
        severity: crate::notifications::SEVERITY_ERROR.to_string(),
        tags: vec!["floppy_disk".to_string()],
    };
    crate::webhook::deliver_logged(
        &state.notifications,
        &state.webhook,
        &state.smtp,
        &state.syslog,
        crate::notifications::EVENT_BACKUP_FAILURE,
        &notif,
    )
    .await;
    Ok(())
}

/// Record a run. Returns whether the run state was persisted so the scheduler
/// can back off when the settings write fails.
async fn record_run(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
    outcomes: &BTreeMap<String, String>,
    error: &str,
    manual: bool,
) -> bool {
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
    let recorded = match state
        .node_settings
        .record_dr_run(now, status_map, error, manual)
    {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("could not record the disaster-recovery run: {e}");
            false
        }
    };
    let action = if manual {
        "manual_config_backup"
    } else {
        "scheduled_config_backup"
    };
    let pending = crate::audit::Pending::system(
        "dr",
        action,
        Some(DR_SOURCE.to_string()),
        serde_json::json!({
            "ok": !failed,
            "targets": outcomes,
            "error": error,
            "manual": manual,
        }),
    );
    let status = if failed { 500 } else { 200 };
    let audit = state.audit.clone();
    tokio::spawn(async move {
        if let Err(e) = audit.record_once_async(&pending, status).await {
            tracing::warn!("could not audit the scheduled config backup: {e}");
        }
    });
    // A failed persist starts the scheduler backoff (if a write fails again,
    // keep the existing window); a successful one clears it.
    if recorded {
        clear_record_backoff();
    } else {
        set_record_backoff(now);
        // The run state did not persist, so `health_watch::evaluate_config_backup`
        // dedupes on the unchanged `last_run` and will never alert. A failed run
        // that cannot be recorded must not be silent: raise one direct alert via
        // the alert-policy latch so it is reported exactly once.
        if failed {
            if let Err(e) = alert_unrecordable_failure(state, error, manual).await {
                tracing::warn!("could not raise the unrecordable-failure alert: {e}");
            }
        }
    }
    // Alerting is owned by `health_watch::evaluate_config_backup`, which reads
    // the recorded run and applies the consecutive-failure hysteresis. Sending
    // `backup_failure` here would page on the first failure and duplicate the
    // latched alert on the second (FR-CFG-08).
    recorded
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

    /// The cloud path in-process: real `CloudChunkStore` + `list_links` +
    /// `CloudChunkSource` over an in-memory object store. This is the path the
    /// memory-only round-trip test missed: the store's chain guard must match
    /// the chain `push_with` seals under, or `publish_manifest` rejects.
    #[tokio::test]
    async fn a_cloud_push_publishes_lists_fetches_unseals_and_imports() {
        use object_store::memory::InMemory;
        use std::sync::Arc;

        let identity = Arc::new(new_identity("dr-cloud").expect("identity"));
        let s3 = Arc::new(crate::cloud::s3::S3Storage::from_store(
            Arc::new(InMemory::new()),
            "backups",
            false,
        ));
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::state::AppState::for_test("test-secret"));
        let plaintext = export_bytes(&state).expect("export");

        cloud_push(&s3, &identity, &plaintext, 1, dir.path())
            .await
            .expect("cloud push must publish its manifest");

        // The manifest is listed and verifies with the same identity.
        let links = store::list_links(&s3, DR_SOURCE, &identity)
            .await
            .expect("list");
        assert_eq!(links.len(), 1, "one config backup after one run");
        let chain = links[0].chain.clone();

        // Fetch + unseal via the same cloud reader a real restore uses (the
        // manifest is signed in the cloud domain, so the cloud verify policy
        // applies, exactly like `fetch_remote`).
        let recovered = unseal_cloud(&s3, &links, &identity, &chain)
            .await
            .expect("unseal");
        assert_eq!(
            recovered, plaintext,
            "seal -> unseal must be byte-identical"
        );

        // Feed the unsealed document into the import dry-run and expect a plan.
        let query = crate::server::config_import::ImportQuery {
            apply: None,
            confirm: String::new(),
        };
        let response = crate::server::config_import::import_bytes(&state, &query, &recovered).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn a_second_cloud_push_is_a_new_sequence_and_both_list() {
        use object_store::memory::InMemory;
        use std::sync::Arc;

        let identity = Arc::new(new_identity("dr-cloud").expect("identity"));
        let s3 = Arc::new(crate::cloud::s3::S3Storage::from_store(
            Arc::new(InMemory::new()),
            "",
            false,
        ));
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::state::AppState::for_test("test-secret"));
        let plaintext = export_bytes(&state).expect("export");
        cloud_push(&s3, &identity, &plaintext, 2, dir.path())
            .await
            .expect("first push");
        cloud_push(&s3, &identity, &plaintext, 2, dir.path())
            .await
            .expect("second push");
        let links = store::list_links(&s3, DR_SOURCE, &identity)
            .await
            .expect("list");
        assert_eq!(links.len(), 2, "two runs create two sequences");
        assert_ne!(links[0].sequence, links[1].sequence);
    }

    #[test]
    fn a_disabled_section_accepts_no_targets_and_a_dangling_destination() {
        let state = crate::state::AppState::for_test("test-secret");
        // Disabled with no targets is valid (a fresh node can save it).
        let dr = DrSettings {
            enabled: false,
            ..Default::default()
        };
        assert!(validate_settings(&state, &dr).is_ok());
        // Disabled with a dangling cloud destination is valid; the destination
        // is surfaced as a warning, not a blocker, so it can be removed.
        let dr = DrSettings {
            enabled: false,
            cloud_destinations: vec!["gone".into()],
            ..Default::default()
        };
        assert!(validate_settings(&state, &dr).is_ok());
        assert!(!warnings(&state, &dr).is_empty());
        // Enabled with no targets is rejected.
        let dr = DrSettings {
            enabled: true,
            ..Default::default()
        };
        assert!(validate_settings(&state, &dr).is_err());

        // Enabled with a dangling cloud destination is rejected (round 2 item 1):
        // the schedule must not be savable in a state where every run fails.
        let dr = DrSettings {
            enabled: true,
            cloud_destinations: vec!["gone".into()],
            ..Default::default()
        };
        let err =
            validate_settings(&state, &dr).expect_err("a dangling destination must be refused");
        assert!(err.contains("gone"), "{err}");
    }

    #[test]
    fn the_restore_client_uses_the_shared_sequence_dir_so_withholding_is_caught() {
        // The fix wires `buddy_sequence_dir()` onto the restore client so
        // `last_published_sequence` is non-zero and the anti-withholding check
        // runs. Prove the helper produces a stable directory and that the
        // client picks it up (a client with no sequence_dir always reports 0).
        use crate::buddy::transfer::SequenceAnchor;
        let dir = buddy_sequence_dir();
        assert!(!dir.is_empty());
        let identity = Arc::new(new_identity("dr-seq").expect("identity"));

        let mut without =
            crate::buddy::client::Client::new("https://peer.example", identity.clone());
        without.sequence_dir = String::new();
        assert_eq!(without.last_published_sequence(DR_SOURCE).unwrap(), 0);

        // Exercise the real production helper `fetch_remote` uses. If
        // `restore_client` stops setting `sequence_dir`, this fails.
        let with = restore_client("https://peer.example", identity);
        assert!(
            !with.sequence_dir.is_empty(),
            "the restore client must set sequence_dir for the withholding check"
        );
        // Point it at a writable dir to round-trip the anchor, then prove a
        // receiver serving an older sequence is refused.
        let tmp = tempfile::tempdir().unwrap();
        let mut with = with;
        with.sequence_dir = tmp.path().display().to_string();
        with.record_published_sequence(DR_SOURCE, 7).unwrap();
        assert_eq!(with.last_published_sequence(DR_SOURCE).unwrap(), 7);
        let sequence = vec![crate::buddy::client::ChainSummary {
            chain: "a".to_string(),
            kind: DR_KIND.to_string(),
            created_at: None,
            from_snapshot: String::new(),
            to_snapshot: "config".to_string(),
            from_guid: String::new(),
            to_guid: "g1".to_string(),
            chunks: 1,
            sequence: 3,
        }];
        assert!(
            crate::buddy::client::validate_restore_sequence(DR_SOURCE, &sequence, 7).is_err(),
            "a receiver hiding newer chains must be refused"
        );
        // `buddy_sequence_dir()` names the same directory the restore path uses.
        assert!(dir.ends_with("buddy-sequences"), "{dir}");
    }

    #[tokio::test]
    async fn only_one_run_may_hold_the_lock() {
        // The run lock serializes scheduled ticks and manual runs so a second
        // entry is refused (manual -> 409, scheduled -> skipped) rather than
        // racing the per-destination sequence write.
        let guard = run_lock()
            .try_lock()
            .expect("the first run acquires the lock");
        assert!(
            run_lock().try_lock().is_err(),
            "a second concurrent run must be refused while one is in flight"
        );
        drop(guard);
        assert!(run_lock().try_lock().is_ok(), "the lock is released");
    }

    #[test]
    fn a_failed_record_backs_off_and_a_success_clears_it() {
        use chrono::TimeZone;
        // Reset any prior state from another test in this process.
        clear_record_backoff();
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
        assert!(!in_record_backoff(now));
        set_record_backoff(now);
        assert!(
            in_record_backoff(now),
            "immediately after a failure it waits"
        );
        assert!(in_record_backoff(now + chrono::Duration::minutes(30)));
        assert!(!in_record_backoff(now + RECORD_BACKOFF));
        clear_record_backoff();
        assert!(!in_record_backoff(now));
    }

    #[tokio::test]
    async fn an_unrecordable_failure_alerts_once() {
        let state = Arc::new(crate::state::AppState::for_test("test-secret"));
        assert!(!state.alert_policy.fired().config_backup.latched);
        alert_unrecordable_failure(&state, "volume full", false)
            .await
            .expect("first alert");
        assert!(
            state.alert_policy.fired().config_backup.latched,
            "a failed, unrecordable run latches and alerts"
        );
        // A second call is a no-op (deduped), so a broken settings volume does
        // not page on every tick.
        alert_unrecordable_failure(&state, "volume full", false)
            .await
            .expect("second alert is a no-op");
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
    fn a_changed_schedule_is_due_again_immediately() {
        use crate::schedule::Cadence;
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 15, 0).unwrap();
        // Weekly scheduled far out, but no next_run recorded yet.
        let mut dr = DrSettings {
            enabled: true,
            cadence: Cadence::Weekly,
            run_at: "Mon 02:30".into(),
            last_run: Some(now - chrono::Duration::days(1)),
            next_run: None,
            ..Default::default()
        };
        // Persisted run without a slot recomputes from the last run.
        assert!(is_due(&dr, now));
        // A specific future slot defers it.
        dr.next_run = Some(now + chrono::Duration::days(6));
        assert!(!is_due(&dr, now));
        // Changing the schedule (update_dr clears next_run) makes it due at the
        // next slot rather than waiting for the stale week-away slot.
        dr.cadence = Cadence::Hourly;
        dr.run_at = String::new();
        dr.next_run = None;
        assert!(is_due(&dr, now));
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
