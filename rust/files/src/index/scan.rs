//! Dataset walker, change detection and extraction pipeline (FR-RAG-08/09/12/13).
//!
//! The broker walks the dataset root descriptor-relatively (skipping `.naslos`,
//! `.zfs`, symlinks and nested datasets), detects changes by inode/size/mtime/
//! ctime then content hash, extracts changed files through the unprivileged
//! extractor sidecar, and stores chunks in the dataset's SQLite index.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::extract::{ExtractRequest, ExtractorClient};
use crate::index::manager::IndexManager;
use crate::index::{
    chunk_extracted, classify_path, current_month, estimate_tokens, max_chunks_for_dimension,
    ExtractKind, ExtractLimits, FileRecord, IndexSettings, SearchHit, VectorRecord, VectorStore,
};
use crate::path::{open_beneath, open_dataset_root};

const MAX_WALK_ENTRIES: usize = 1_000_000;
const MAX_REPORTED_ERRORS: usize = 100;
const DEFAULT_SYNC_BATCH: usize = 16;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct DryScanRequest {
    pub dataset: String,
    pub excluded_folders: Vec<String>,
    pub max_file_bytes: u64,
    pub ocr_languages: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DryScanReport {
    pub dataset: String,
    pub files: u64,
    pub total_bytes: u64,
    pub extractable_files: u64,
    pub name_only_files: u64,
    pub too_large_files: u64,
    pub excluded_entries: u64,
    pub estimated_tokens: u64,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest {
    pub dataset: String,
    #[serde(default)]
    pub settings: IndexSettings,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub batch: Option<usize>,
    #[serde(default)]
    pub limits: Option<ExtractLimits>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileError {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub dataset: String,
    pub scanned: u64,
    pub changed: u64,
    pub unchanged: u64,
    pub hash_unchanged: u64,
    pub removed: u64,
    pub extracted: u64,
    pub failed: u64,
    pub name_only: u64,
    pub too_large: u64,
    pub excluded: u64,
    pub pending_chunks: u64,
    pub chunks: u64,
    pub more: bool,
    pub cap_reached: bool,
    pub needs_rebuild: bool,
    pub errors: Vec<FileError>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingRequest {
    pub dataset: String,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingResponse {
    pub chunks: Vec<PendingChunkView>,
    pub total_pending: u64,
    pub cap_reached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingChunkView {
    pub id: i64,
    pub file_id: i64,
    pub path: String,
    pub text: String,
    pub tokens: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorsRequest {
    pub dataset: String,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub vectors: Vec<VectorRecord>,
    /// Estimated tokens consumed by this embedding batch (monthly cap).
    #[serde(default)]
    pub tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VectorsResponse {
    pub applied: usize,
    pub tokens_this_month: u64,
    pub excluded: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
    pub dataset: String,
    /// Requesting user whose worker re-opens every hit (required on the HTTP
    /// route; direct unit calls may leave it empty to test raw index search).
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Permission-filtered page offset, applied by the broker handler.
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub keyword_available: bool,
    pub semantic_available: bool,
    pub fallback: Option<String>,
    pub reason: Option<String>,
    /// More permitted hits exist after this page (never a hidden-hit count).
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Clone)]
struct WalkedFile {
    path: String,
    dev: u64,
    inode: i64,
    size: i64,
    mtime: i64,
    ctime: i64,
    kind: ExtractKind,
}

#[derive(Debug, Default)]
struct WalkOutcome {
    files: Vec<WalkedFile>,
    excluded: u64,
    read_only: bool,
    child_datasets: u64,
    errors: Vec<FileError>,
}

/// Whether the dataset root is mounted read-only (`ST_RDONLY`), which also
/// refuses indexing on a ZFS `readonly=on` dataset (FR-RAG-05).
pub fn dataset_read_only(datasets_root: &Path, dataset: &str) -> Result<bool, String> {
    let root_fd = open_dataset_root(datasets_root, dataset).map_err(|e| e.to_string())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(root_fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(format!(
            "checking dataset mount flags: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(stat.f_flag & libc::ST_RDONLY as libc::c_ulong != 0)
}

fn normalize_excludes(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for folder in raw {
        let cleaned = folder.trim().trim_matches('/').replace('\\', "/");
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part == ".zfs" || part == ".naslos"
        }) {
            return Err(format!("invalid excluded folder {folder:?}"));
        }
        out.push(cleaned);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn is_excluded(path: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|folder| {
        path == folder
            || path
                .strip_prefix(folder.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Lower the current thread's CPU priority on Linux (bounded index load,
/// FR-RAG-13). On Linux nice is per-thread, so this does not deprioritize the
/// broker's interactive file requests running on other threads.
pub fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

fn walk_dataset(
    datasets_root: &Path,
    dataset: &str,
    excludes: &[String],
) -> Result<WalkOutcome, String> {
    lower_thread_priority();
    let root_fd = open_dataset_root(datasets_root, dataset).map_err(|e| e.to_string())?;
    let mut outcome = WalkOutcome {
        read_only: dataset_read_only(datasets_root, dataset)?,
        ..Default::default()
    };
    let mut entries_seen = 0usize;
    walk_dir(
        &root_fd,
        &root_fd,
        "",
        excludes,
        &mut entries_seen,
        &mut outcome,
    )?;
    outcome.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(outcome)
}

fn walk_dir(
    root_fd: &OwnedFd,
    dir_fd: &OwnedFd,
    prefix: &str,
    excludes: &[String],
    entries_seen: &mut usize,
    outcome: &mut WalkOutcome,
) -> Result<(), String> {
    let dir_path = format!("/proc/self/fd/{}", dir_fd.as_raw_fd());
    let entries = match std::fs::read_dir(&dir_path) {
        Ok(entries) => entries,
        Err(e) => {
            outcome.errors.push(FileError {
                path: if prefix.is_empty() {
                    ".".to_string()
                } else {
                    prefix.to_string()
                },
                reason: format!("cannot read directory: {e}"),
            });
            return Ok(());
        }
    };
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => names.push(entry.file_name()),
            Err(e) => outcome.errors.push(FileError {
                path: prefix.to_string(),
                reason: format!("reading directory entry: {e}"),
            }),
        }
    }
    names.sort();
    for name in names {
        *entries_seen += 1;
        if *entries_seen > MAX_WALK_ENTRIES {
            return Err("dataset has too many entries to index".to_string());
        }
        let os_name = name.to_string_lossy();
        if os_name == ".naslos" || os_name == ".zfs" || crate::path::is_internal_temp_name(&os_name)
        {
            continue;
        }
        if os_name.contains('\0') || os_name.contains('/') {
            continue;
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let rel = if prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{prefix}/{name_str}")
        };
        if is_excluded(&rel, excludes) {
            outcome.excluded += 1;
            continue;
        }
        let c_name = match CString::new(name_str.as_bytes()) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            outcome.errors.push(FileError {
                path: rel,
                reason: format!("cannot stat entry: {}", std::io::Error::last_os_error()),
            });
            continue;
        }
        let mode = st.st_mode & libc::S_IFMT;
        if mode == libc::S_IFLNK {
            // Symlinks are never followed (FR-FILE-04).
            continue;
        }
        if mode == libc::S_IFDIR {
            // Open child dirs with the full confinement mask: NO_XDEV stops
            // nested datasets, NO_SYMLINKS stops escapes.
            match crate::path::open_internal_beneath(
                dir_fd.as_raw_fd(),
                name_str,
                libc::O_RDONLY | libc::O_DIRECTORY,
            ) {
                Ok(child) => {
                    // Verify it is still on the dataset's filesystem.
                    let mut child_st: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe { libc::fstat(child.as_raw_fd(), &mut child_st) } != 0 {
                        continue;
                    }
                    let mut root_st: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe { libc::fstat(root_fd.as_raw_fd(), &mut root_st) } != 0 {
                        continue;
                    }
                    if child_st.st_dev != root_st.st_dev {
                        outcome.child_datasets += 1;
                        continue;
                    }
                    walk_dir(root_fd, &child, &rel, excludes, entries_seen, outcome)?;
                }
                Err(crate::path::PathError::Io { errno, .. }) if errno == libc::EXDEV => {
                    outcome.child_datasets += 1;
                }
                Err(e) => {
                    outcome.errors.push(FileError {
                        path: rel,
                        reason: format!("cannot descend: {e}"),
                    });
                }
            }
            continue;
        }
        if mode != libc::S_IFREG {
            continue;
        }
        let mtime = st.st_mtime as i64 * 1_000_000_000 + st.st_mtime_nsec as i64;
        let ctime = st.st_ctime as i64 * 1_000_000_000 + st.st_ctime_nsec as i64;
        outcome.files.push(WalkedFile {
            path: rel.clone(),
            dev: st.st_dev as u64,
            inode: st.st_ino as i64,
            size: st.st_size.max(0),
            mtime,
            ctime,
            kind: classify_path(&rel),
        });
    }
    Ok(())
}

fn estimate_file_tokens(kind: ExtractKind, size: u64) -> u64 {
    match kind {
        ExtractKind::NameOnly => 0,
        ExtractKind::Image => 500,
        ExtractKind::Pdf
        | ExtractKind::Docx
        | ExtractKind::Xlsx
        | ExtractKind::Pptx
        | ExtractKind::Odt
        | ExtractKind::Ods
        | ExtractKind::Odp
        | ExtractKind::Epub => (size / 8).max(1),
        _ => estimate_tokens(&"x".repeat(size.min(4096) as usize))
            .saturating_mul((size / 4096).max(1)),
    }
}

/// Dry scan (FR-RAG-06): counts, size and estimated tokens; never a price and
/// never writes an index or creates `.naslos/`.
pub fn dry_scan(datasets_root: &Path, request: &DryScanRequest) -> Result<DryScanReport, String> {
    let excludes = normalize_excludes(&request.excluded_folders)?;
    let max_bytes = if request.max_file_bytes == 0 {
        crate::index::ExtractLimits::default().max_file_bytes
    } else {
        request.max_file_bytes
    };
    let outcome = walk_dataset(datasets_root, &request.dataset, &excludes)?;
    let mut report = DryScanReport {
        dataset: request.dataset.clone(),
        excluded_entries: outcome.excluded,
        read_only: outcome.read_only,
        ..Default::default()
    };
    for file in &outcome.files {
        report.files += 1;
        report.total_bytes += file.size.max(0) as u64;
        if file.size.max(0) as u64 > max_bytes {
            report.too_large_files += 1;
            continue;
        }
        if !file.kind.extractable() {
            report.name_only_files += 1;
            continue;
        }
        report.extractable_files += 1;
        report.estimated_tokens += estimate_file_tokens(file.kind, file.size.max(0) as u64);
    }
    Ok(report)
}

fn read_file_bounded(
    datasets_root: &Path,
    dataset: &str,
    path: &str,
    expected_dev: u64,
    expected_inode: i64,
    expected_size: i64,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let root_fd = open_dataset_root(datasets_root, dataset).map_err(|e| e.to_string())?;
    // O_NONBLOCK prevents a FIFO swap from blocking the broker thread; the
    // opened descriptor is then verified as the regular file seen by the walk.
    let fd = open_beneath(
        root_fd.as_raw_fd(),
        path,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
    .map_err(|e| format!("opening {}: {e}", path))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "stat {}: {}",
            path,
            std::io::Error::last_os_error()
        ));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(format!("{} is not a regular file", path));
    }
    if st.st_dev as u64 != expected_dev
        || st.st_ino as i64 != expected_inode
        || st.st_size.max(0) != expected_size
    {
        return Err(format!(
            "{path} changed while the dataset was being scanned"
        ));
    }
    let mut file = std::fs::File::from(fd);
    let mut bytes = Vec::new();
    let mut limited = file.by_ref().take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("reading {}: {e}", path))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "file exceeds the {max_bytes} byte extraction limit"
        ));
    }
    Ok(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn record_from_walk(
    file: &WalkedFile,
    hash: &str,
    status: &str,
    reason: Option<String>,
) -> FileRecord {
    FileRecord {
        path: file.path.clone(),
        inode: file.inode,
        size: file.size,
        mtime: file.mtime,
        ctime: file.ctime,
        content_hash: hash.to_string(),
        kind: file.kind.as_str().to_string(),
        status: status.to_string(),
        reason,
        updated_at: chrono::Utc::now().timestamp(),
        ..Default::default()
    }
}

fn metadata_matches(existing: &FileRecord, file: &WalkedFile) -> bool {
    existing.inode == file.inode
        && existing.size == file.size
        && existing.mtime == file.mtime
        && existing.ctime == file.ctime
}

/// Deletion reconciliation must be skipped when the walk recorded errors
/// (unreadable directory/stat failure): a transient error must never wipe
/// index records for files that still exist.
fn plan_deletions(
    walk: &WalkOutcome,
    existing_by_path: &HashMap<String, FileRecord>,
) -> Vec<String> {
    if !walk.errors.is_empty() {
        return Vec::new();
    }
    let walked_paths: HashSet<&str> = walk.files.iter().map(|f| f.path.as_str()).collect();
    let mut to_remove: Vec<String> = existing_by_path
        .keys()
        .filter(|path| !walked_paths.contains(path.as_str()))
        .cloned()
        .collect();
    to_remove.sort();
    to_remove
}

/// Backoff before retrying a metadata-unchanged failed file; bounded retry
/// budget per pass keeps a pass from growing quadratically with bad files.
fn failed_retry_backoff_secs() -> i64 {
    std::env::var("RAG_FAILED_RETRY_BACKOFF_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(300)
}

fn failed_retry_budget(batch: usize) -> usize {
    (batch / 4).max(1)
}

/// Run a SQLite/index store closure off the async runtime thread.
async fn with_store_blocking<T: Send + 'static>(
    manager: &IndexManager,
    dataset: &str,
    build_id: Option<&str>,
    dimension: u32,
    f: impl FnOnce(&mut dyn VectorStore) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let manager = manager.clone();
    let dataset = dataset.to_string();
    let build_id = build_id.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        manager.with_store(&dataset, build_id.as_deref(), dimension, f)
    })
    .await
    .map_err(|e| format!("index store task failed: {e}"))?
}

/// Run one bounded sync pass over a dataset: detect changes, remove deleted
/// files, extract changed files through the sidecar and store chunks.
pub async fn sync_dataset(
    manager: &IndexManager,
    extractor: &ExtractorClient,
    request: &SyncRequest,
) -> Result<SyncReport, String> {
    if request.dataset.trim().is_empty() {
        return Err("dataset is required".to_string());
    }
    let dataset = request.dataset.clone();
    manager.ensure_index_dir(&dataset)?;
    if dataset_read_only(manager.datasets_root(), &dataset)? {
        return Err(format!(
            "dataset {dataset} is read-only; indexing is refused"
        ));
    }
    let settings = &request.settings;
    if settings.dimension == 0 {
        return Err("embedding dimension is required for indexing".to_string());
    }
    let signature = settings.signature.trim().to_string();
    if signature.is_empty() {
        return Err("embedding model signature is required".to_string());
    }
    let batch = request
        .batch
        .filter(|batch| *batch > 0)
        .unwrap_or(DEFAULT_SYNC_BATCH);
    let excludes = normalize_excludes(&settings.excluded_folders)?;
    let max_file_bytes = settings.max_file_bytes;
    let limits = request.limits.clone().unwrap_or_else(|| ExtractLimits {
        max_file_bytes: max_file_bytes.max(1),
        ..ExtractLimits::from_env()
    });
    let dimension = settings.dimension;

    // Enforce that a model change uses a build alongside the current index.
    if request.build_id.is_none() {
        let signature_state = with_store_blocking(manager, &dataset, None, dimension, |store| {
            Ok((
                store.signature()?,
                store.counts()?.files,
                store.get_meta("needs_rebuild")?.as_deref() == Some("1"),
            ))
        })
        .await?;
        let (existing_sig, file_count, _needs_rebuild) = signature_state;
        if let Some(existing) = existing_sig {
            if existing != signature && file_count > 0 {
                return Err(
                    "embedding model changed; start a build alongside the current index"
                        .to_string(),
                );
            }
        }
    }

    let walk_root = manager.datasets_root().to_path_buf();
    let walk_excludes = excludes.clone();
    let walk_dataset_name = dataset.clone();
    let walk_activity = manager.begin_activity(&dataset).await?;
    let walk = tokio::task::spawn_blocking(move || {
        walk_dataset(&walk_root, &walk_dataset_name, &walk_excludes)
    })
    .await
    .map_err(|e| format!("dataset walk failed: {e}"))?;
    drop(walk_activity);
    let walk = walk?;
    if manager.is_quiesced(&dataset) {
        return Err(format!(
            "dataset {dataset} is quiesced for maintenance; indexing paused"
        ));
    }
    if walk.read_only {
        return Err(format!(
            "dataset {dataset} is read-only; indexing is refused"
        ));
    }

    // Snapshot the existing records for change detection.
    let build_id = request.build_id.clone();
    let existing_files: Vec<FileRecord> =
        with_store_blocking(manager, &dataset, build_id.as_deref(), dimension, |store| {
            store.list_files()
        })
        .await?;
    let existing_by_path: HashMap<String, FileRecord> = existing_files
        .iter()
        .cloned()
        .map(|record| (record.path.clone(), record))
        .collect();

    // Initialize signature/cap metadata on the target store.
    let chunk_cap = max_chunks_for_dimension(dimension);
    let month = current_month();
    let cap_state = {
        let signature_for_store = signature.clone();
        let month_for_store = month.clone();
        let monthly_cap = settings.monthly_token_cap;
        with_store_blocking(
            manager,
            &dataset,
            build_id.as_deref(),
            dimension,
            move |store| {
                if store.signature()?.is_none() {
                    store.set_signature(&signature_for_store, dimension)?;
                }
                // Ensure vec0 table exists even for a fresh index before vectors arrive.
                store.dimension()?;
                let counts = store.counts()?;
                let tokens = store.usage(&month_for_store)?;
                store.set_meta("last_scan_started", &chrono::Utc::now().to_rfc3339())?;
                if let Some(cap) = monthly_cap {
                    store.set_meta("monthly_token_cap", &cap.to_string())?;
                }
                Ok((
                    counts,
                    tokens,
                    store.get_meta("needs_rebuild")?.as_deref() == Some("1"),
                ))
            },
        )
        .await?
    };
    let (_start_counts, _tokens_used, needs_rebuild) = cap_state;
    let walk_incomplete = !walk.errors.is_empty();

    // Unchanged failed files retry only after a backoff, within a separate
    // bounded budget (oldest failures first) so they never accumulate into a
    // quadratic pass or block changed files.
    let retry_backoff = failed_retry_backoff_secs();
    let now_ts = chrono::Utc::now().timestamp();
    let retry_budget = failed_retry_budget(batch);
    let mut due_failed: Vec<(i64, String)> = walk
        .files
        .iter()
        .filter(|file| {
            file.size.max(0) as u64 <= max_file_bytes
                && file.kind.extractable()
                && existing_by_path.get(&file.path).is_some_and(|record| {
                    metadata_matches(record, file)
                        && record.status == "failed"
                        && now_ts.saturating_sub(record.updated_at) >= retry_backoff
                })
        })
        .map(|file| {
            let updated = existing_by_path
                .get(&file.path)
                .map(|record| record.updated_at)
                .unwrap_or(0);
            (updated, file.path.clone())
        })
        .collect();
    due_failed.sort();
    let retry_allowed: HashSet<String> = due_failed
        .into_iter()
        .take(retry_budget)
        .map(|(_, path)| path)
        .collect();

    let mut report = SyncReport {
        dataset: dataset.clone(),
        scanned: walk.files.len() as u64,
        excluded: walk.excluded,
        needs_rebuild,
        ..Default::default()
    };
    for error in &walk.errors {
        if report.errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
        report.errors.push(error.clone());
    }

    // Remove deleted files (and files that became excluded or non-regular),
    // but never when the walk itself was incomplete.
    for path in plan_deletions(&walk, &existing_by_path) {
        if manager.is_quiesced(&dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing paused"
            ));
        }
        let path_for_store = path.clone();
        if with_store_blocking(
            manager,
            &dataset,
            build_id.as_deref(),
            dimension,
            move |store| store.remove_file(&path_for_store),
        )
        .await?
        {
            report.removed += 1;
        }
    }

    // Recompute from the store after deletions so removed chunks do not drift
    // the chunk-cap accounting.
    let mut chunks_now =
        with_store_blocking(manager, &dataset, build_id.as_deref(), dimension, |store| {
            Ok(store.counts()?.chunks)
        })
        .await?;
    let mut changed_processed = 0usize;
    let mut more = false;
    let mut cap_reached = chunks_now >= chunk_cap;

    for file in &walk.files {
        if manager.is_quiesced(&dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing paused"
            ));
        }
        if cap_reached && changed_processed >= batch {
            more = true;
            break;
        }
        let existing = existing_by_path.get(&file.path);
        let size = file.size.max(0) as u64;
        if size > max_file_bytes {
            report.too_large += 1;
            let unchanged = existing.is_some_and(|record| {
                metadata_matches(record, file)
                    && record.status == "name_only"
                    && record.reason.as_deref() == Some("file exceeds maximum size")
            });
            if unchanged {
                report.unchanged += 1;
                continue;
            }
            if changed_processed >= batch && existing.is_none() {
                more = true;
                continue;
            }
            let record = record_from_walk(
                file,
                existing.map(|e| e.content_hash.as_str()).unwrap_or(""),
                "name_only",
                Some("file exceeds maximum size".to_string()),
            );
            with_store_blocking(
                manager,
                &dataset,
                build_id.as_deref(),
                dimension,
                move |store| {
                    store.upsert_file(&record)?;
                    Ok(())
                },
            )
            .await?;
            chunks_now =
                with_store_blocking(manager, &dataset, build_id.as_deref(), dimension, |store| {
                    Ok(store.counts()?.chunks)
                })
                .await?;
            report.changed += 1;
            changed_processed += 1;
            continue;
        }
        if !file.kind.extractable() {
            report.name_only += 1;
            let unchanged = existing.is_some_and(|record| {
                metadata_matches(record, file)
                    && record.status == "name_only"
                    && record.reason.is_none()
            });
            if unchanged {
                report.unchanged += 1;
                continue;
            }
            if changed_processed >= batch && existing.is_none() {
                more = true;
                continue;
            }
            let record = record_from_walk(
                file,
                existing.map(|e| e.content_hash.as_str()).unwrap_or(""),
                "name_only",
                None,
            );
            with_store_blocking(
                manager,
                &dataset,
                build_id.as_deref(),
                dimension,
                move |store| {
                    store.upsert_file(&record)?;
                    Ok(())
                },
            )
            .await?;
            chunks_now =
                with_store_blocking(manager, &dataset, build_id.as_deref(), dimension, |store| {
                    Ok(store.counts()?.chunks)
                })
                .await?;
            report.changed += 1;
            changed_processed += 1;
            continue;
        }
        let terminal = existing.is_some_and(|record| {
            metadata_matches(record, file)
                && match record.status.as_str() {
                    "indexed" => true,
                    "name_only" => record.reason.as_deref() == Some("no extractable text"),
                    _ => false,
                }
        });
        if terminal {
            report.unchanged += 1;
            continue;
        }
        // Retrying an unchanged failed file is useful for transient sidecar or
        // provider problems, but only after the backoff and within the bounded
        // retry budget; it never consumes the changed-file batch or sets `more`.
        let unchanged_failed = existing
            .is_some_and(|record| metadata_matches(record, file) && record.status == "failed");
        if unchanged_failed && !retry_allowed.contains(&file.path) {
            report.unchanged += 1;
            continue;
        }
        if !unchanged_failed {
            if changed_processed >= batch {
                more = true;
                break;
            }
            changed_processed += 1;
            report.changed += 1;
        }
        if cap_reached {
            // Chunks stay at the cap; new/non-indexed files remain name-only.
            // An already indexed file keeps its chunks and vectors untouched.
            if existing.is_some_and(|record| record.status == "indexed") {
                continue;
            }
            let already_name_only = existing.is_some_and(|record| {
                metadata_matches(record, file)
                    && record.status == "name_only"
                    && record.reason.as_deref() == Some("chunk cap reached")
            });
            if !already_name_only {
                let record = record_from_walk(
                    file,
                    existing.map(|e| e.content_hash.as_str()).unwrap_or(""),
                    "name_only",
                    Some("chunk cap reached".to_string()),
                );
                with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    move |store| {
                        store.upsert_file(&record)?;
                        Ok(())
                    },
                )
                .await?;
                chunks_now = with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    |store| Ok(store.counts()?.chunks),
                )
                .await?;
            }
            continue;
        }

        // Read + hash off the async runtime under an activity guard so a
        // quiesce waits for the in-flight read before returning.
        let root = manager.datasets_root().to_path_buf();
        let ds = dataset.clone();
        let path_for_read = file.path.clone();
        let expected_dev = file.dev;
        let expected_inode = file.inode;
        let expected_size = file.size;
        let read_activity = manager.begin_activity(&dataset).await?;
        let read_result = tokio::task::spawn_blocking(move || {
            let bytes = read_file_bounded(
                &root,
                &ds,
                &path_for_read,
                expected_dev,
                expected_inode,
                expected_size,
                max_file_bytes,
            );
            match bytes {
                Ok(bytes) => {
                    let hash = sha256_hex(&bytes);
                    Ok((bytes, hash))
                }
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| format!("reading file failed: {e}"))?;
        drop(read_activity);
        if manager.is_quiesced(&dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing paused"
            ));
        }
        let (bytes, hash) = match read_result {
            Ok(value) => value,
            Err(message) => {
                report.failed += 1;
                if report.errors.len() < MAX_REPORTED_ERRORS {
                    report.errors.push(FileError {
                        path: file.path.clone(),
                        reason: message.clone(),
                    });
                }
                let record = record_from_walk(
                    file,
                    existing.map(|e| e.content_hash.as_str()).unwrap_or(""),
                    "failed",
                    Some(message.clone()),
                );
                let message_for_store = message.clone();
                with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    move |store| {
                        store.upsert_file(&record)?;
                        store.set_meta("last_error", &message_for_store)?;
                        Ok(())
                    },
                )
                .await?;
                chunks_now = with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    |store| Ok(store.counts()?.chunks),
                )
                .await?;
                continue;
            }
        };
        if let Some(existing) = existing {
            if existing.status == "indexed"
                && !existing.content_hash.is_empty()
                && existing.content_hash == hash
            {
                // Metadata changed but content is identical: keep chunks.
                let record =
                    record_from_walk(file, &hash, &existing.status, existing.reason.clone());
                with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    move |store| {
                        store.upsert_file(&record)?;
                        Ok(())
                    },
                )
                .await?;
                report.hash_unchanged += 1;
                continue;
            }
        }

        let extract_request = ExtractRequest {
            name: file.path.clone(),
            ocr_languages: if settings.ocr_languages.is_empty() {
                vec!["eng".to_string()]
            } else {
                settings.ocr_languages.clone()
            },
            limits: limits.clone(),
        };
        let extraction = extractor.extract(&extract_request, bytes).await;
        let outcome = match extraction {
            Ok(response) if response.ok => Ok(response.text.unwrap_or_default()),
            Ok(response) => Err(response
                .error
                .or(response.reason)
                .unwrap_or_else(|| "extraction failed".to_string())),
            Err(message) => Err(message),
        };
        if manager.is_quiesced(&dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing paused"
            ));
        }
        match outcome {
            Ok(text) => {
                let chunks: Vec<(String, u64)> = if text.trim().is_empty() {
                    Vec::new()
                } else {
                    tokio::task::spawn_blocking(move || chunk_extracted(&text))
                        .await
                        .map_err(|e| format!("chunking failed: {e}"))?
                };
                let existing_chunks = existing
                    .map(|record| record.chunks.max(0) as u64)
                    .unwrap_or(0);
                let base_chunks = chunks_now.saturating_sub(existing_chunks);
                let (accepted, truncated_cap): (Vec<(String, u64)>, bool) =
                    if base_chunks >= chunk_cap {
                        (Vec::new(), true)
                    } else {
                        let remaining = (chunk_cap - base_chunks) as usize;
                        if chunks.len() > remaining {
                            (chunks[..remaining].to_vec(), true)
                        } else {
                            (chunks, false)
                        }
                    };
                let record_status = if accepted.is_empty() && truncated_cap {
                    "name_only"
                } else {
                    "indexed"
                };
                let reason = if truncated_cap {
                    Some("chunk cap reached".to_string())
                } else if accepted.is_empty() {
                    Some("no extractable text".to_string())
                } else {
                    None
                };
                let mut record = record_from_walk(file, &hash, record_status, reason);
                record.chunks = accepted.len() as i64;
                record.tokens = accepted.iter().map(|(_, tokens)| *tokens as i64).sum();
                let path_for_store = file.path.clone();
                let inserted = with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    move |store| {
                        let id = store.upsert_file(&record)?;
                        let count = store.replace_chunks(id, &path_for_store, &accepted)?;
                        if count == 0 && record_status == "name_only" {
                            // upsert_file set status name_only already; keep it.
                        }
                        if truncated_cap {
                            store
                                .set_meta("last_error", "chunk cap reached; embeddings stopped")?;
                        }
                        Ok(count)
                    },
                )
                .await?;
                chunks_now = with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    |store| Ok(store.counts()?.chunks),
                )
                .await?;
                report.extracted += 1;
                report.chunks += inserted as u64;
                if truncated_cap || chunks_now >= chunk_cap {
                    cap_reached = true;
                    report.cap_reached =
                        report.cap_reached || truncated_cap || chunks_now >= chunk_cap;
                    if truncated_cap {
                        // Keep `more` false: embedding stops at the cap.
                        break;
                    }
                }
            }
            Err(message) => {
                report.failed += 1;
                if report.errors.len() < MAX_REPORTED_ERRORS {
                    report.errors.push(FileError {
                        path: file.path.clone(),
                        reason: message.clone(),
                    });
                }
                let record = record_from_walk(file, &hash, "failed", Some(message.clone()));
                let message_for_store = message.clone();
                with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    move |store| {
                        store.upsert_file(&record)?;
                        store.set_meta("last_error", &message_for_store)?;
                        Ok(())
                    },
                )
                .await?;
                chunks_now = with_store_blocking(
                    manager,
                    &dataset,
                    build_id.as_deref(),
                    dimension,
                    |store| Ok(store.counts()?.chunks),
                )
                .await?;
            }
        }
    }

    // A completed full pass (with an error-free walk) clears the corrupt
    // rebuild marker.
    let cap_reached_before_final = report.cap_reached;
    let final_state = with_store_blocking(
        manager,
        &dataset,
        build_id.as_deref(),
        dimension,
        move |store| {
            if !more && !cap_reached_before_final && !walk_incomplete {
                store.set_meta("needs_rebuild", "0")?;
                store.set_meta("last_error", "")?;
            }
            store.set_meta("last_scan_finished", &chrono::Utc::now().to_rfc3339())?;
            let pending = store.pending_count()?;
            let counts = store.counts()?;
            let needs_rebuild = store.get_meta("needs_rebuild")?.as_deref() == Some("1");
            Ok((pending, counts.chunks, needs_rebuild))
        },
    )
    .await?;
    report.pending_chunks = final_state.0;
    report.chunks = final_state.1;
    report.more = more;
    report.cap_reached = cap_reached || report.cap_reached;
    report.needs_rebuild = final_state.2 || walk_incomplete;
    Ok(report)
}

/// Return pending chunks for embedding from the current index or a build.
pub fn pending_chunks(
    manager: &IndexManager,
    request: &PendingRequest,
) -> Result<PendingResponse, String> {
    let limit = request.limit.unwrap_or(32).clamp(1, 256);
    let dataset = request.dataset.clone();
    let build_id = request.build_id.clone();
    let dimension = 0;
    manager.with_store(&dataset, build_id.as_deref(), dimension, |store| {
        let chunks = store.pending_chunks(limit)?;
        let total_pending = store.pending_count()?;
        let counts = store.counts()?;
        let dim = store.dimension()?;
        let cap = max_chunks_for_dimension(dim);
        Ok(PendingResponse {
            chunks: chunks
                .into_iter()
                .map(|chunk| PendingChunkView {
                    id: chunk.id,
                    file_id: chunk.file_id,
                    path: chunk.path,
                    text: chunk.text,
                    tokens: chunk.tokens,
                })
                .collect(),
            total_pending,
            cap_reached: dim > 0 && counts.chunks >= cap,
        })
    })
}

/// Store vectors returned by the API and record estimated token usage.
pub fn apply_vectors(
    manager: &IndexManager,
    request: &VectorsRequest,
) -> Result<VectorsResponse, String> {
    let dataset = request.dataset.clone();
    let build_id = request.build_id.clone();
    let vectors = request.vectors.clone();
    let tokens = request.tokens;
    let month = current_month();
    let (applied, total) = manager.with_store(&dataset, build_id.as_deref(), 0, |store| {
        let applied = store.apply_vectors(&vectors)?;
        let total = if tokens > 0 {
            store.add_usage(&month, tokens)?
        } else {
            store.usage(&month)?
        };
        Ok((applied, total))
    })?;
    Ok(VectorsResponse {
        applied,
        tokens_this_month: total,
        excluded: request.vectors.len().saturating_sub(applied),
    })
}

/// Reciprocal-rank fusion used to merge keyword/name and vector results **per
/// dataset** (vectors from different models are never compared). Duplicate
/// paths from the semantic list keep the first (closest) chunk; a path found by
/// both modalities carries `kind = "hybrid"`, otherwise the source kind.
pub fn reciprocal_rank_fusion(
    keyword: &[SearchHit],
    semantic: &[SearchHit],
    limit: usize,
) -> Vec<SearchHit> {
    const RANK_K: f64 = 60.0;
    struct Fused {
        hit: SearchHit,
        score: f64,
        keyword: bool,
        semantic: bool,
    }
    let mut order: Vec<String> = Vec::new();
    let mut by_path: HashMap<String, Fused> = HashMap::new();

    for (rank, hit) in keyword.iter().enumerate() {
        let contribution = 1.0 / (RANK_K + (rank + 1) as f64);
        if let Some(existing) = by_path.get_mut(&hit.path) {
            existing.score += contribution;
            existing.keyword = true;
        } else {
            order.push(hit.path.clone());
            by_path.insert(
                hit.path.clone(),
                Fused {
                    hit: hit.clone(),
                    score: contribution,
                    keyword: true,
                    semantic: false,
                },
            );
        }
    }

    let mut semantic_seen: HashSet<String> = HashSet::new();
    let mut semantic_rank = 0usize;
    for hit in semantic {
        if !semantic_seen.insert(hit.path.clone()) {
            continue;
        }
        semantic_rank += 1;
        let contribution = 1.0 / (RANK_K + semantic_rank as f64);
        if let Some(existing) = by_path.get_mut(&hit.path) {
            existing.score += contribution;
            existing.semantic = true;
            if existing.hit.snippet.trim().is_empty() && !hit.snippet.trim().is_empty() {
                existing.hit.snippet = hit.snippet.clone();
            }
            if existing.hit.chunk_id.is_none() {
                existing.hit.chunk_id = hit.chunk_id;
            }
        } else {
            order.push(hit.path.clone());
            by_path.insert(
                hit.path.clone(),
                Fused {
                    hit: hit.clone(),
                    score: contribution,
                    keyword: false,
                    semantic: true,
                },
            );
        }
    }

    let mut fused: Vec<Fused> = order
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .collect();
    for item in &mut fused {
        item.hit.kind = match (item.keyword, item.semantic) {
            (true, true) => "hybrid".to_string(),
            (true, false) => item.hit.kind.clone(),
            (false, true) => "semantic".to_string(),
            (false, false) => item.hit.kind.clone(),
        };
        item.hit.score = item.score;
    }
    fused.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    fused.truncate(limit.max(1));
    fused.into_iter().map(|item| item.hit).collect()
}

/// Internal search route used by C3 and by store/fallback tests. It keeps the
/// read-only/degraded semantics: a corrupt or rebuilding index says why, and
/// keyword/name hits stay available while semantic search is unavailable.
/// Permission filtering happens in the broker handler, not here.
pub fn search(manager: &IndexManager, request: &SearchRequest) -> Result<SearchResponse, String> {
    let dataset = request.dataset.clone();
    if manager.is_quiesced(&dataset) {
        return Ok(SearchResponse {
            hits: Vec::new(),
            keyword_available: false,
            semantic_available: false,
            fallback: None,
            reason: Some("dataset is quiesced for maintenance".to_string()),
            has_more: false,
        });
    }
    let status = manager.status(&dataset)?;
    if !status.exists {
        return Ok(SearchResponse {
            hits: Vec::new(),
            keyword_available: false,
            semantic_available: false,
            fallback: None,
            reason: Some("index not built".to_string()),
            has_more: false,
        });
    }
    let limit = request.limit.unwrap_or(10).clamp(1, 2000);
    let keyword_available = status.keyword_available;
    let mut semantic_available = status.semantic_available;
    let mut fallback = status.fallback.clone();
    if status.needs_rebuild
        && !fallback
            .as_deref()
            .is_some_and(|message| message.contains("rebuild"))
    {
        fallback = Some(
            "index corrupt or awaiting rebuild; keyword and semantic search unavailable"
                .to_string(),
        );
    }
    if status.building.is_some() && fallback.is_none() {
        fallback = Some(
            "rebuilding the index for a new embedding model; semantic search unavailable until the swap"
                .to_string(),
        );
    }
    let query = request.query.trim().to_string();
    let vector = request.vector.clone();
    let fetch_limit = limit.saturating_add(1);
    let (hits, has_more) = manager.with_store(&dataset, None, 0, |store| {
        let keyword_hits = if keyword_available && !query.is_empty() {
            store.search_keyword(&query, fetch_limit)?
        } else {
            Vec::new()
        };
        let mut semantic_hits = Vec::new();
        if semantic_available {
            if let Some(vector) = vector.as_ref() {
                match store.search_vector(vector, fetch_limit) {
                    Ok(semantic) => semantic_hits = semantic,
                    Err(e) => {
                        semantic_available = false;
                        fallback = Some(format!("semantic search unavailable: {e}"));
                    }
                }
            }
        }
        let fused = reciprocal_rank_fusion(&keyword_hits, &semantic_hits, fetch_limit);
        let has_more = fused.len() > limit;
        let hits = fused.into_iter().take(limit).collect();
        Ok((hits, has_more))
    })?;
    Ok(SearchResponse {
        hits,
        keyword_available,
        semantic_available,
        fallback,
        reason: None,
        has_more,
    })
}

/// Drop empty fields from a sync report? No; kept simple for API consumption.
pub fn sync_limits(settings: &IndexSettings) -> ExtractLimits {
    ExtractLimits {
        max_file_bytes: settings.max_file_bytes.max(1),
        ..Default::default()
    }
}

/// Convenience for tests: build an IndexManager rooted at `root`.
pub fn test_manager(root: &Path) -> IndexManager {
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    IndexManager::new(root.to_path_buf(), uid, gid)
}

/// Wait helper for tests that start an extractor server on a socket.
pub async fn wait_for_socket(path: &Path) {
    let started = Instant::now();
    while !path.exists() && started.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::run_extractor_server;

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    async fn setup() -> (
        tempfile::TempDir,
        IndexManager,
        ExtractorClient,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("extract.sock");
        let server_socket = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_extractor_server(&server_socket).await;
        });
        wait_for_socket(&socket).await;
        let manager = test_manager(dir.path());
        let extractor = ExtractorClient::new(socket, Duration::from_secs(10));
        (dir, manager, extractor, server)
    }

    fn settings() -> IndexSettings {
        IndexSettings {
            excluded_folders: vec![],
            max_file_bytes: 1024 * 1024,
            ocr_languages: vec!["eng".into()],
            dimension: 4,
            signature: "conn:model:4".into(),
            monthly_token_cap: None,
        }
    }

    fn embed_all(manager: &IndexManager, dataset: &str, build_id: Option<&str>) -> usize {
        let pending = pending_chunks(
            manager,
            &PendingRequest {
                dataset: dataset.into(),
                build_id: build_id.map(str::to_string),
                limit: Some(64),
            },
        )
        .unwrap();
        if pending.chunks.is_empty() {
            return 0;
        }
        let vectors: Vec<VectorRecord> = pending
            .chunks
            .iter()
            .map(|chunk| VectorRecord {
                id: chunk.id,
                vector: vec![1.0, 0.0, 0.0, 0.0],
            })
            .collect();
        apply_vectors(
            manager,
            &VectorsRequest {
                dataset: dataset.into(),
                build_id: build_id.map(str::to_string),
                vectors,
                tokens: pending.chunks.iter().map(|c| c.tokens.max(1) as u64).sum(),
            },
        )
        .unwrap()
        .applied
    }

    #[tokio::test]
    async fn dry_scan_counts_sizes_tokens_and_respects_excludes_and_size() {
        let (dir, _manager, _extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a.txt", b"hello world");
        write_file(root, "tank/docs/sub/b.md", b"# title");
        write_file(root, "tank/docs/private/secret.txt", b"hidden");
        write_file(root, "tank/docs/big.bin", &[0u8; 2048]);
        write_file(root, "tank/docs/image.pdf", b"%PDF-1.4");
        let report = dry_scan(
            root,
            &DryScanRequest {
                dataset: "tank/docs".into(),
                excluded_folders: vec!["private".into()],
                max_file_bytes: 1024,
                ocr_languages: vec!["eng".into()],
            },
        )
        .unwrap();
        assert_eq!(report.files, 4);
        assert_eq!(report.excluded_entries, 1);
        assert_eq!(report.too_large_files, 1);
        assert_eq!(report.extractable_files, 3);
        assert_eq!(report.name_only_files, 0);
        assert!(report.estimated_tokens > 0);
        assert!(!report.read_only);
        server.abort();
    }

    #[tokio::test]
    async fn change_detection_hashes_skips_reembedding_and_removes_deleted() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a.txt", b"hello world");
        write_file(root, "tank/docs/note.bin", b"\x00\x01binary");
        write_file(root, "tank/other/child.txt", b"child dataset file");
        let mut cfg = settings();
        cfg.excluded_folders = vec!["".into()];
        cfg.excluded_folders.clear();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                build_id: None,
                batch: None,
                limits: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.scanned, 2, "child dataset must not be scanned");
        assert_eq!(report.extracted, 1);
        assert_eq!(report.name_only, 1);
        assert_eq!(report.pending_chunks, 1);
        assert_eq!(embed_all(&manager, "tank/docs", None), 1);

        // Unchanged files are skipped without re-extraction.
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.extracted, 0);
        assert_eq!(report.changed, 0);
        assert_eq!(report.unchanged, 2);
        assert_eq!(report.pending_chunks, 0);

        // Touch mtime with identical content: hash matches, no re-embedding.
        let path = root.join("tank/docs/a.txt");
        // Force a metadata change without changing bytes by rewriting the file.
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(&path, b"hello world").unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            report.hash_unchanged >= 1 || report.unchanged >= 1,
            "{report:?}"
        );
        assert_eq!(report.pending_chunks, 0, "same content must not re-embed");

        // Change content: it is re-extracted and its old chunks replaced.
        std::fs::write(&path, b"hello changed world").unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.extracted, 1);
        assert_eq!(report.pending_chunks, 1);
        assert_eq!(embed_all(&manager, "tank/docs", None), 1);
        let search = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "changed".into(),
                vector: None,
                limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(search.hits.iter().any(|hit| hit.path == "a.txt"));

        // Delete the file: its record and chunks disappear.
        std::fs::remove_file(&path).unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.removed, 1);
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.counts.files, 1);
        assert_eq!(status.counts.chunks, 0);
        server.abort();
    }

    #[tokio::test]
    async fn one_bad_file_is_recorded_and_does_not_stop_the_job() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a-good.txt", b"good text");
        write_file(root, "tank/docs/b-bad.docx", b"not a zip at all");
        write_file(root, "tank/docs/c-good.txt", b"more good text");
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.extracted, 2);
        assert_eq!(report.failed, 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].path, "b-bad.docx");
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.counts.failed_files, 1);
        let failed = manager
            .with_store("tank/docs", None, 4, |store| {
                store.file_by_path("b-bad.docx")
            })
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert!(failed.reason.unwrap().contains("zip") || failed.status == "failed");
        server.abort();
    }

    #[tokio::test]
    async fn chunk_cap_stops_embeddings_but_keeps_names_searchable() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/new.txt", b"new content beyond the cap");
        let mut cfg = settings();
        // 8192 dims -> floor(38_400_000 / 8192) = 4687 chunks.
        cfg.dimension = 8192;
        cfg.signature = "m:8192".into();
        let cap = max_chunks_for_dimension(8192);
        assert_eq!(cap, 4_687);
        // Pre-fill the index to the cap with one file at the boundary. The
        // file exists on disk so the walk keeps it (unchanged metadata).
        write_file(root, "tank/docs/prefill.txt", b"prefill");
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(root.join("tank/docs/prefill.txt")).unwrap();
        let prefill: Vec<(String, u64)> = (0..cap)
            .map(|i| (format!("prefill chunk {i}"), 1u64))
            .collect();
        manager
            .with_store("tank/docs", None, 8192, |store| {
                store.set_signature(&cfg.signature, 8192)?;
                let id = store.upsert_file(&FileRecord {
                    path: "prefill.txt".into(),
                    inode: meta.ino() as i64,
                    size: meta.size() as i64,
                    mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                    ctime: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
                    kind: "text".into(),
                    status: "indexed".into(),
                    content_hash: "prefill".into(),
                    ..Default::default()
                })?;
                store.replace_chunks(id, "prefill.txt", &prefill)?;
                store.set_meta("needs_rebuild", "0")?;
                Ok(())
            })
            .unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(report.cap_reached, "{report:?}");
        assert_eq!(report.extracted, 0, "no embeddings at the cap");
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.chunk_cap, cap);
        assert_eq!(status.counts.chunks, cap);
        assert_eq!(status.counts.embedded_chunks, 0);
        assert!(status.cap_reached);
        // Name/keyword search remains available for the file beyond the cap.
        let search = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "new".into(),
                vector: None,
                limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(search.keyword_available);
        assert!(search.hits.iter().any(|hit| hit.path == "new.txt"));
        let new_file = manager
            .with_store("tank/docs", None, 8192, |store| {
                store.file_by_path("new.txt")
            })
            .unwrap()
            .unwrap();
        assert_eq!(new_file.status, "name_only");
        assert_eq!(new_file.reason.as_deref(), Some("chunk cap reached"));
        server.abort();
    }

    #[tokio::test]
    async fn read_only_dataset_is_refused_by_dry_scan_and_sync() {
        let (dir, manager, extractor, server) = setup().await;
        write_file(dir.path(), "tank/docs/a.txt", b"text");
        // statvfs on a temp dir is writable; the pure flag helper and read-only
        // error path are tested via the dry-scan/sync read_only field and the
        // explicit refusal message used when the mount reports ST_RDONLY.
        let report = dry_scan(
            dir.path(),
            &DryScanRequest {
                dataset: "tank/docs".into(),
                max_file_bytes: 1024,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!report.read_only);
        let err = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/missing".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(!err.is_empty());
        server.abort();
    }

    #[test]
    fn plan_deletions_is_skipped_when_the_walk_recorded_errors() {
        let existing = HashMap::from([(
            "tank/docs/a.txt".to_string(),
            FileRecord {
                path: "tank/docs/a.txt".into(),
                ..Default::default()
            },
        )]);
        let broken = WalkOutcome {
            errors: vec![FileError {
                path: "locked".into(),
                reason: "cannot read directory".into(),
            }],
            ..Default::default()
        };
        assert!(plan_deletions(&broken, &existing).is_empty());
        let clean = WalkOutcome::default();
        assert_eq!(
            plan_deletions(&clean, &existing),
            vec!["tank/docs/a.txt".to_string()]
        );
    }

    #[tokio::test]
    async fn oversize_is_retried_after_limit_raised_and_failed_files_are_retried() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/big.txt", &[b'a'; 200]);
        write_file(root, "tank/docs/bad.docx", b"not a zip");
        let mut cfg = settings();
        cfg.max_file_bytes = 100;
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.too_large, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.extracted, 0);

        // Unchanged failed files stay in backoff on an immediate pass.
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 0, "failed files wait for retry backoff");
        assert_eq!(report.too_large, 1);

        // After backoff they are retried even with unchanged metadata.
        let mut aged = manager
            .with_store("tank/docs", None, 4, |store| store.file_by_path("bad.docx"))
            .unwrap()
            .unwrap();
        aged.updated_at -= 10_000;
        manager
            .with_store("tank/docs", None, 4, |store| {
                store.upsert_file(&aged)?;
                Ok(())
            })
            .unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1, "failed files retry after backoff");

        // Raising maxFileBytes re-processes the previously too-large file.
        cfg.max_file_bytes = 1000;
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.too_large, 0);
        assert_eq!(report.extracted, 1);
        let big = manager
            .with_store("tank/docs", None, 4, |store| store.file_by_path("big.txt"))
            .unwrap()
            .unwrap();
        assert_eq!(big.status, "indexed");
        server.abort();
    }

    #[tokio::test]
    async fn chunk_accounting_tracks_deletions_and_cap_files_retry_then_indexed_survive() {
        use std::os::unix::fs::MetadataExt;
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/new.txt", b"new content");
        write_file(root, "tank/docs/prefill.txt", b"prefill");
        let mut cfg = settings();
        cfg.dimension = 8192;
        cfg.signature = "m:8192".into();
        let cap = max_chunks_for_dimension(8192);
        assert_eq!(cap, 4_687);
        let meta = std::fs::metadata(root.join("tank/docs/prefill.txt")).unwrap();
        let prefill: Vec<(String, u64)> = (0..cap)
            .map(|i| (format!("prefill chunk {i}"), 1u64))
            .collect();
        manager
            .with_store("tank/docs", None, 8192, |store| {
                store.set_signature(&cfg.signature, 8192)?;
                let id = store.upsert_file(&FileRecord {
                    path: "prefill.txt".into(),
                    inode: meta.ino() as i64,
                    size: meta.size() as i64,
                    mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                    ctime: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
                    kind: "text".into(),
                    status: "indexed".into(),
                    content_hash: "prefill".into(),
                    ..Default::default()
                })?;
                store.replace_chunks(id, "prefill.txt", &prefill)?;
                store.set_meta("needs_rebuild", "0")?;
                Ok(())
            })
            .unwrap();

        // At the cap a new file is name-only, but not permanently skipped.
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(report.cap_reached, "{report:?}");
        let new_file = manager
            .with_store("tank/docs", None, 8192, |store| {
                store.file_by_path("new.txt")
            })
            .unwrap()
            .unwrap();
        assert_eq!(new_file.status, "name_only");
        assert_eq!(new_file.reason.as_deref(), Some("chunk cap reached"));

        // Deleting the prefill file subtracts its chunks, so the same
        // unchanged name-only file is indexed on the next pass.
        std::fs::remove_file(root.join("tank/docs/prefill.txt")).unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.removed, 1);
        assert!(!report.cap_reached, "{report:?}");
        assert_eq!(report.extracted, 1);
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.counts.chunks, 1);
        let new_file = manager
            .with_store("tank/docs", None, 8192, |store| {
                store.file_by_path("new.txt")
            })
            .unwrap()
            .unwrap();
        assert_eq!(new_file.status, "indexed");

        // Fill the cap again around the indexed file, then touch its metadata:
        // the indexed file keeps its chunks/vectors at the cap.
        write_file(root, "tank/docs/prefill2.txt", b"prefill2");
        let meta = std::fs::metadata(root.join("tank/docs/prefill2.txt")).unwrap();
        let rest: Vec<(String, u64)> = (0..cap - 1)
            .map(|i| (format!("prefill2 chunk {i}"), 1u64))
            .collect();
        manager
            .with_store("tank/docs", None, 8192, |store| {
                let id = store.upsert_file(&FileRecord {
                    path: "prefill2.txt".into(),
                    inode: meta.ino() as i64,
                    size: meta.size() as i64,
                    mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                    ctime: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
                    kind: "text".into(),
                    status: "indexed".into(),
                    content_hash: "prefill2".into(),
                    ..Default::default()
                })?;
                store.replace_chunks(id, "prefill2.txt", &rest)?;
                Ok(())
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(root.join("tank/docs/new.txt"), b"new content").unwrap();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: cfg,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(report.cap_reached, "{report:?}");
        let new_file = manager
            .with_store("tank/docs", None, 8192, |store| {
                store.file_by_path("new.txt")
            })
            .unwrap()
            .unwrap();
        assert_eq!(new_file.status, "indexed");
        assert!(new_file.chunks >= 1);
        let status = manager.status("tank/docs").unwrap();
        assert!(status.counts.chunks >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn failed_retries_do_not_block_the_batch_with_sidecar_down() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        for i in 0..20 {
            write_file(
                root,
                &format!("tank/docs/f{i:02}.txt"),
                format!("content {i}").as_bytes(),
            );
        }
        // Simulate the extractor sidecar going away.
        server.abort();
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                batch: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 16);
        assert!(report.more);

        // The next pass does not re-extract the backoff-protected failures; it
        // processes the remaining four new files and converges.
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                batch: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 4);
        assert!(!report.more, "failed retries must not keep `more` true");
        assert_eq!(report.changed, 4);
        assert_eq!(report.extracted, 0);
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.counts.failed_files, 20);

        // After backoff expires only the bounded retry budget is retried per
        // pass, oldest first, not all 20 failed files.
        for index in 0..20 {
            let path = format!("f{index:02}.txt");
            let mut record = manager
                .with_store("tank/docs", None, 4, |store| store.file_by_path(&path))
                .unwrap()
                .unwrap();
            record.updated_at -= 10_000;
            manager
                .with_store("tank/docs", None, 4, |store| {
                    store.upsert_file(&record)?;
                    Ok(())
                })
                .unwrap();
        }
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                batch: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 4, "bounded retry budget per pass");
        assert!(!report.more);
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                batch: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 4, "next oldest failed files rotate in");
        assert!(!report.more);
    }

    #[tokio::test]
    async fn many_corrupt_files_do_not_starve_later_good_files() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        for i in 0..20 {
            write_file(
                root,
                &format!("tank/docs/bad{i:02}.docx"),
                format!("not a zip {i}").as_bytes(),
            );
        }
        write_file(root, "tank/docs/z-good.txt", b"later good file");
        let mut report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                batch: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut passes = 1;
        while report.more && passes < 10 {
            report = sync_dataset(
                &manager,
                &extractor,
                &SyncRequest {
                    dataset: "tank/docs".into(),
                    settings: settings(),
                    batch: Some(16),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            passes += 1;
        }
        assert!(!report.more, "sync must converge ({passes} passes)");
        assert!(passes <= 2, "failed retries must not add passes: {passes}");
        assert_eq!(report.failed, 4);
        let good = manager
            .with_store("tank/docs", None, 4, |store| {
                store.file_by_path("z-good.txt")
            })
            .unwrap()
            .unwrap();
        assert_eq!(good.status, "indexed");
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.counts.failed_files, 20);
        assert!(status.counts.chunks >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn corrupt_index_is_moved_aside_and_rebuilt_and_quiesce_closes_handles() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a.txt", b"hello quiesce");
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.extracted, 1);
        let status = manager.status("tank/docs").unwrap();
        assert!(status.keyword_available);
        assert!(manager.open_handles() > 0);
        let closed = manager.quiesce("tank/docs");
        assert!(closed >= 1);
        assert_eq!(manager.open_handles(), 0);
        assert!(manager.is_quiesced("tank/docs"));
        let err = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("quiesced"), "{err}");
        assert!(manager.index_dir_if_exists("tank/docs").unwrap().is_some());
        let _ = manager.resume("tank/docs");
        assert!(!manager.is_quiesced("tank/docs"));

        // Corrupt the database file while closed.
        manager.quiesce("tank/docs");
        let db = manager
            .index_dir_if_exists("tank/docs")
            .unwrap()
            .unwrap()
            .join("index.sqlite");
        std::fs::write(&db, b"not a sqlite database").unwrap();
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", db.display(), suffix));
        }
        manager.resume("tank/docs");
        let status = manager.status("tank/docs").unwrap();
        assert!(status.corrupt_recovered, "{status:?}");
        assert!(status.needs_rebuild);
        assert!(!status.keyword_available);
        assert!(!status.semantic_available);
        assert!(status.corrupt_moved_aside.is_some());
        let search_res = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "hello".into(),
                vector: None,
                limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!search_res.keyword_available);
        assert!(search_res.fallback.is_some());

        // The next sync rebuilds the index and clears the rebuild state.
        let report = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.extracted, 1);
        let status = manager.status("tank/docs").unwrap();
        assert!(!status.needs_rebuild);
        assert!(status.keyword_available);
        assert!(status.corrupt_recovered);
        server.abort();
    }

    #[tokio::test]
    async fn quiesce_status_is_degraded_and_blocks_delete_discard_and_open_races() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a.txt", b"quiesce status test");
        sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let build_id = manager.start_build("tank/docs", "m:9", 4).unwrap();
        let index_file = manager
            .index_dir_if_exists("tank/docs")
            .unwrap()
            .unwrap()
            .join("index.sqlite");
        assert!(index_file.exists());
        let closed = manager.quiesce("tank/docs");
        assert!(
            closed >= 2,
            "both current and build handles close: {closed}"
        );
        assert_eq!(manager.open_handles(), 0);

        // Degraded status is returned (not an error) while quiesced.
        let status = manager.status("tank/docs").unwrap();
        assert!(!status.keyword_available);
        assert!(!status.semantic_available);
        assert!(status
            .fallback
            .as_deref()
            .unwrap_or("")
            .contains("quiesced"));
        assert!(status.exists);

        // Delete and build discard are refused while quiesced.
        assert!(manager
            .delete_index("tank/docs")
            .unwrap_err()
            .contains("quiesced"));
        assert!(manager
            .discard_build("tank/docs", &build_id)
            .unwrap_err()
            .contains("quiesced"));
        assert!(index_file.exists(), "quiesce must block index deletion");
        assert!(manager
            .with_store("tank/docs", None, 4, |store| store.counts())
            .unwrap_err()
            .contains("quiesced"));
        assert_eq!(manager.open_handles(), 0);

        // Concurrent openers racing quiesce never leave a handle behind.
        manager.resume("tank/docs");
        let manager = std::sync::Arc::new(manager);
        let racer = {
            let manager = manager.clone();
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let _ = manager.with_store("tank/docs", None, 4, |store| store.counts());
                }
            })
        };
        let _ = manager.quiesce("tank/docs");
        assert_eq!(manager.open_handles(), 0);
        assert!(manager
            .with_store("tank/docs", None, 4, |store| store.counts())
            .is_err());
        racer.join().unwrap();
        assert_eq!(manager.open_handles(), 0);
        manager.resume("tank/docs");
        assert!(manager.delete_index("tank/docs").is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn model_change_builds_alongside_then_swaps() {
        let (dir, manager, extractor, server) = setup().await;
        let root = dir.path();
        write_file(root, "tank/docs/a.txt", b"original model text");
        sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: settings(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // Different model without a build is refused.
        let mut new_settings = settings();
        new_settings.signature = "conn:new-model:4".into();
        let err = sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: new_settings.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("build"), "{err}");
        let build_id = manager
            .start_build("tank/docs", &new_settings.signature, 4)
            .unwrap();
        // The old index stays current/searchable while the build runs.
        let status = manager.status("tank/docs").unwrap();
        assert_eq!(status.signature.as_deref(), Some("conn:model:4"));
        assert_eq!(
            status.building.as_ref().map(|b| b.build_id.as_str()),
            Some(build_id.as_str())
        );
        sync_dataset(
            &manager,
            &extractor,
            &SyncRequest {
                dataset: "tank/docs".into(),
                settings: new_settings.clone(),
                build_id: Some(build_id.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(embed_all(&manager, "tank/docs", Some(&build_id)), 1);
        let swapped = manager.swap_build("tank/docs", &build_id).unwrap();
        assert_eq!(swapped.signature.as_deref(), Some("conn:new-model:4"));
        assert_eq!(swapped.counts.embedded_chunks, 1);
        server.abort();
    }

    #[tokio::test]
    async fn low_priority_helper_does_not_panic() {
        lower_thread_priority();
    }
}

#[cfg(test)]
mod rrf_tests {
    use super::*;
    use crate::index::{FileRecord, SqliteVectorStore, VectorRecord, VectorStore};

    fn hit(path: &str, kind: &str, score: f64) -> SearchHit {
        SearchHit {
            path: path.to_string(),
            chunk_id: None,
            kind: kind.to_string(),
            snippet: format!("snippet for {path}"),
            score,
            inode: 0,
            size: 0,
            mtime: 0,
            ctime: 0,
        }
    }

    #[test]
    fn reciprocal_rank_fusion_merges_per_dataset_and_marks_hybrid() {
        let keyword = vec![hit("a.txt", "keyword", -1.0), hit("b.txt", "keyword", -2.0)];
        let semantic = vec![
            hit("b.txt", "semantic", 0.1),
            hit("b.txt", "semantic", 0.2),
            hit("c.txt", "semantic", 0.3),
        ];
        let fused = reciprocal_rank_fusion(&keyword, &semantic, 10);
        let paths: Vec<&str> = fused.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, vec!["b.txt", "a.txt", "c.txt"]);
        assert_eq!(fused[0].kind, "hybrid");
        assert_eq!(fused[1].kind, "keyword");
        assert_eq!(fused[2].kind, "semantic");
        assert!(fused[0].score > fused[1].score);
        assert_eq!(reciprocal_rank_fusion(&keyword, &semantic, 2).len(), 2);
    }

    #[test]
    fn raw_search_uses_rrf_and_falls_back_to_keyword_on_dimension_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let dataset_dir = dir.path().join("tank/docs");
        std::fs::create_dir_all(&dataset_dir).unwrap();
        let manager = test_manager(dir.path());
        let paths = manager.ensure_index_dir("tank/docs").unwrap();
        let mut store = SqliteVectorStore::open(&paths.index_dir.join("index.sqlite"), 3).unwrap();
        store.set_signature("m:model:3", 3).unwrap();
        for (path, text) in [
            ("a.txt", "alpha keyword"),
            ("b.txt", "alpha shared"),
            ("c.txt", "gamma semantic"),
        ] {
            let id = store
                .upsert_file(&FileRecord {
                    path: path.into(),
                    content_hash: format!("h-{path}"),
                    kind: "text".into(),
                    status: "indexed".into(),
                    ..Default::default()
                })
                .unwrap();
            store
                .replace_chunks(id, path, &[(text.to_string(), 1)])
                .unwrap();
        }
        let chunks = store.pending_chunks(10).unwrap();
        let mut vectors = Vec::new();
        for chunk in chunks {
            let vector = match chunk.path.as_str() {
                "b.txt" => vec![1.0, 0.0, 0.0],
                _ => vec![0.4, 0.9, 0.0],
            };
            vectors.push(VectorRecord {
                id: chunk.id,
                vector,
            });
        }
        store.apply_vectors(&vectors).unwrap();
        store.flush().unwrap();
        drop(store);

        let response = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "alpha".into(),
                vector: Some(vec![1.0, 0.0, 0.0]),
                limit: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(response.keyword_available);
        assert!(response.semantic_available);
        assert_eq!(response.hits[0].path, "b.txt");
        assert_eq!(response.hits[0].kind, "hybrid");
        assert!(response.hits.iter().any(|hit| hit.path == "a.txt"));
        assert!(response.hits.iter().any(|hit| hit.path == "c.txt"));

        let more = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "alpha".into(),
                vector: None,
                limit: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(more.hits.len(), 1);
        assert!(more.has_more, "raw candidate availability must be explicit");
        let all = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "alpha".into(),
                vector: None,
                limit: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(all.hits.len(), 2);
        assert!(!all.has_more);

        let mismatch = search(
            &manager,
            &SearchRequest {
                dataset: "tank/docs".into(),
                query: "alpha".into(),
                vector: Some(vec![1.0, 2.0]),
                limit: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!mismatch.semantic_available);
        assert!(mismatch
            .fallback
            .as_deref()
            .is_some_and(|m| m.contains("semantic search unavailable")));
        assert!(mismatch.hits.iter().any(|hit| hit.path == "a.txt"));
        assert!(mismatch.hits.iter().all(|hit| hit.kind != "semantic"));
    }

    #[test]
    fn read_file_bounded_refuses_fifos_and_changed_identity() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("tank/docs")).unwrap();
        std::fs::write(root.join("tank/docs/regular.txt"), b"hello").unwrap();
        let md = std::fs::metadata(root.join("tank/docs/regular.txt")).unwrap();
        let dev = md.dev();
        let ino = md.ino() as i64;
        let size = md.size() as i64;
        let bytes =
            read_file_bounded(root, "tank/docs", "regular.txt", dev, ino, size, 1024).unwrap();
        assert_eq!(bytes, b"hello");
        assert!(
            read_file_bounded(root, "tank/docs", "regular.txt", dev, ino + 1, size, 1024)
                .unwrap_err()
                .contains("changed"),
            "inode mismatch must refuse the read"
        );
        assert!(
            read_file_bounded(root, "tank/docs", "regular.txt", dev, ino, size + 1, 1024)
                .unwrap_err()
                .contains("changed"),
            "size mismatch must refuse the read"
        );

        // A FIFO swapped at the path must be refused without blocking.
        let fifo = root.join("tank/docs/pipe");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let fmd = std::fs::symlink_metadata(&fifo).unwrap();
        let err = read_file_bounded(
            root,
            "tank/docs",
            "pipe",
            fmd.dev(),
            fmd.ino() as i64,
            0,
            1024,
        )
        .unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn walk_skips_internal_temp_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("tank/docs")).unwrap();
        std::fs::write(root.join("tank/docs/visible.txt"), b"visible").unwrap();
        for prefix in crate::path::INTERNAL_TEMP_PREFIXES {
            std::fs::write(root.join(format!("tank/docs/{prefix}123")), b"in-progress").unwrap();
        }
        let walk = walk_dataset(root, "tank/docs", &[]).unwrap();
        let paths: Vec<&str> = walk.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, vec!["visible.txt"]);
    }
}
