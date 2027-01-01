//! Index handle registry, corrupt-index recovery, model-change builds and
//! quiesce close (FR-RAG-07/15/21, FR-FILE-07).
//!
//! The broker keeps one SQLite handle per open dataset index. Quiesce closes
//! every handle before a snapshot/rollback/lock/unmount (the A0 spike showed
//! an open SQLite handle survives `zfs rollback` and keeps reading the old
//! inode), and marks the dataset blocked until resume.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::store::{status_from_store, SqliteVectorStore, VectorStore};
use super::{max_chunks_for_dimension, BuildingStatus, DatasetIndexStatus, IndexSettings};
use crate::naslos::{ensure_naslos_fd, Purpose};
use crate::path::{open_dataset_root, open_internal_beneath, validate_dataset_name};

const CURRENT_DB: &str = "index.sqlite";

static BUILD_COUNTER: AtomicU64 = AtomicU64::new(1);

type Slot = Arc<Mutex<Option<SqliteVectorStore>>>;

struct Entry {
    path: PathBuf,
    slot: Slot,
}

struct BuildEntry {
    dataset: String,
    build_id: String,
    signature: String,
    dimension: u32,
    entry: Entry,
}

#[derive(Clone)]
pub struct IndexManager {
    datasets_root: PathBuf,
    owner_uid: u32,
    owner_gid: u32,
    /// Serializes slot opening against quiesce so a handle cannot be opened
    /// between the quiesce check and the store open.
    open_gate: Arc<Mutex<()>>,
    entries: Arc<Mutex<HashMap<String, Entry>>>,
    builds: Arc<Mutex<HashMap<(String, String), BuildEntry>>>,
    quiesced: Arc<Mutex<HashSet<String>>>,
    active: Arc<Mutex<HashSet<String>>>,
    deferred_rebuild: Arc<Mutex<HashSet<String>>>,
    /// Per-dataset read/write gates so quiesce can await active index walks
    /// and file reads before returning.
    activity: Arc<Mutex<HashMap<String, Arc<tokio::sync::RwLock<()>>>>>,
}

#[derive(Debug, Clone)]
pub struct IndexPaths {
    pub dataset_root: PathBuf,
    pub index_dir: PathBuf,
}

impl IndexManager {
    pub fn new(datasets_root: PathBuf, owner_uid: u32, owner_gid: u32) -> Self {
        Self {
            datasets_root,
            owner_uid,
            owner_gid,
            open_gate: Arc::new(Mutex::new(())),
            entries: Arc::new(Mutex::new(HashMap::new())),
            builds: Arc::new(Mutex::new(HashMap::new())),
            quiesced: Arc::new(Mutex::new(HashSet::new())),
            active: Arc::new(Mutex::new(HashSet::new())),
            deferred_rebuild: Arc::new(Mutex::new(HashSet::new())),
            activity: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn datasets_root(&self) -> &Path {
        &self.datasets_root
    }

    /// Ensure `.naslos/index/` exists through the descriptor-safe NASLOS
    /// helper. Returns the paths for this dataset (never creates on status).
    pub fn ensure_index_dir(&self, dataset: &str) -> Result<IndexPaths, String> {
        validate_dataset_name(dataset).map_err(|e| e.to_string())?;
        let root_fd = open_dataset_root(&self.datasets_root, dataset).map_err(|e| e.to_string())?;
        let dataset_root = self.datasets_root.join(dataset);
        ensure_naslos_fd(
            root_fd.as_raw_fd(),
            &dataset_root,
            self.owner_uid,
            self.owner_gid,
            Purpose::Index,
        )?;
        let index_dir = self.index_dir_if_exists(dataset)?.ok_or_else(|| {
            format!(
                "index directory {} is not available",
                dataset_root.join(".naslos").join("index").display()
            )
        })?;
        Ok(IndexPaths {
            dataset_root,
            index_dir,
        })
    }

    fn fd_stat(fd: RawFd, what: &str) -> Result<libc::stat, String> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(format!("stat {what}: {}", std::io::Error::last_os_error()));
        }
        Ok(st)
    }

    fn verify_internal_dir(
        fd: RawFd,
        what: &str,
        root_dev: u64,
        owner_uid: u32,
        owner_gid: u32,
    ) -> Result<(), String> {
        let st = Self::fd_stat(fd, what)?;
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(format!("{what} is not a directory"));
        }
        if st.st_dev != root_dev {
            return Err(format!("{what} is a nested dataset/mountpoint"));
        }
        if st.st_uid != owner_uid || st.st_gid != owner_gid {
            return Err(format!(
                "{what} ownership is {}:{}, want {owner_uid}:{owner_gid}",
                st.st_uid, st.st_gid
            ));
        }
        Ok(())
    }

    /// Descriptor-verify `.naslos/` and `.naslos/index/` (no symlinks, same
    /// device as the dataset root, expected ownership) without creating them.
    pub fn index_dir_if_exists(&self, dataset: &str) -> Result<Option<PathBuf>, String> {
        validate_dataset_name(dataset).map_err(|e| e.to_string())?;
        let root_fd = open_dataset_root(&self.datasets_root, dataset).map_err(|e| e.to_string())?;
        let root_st = Self::fd_stat(root_fd.as_raw_fd(), "dataset root")?;
        if root_st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err("dataset root is not a directory".to_string());
        }
        let root_dev = root_st.st_dev;
        let naslos = match open_internal_beneath(
            root_fd.as_raw_fd(),
            ".naslos",
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(crate::path::PathError::Io {
                errno: libc::ENOENT,
                ..
            }) => return Ok(None),
            Err(e) => return Err(format!("refusing .naslos: {e}")),
        };
        Self::verify_internal_dir(
            naslos.as_raw_fd(),
            ".naslos",
            root_dev,
            self.owner_uid,
            self.owner_gid,
        )?;
        let index = match open_internal_beneath(
            naslos.as_raw_fd(),
            "index",
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(crate::path::PathError::Io {
                errno: libc::ENOENT,
                ..
            }) => return Ok(None),
            Err(e) => return Err(format!("refusing .naslos/index: {e}")),
        };
        Self::verify_internal_dir(
            index.as_raw_fd(),
            ".naslos/index",
            root_dev,
            self.owner_uid,
            self.owner_gid,
        )?;
        Ok(Some(
            self.datasets_root
                .join(dataset)
                .join(".naslos")
                .join("index"),
        ))
    }

    pub fn current_db(&self, index_dir: &Path) -> PathBuf {
        index_dir.join(CURRENT_DB)
    }

    pub fn build_db(&self, index_dir: &Path, build_id: &str) -> PathBuf {
        index_dir.join(format!("build-{build_id}.sqlite"))
    }

    pub fn is_quiesced(&self, dataset: &str) -> bool {
        let quiesced = self.quiesced.lock().unwrap();
        dataset_related(&quiesced, dataset)
    }

    fn ensure_not_quiesced(&self, dataset: &str) -> Result<(), String> {
        if self.is_quiesced(dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing is paused"
            ));
        }
        Ok(())
    }

    /// Mark the start of an index job for a dataset. Returns false when a job
    /// is already active (load control runs one dataset at a time).
    pub fn begin_active(&self, dataset: &str) -> bool {
        let mut active = self.active.lock().unwrap();
        if dataset_related(&active, dataset) {
            return false;
        }
        active.insert(dataset.to_string());
        true
    }

    pub fn end_active(&self, dataset: &str) {
        self.active.lock().unwrap().remove(dataset);
    }

    pub fn is_active(&self, dataset: &str) -> bool {
        let active = self.active.lock().unwrap();
        dataset_related(&active, dataset)
    }

    /// Held across index walks/file reads so quiesce can wait for them.
    pub async fn begin_activity(
        &self,
        dataset: &str,
    ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, String> {
        validate_dataset_name(dataset).map_err(|e| e.to_string())?;
        self.ensure_not_quiesced(dataset)?;
        let lock = {
            let mut map = self.activity.lock().unwrap();
            map.entry(dataset.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::RwLock::new(())))
                .clone()
        };
        let guard = lock.read_owned().await;
        if self.is_quiesced(dataset) {
            return Err(format!(
                "dataset {dataset} is quiesced for maintenance; indexing is paused"
            ));
        }
        Ok(guard)
    }

    /// Wait for every active index walk/file read touching `dataset` (or a
    /// related dataset) to finish. The quiesced marker must already be set.
    pub async fn drain_activity(&self, dataset: &str) {
        let locks: Vec<Arc<tokio::sync::RwLock<()>>> = {
            let map = self.activity.lock().unwrap();
            map.iter()
                .filter(|(name, _)| related(name, dataset))
                .map(|(_, lock)| lock.clone())
                .collect()
        };
        let mut guards = Vec::with_capacity(locks.len());
        for lock in locks {
            guards.push(lock.write_owned().await);
        }
        drop(guards);
    }

    /// Return the slot for the current index or a named build, creating the
    /// entry and opening the SQLite handle if needed. The caller holds
    /// `open_gate` while this runs so quiesce cannot interleave.
    fn prepare_slot(
        &self,
        dataset: &str,
        build_id: Option<&str>,
        dimension: u32,
    ) -> Result<Slot, String> {
        match build_id {
            None => {
                let index_dir = self.ensure_index_dir(dataset)?.index_dir;
                let slot = {
                    let mut entries = self.entries.lock().unwrap();
                    entries
                        .entry(dataset.to_string())
                        .or_insert_with(|| Entry {
                            path: index_dir.join(CURRENT_DB),
                            slot: Arc::new(Mutex::new(None)),
                        })
                        .slot
                        .clone()
                };
                let mut guard = slot.lock().unwrap();
                if guard.is_none() {
                    let path = self
                        .entries
                        .lock()
                        .unwrap()
                        .get(dataset)
                        .map(|entry| entry.path.clone())
                        .ok_or_else(|| "index entry unavailable".to_string())?;
                    let exists = check_db_file(&path)?;
                    let mut recovered_corrupt = false;
                    let mut moved_aside: Option<String> = None;
                    if exists && !SqliteVectorStore::integrity_ok(&path)? {
                        let moved = move_corrupt_aside(&path)?;
                        tracing::warn!(
                            "moved corrupt index {} aside to {}; rebuilding",
                            path.display(),
                            moved.display()
                        );
                        moved_aside = moved
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned());
                        recovered_corrupt = true;
                    }
                    let mut store = SqliteVectorStore::open(&path, dimension)?;
                    if recovered_corrupt {
                        store.set_meta("needs_rebuild", "1")?;
                        store.set_meta("corrupt_recovered", "1")?;
                        if let Some(name) = &moved_aside {
                            store.set_meta("corrupt_moved_aside", name)?;
                        }
                        store.set_meta(
                            "last_error",
                            "the index was corrupt and moved aside; rebuild pending",
                        )?;
                    }
                    *guard = Some(store);
                }
                drop(guard);
                Ok(slot)
            }
            Some(build_id) => {
                let (slot, path, dim) = {
                    let builds = self.builds.lock().unwrap();
                    let build = builds
                        .get(&(dataset.to_string(), build_id.to_string()))
                        .ok_or_else(|| format!("no such index build {build_id} for {dataset}"))?;
                    (
                        build.entry.slot.clone(),
                        build.entry.path.clone(),
                        build.dimension,
                    )
                };
                let mut guard = slot.lock().unwrap();
                if guard.is_none() {
                    let store = SqliteVectorStore::open(&path, dimension.max(dim))
                        .map_err(|e| format!("opening build index: {e}"))?;
                    *guard = Some(store);
                }
                drop(guard);
                Ok(slot)
            }
        }
    }

    /// Run `f` with the open store for `dataset` (current or one build).
    /// Returns the closure's value. The slot mutex is held for the duration.
    pub fn with_store<T>(
        &self,
        dataset: &str,
        build_id: Option<&str>,
        dimension: u32,
        f: impl FnOnce(&mut dyn VectorStore) -> Result<T, String>,
    ) -> Result<T, String> {
        let slot = {
            let _gate = self.open_gate.lock().unwrap();
            self.ensure_not_quiesced(dataset)?;
            self.prepare_slot(dataset, build_id, dimension)?
        };
        let mut guard = slot.lock().unwrap();
        let store = guard
            .as_mut()
            .ok_or_else(|| "index store was closed by quiesce".to_string())?;
        f(store)
    }

    /// Start a model-change build alongside the old index (FR-RAG-15).
    pub fn start_build(
        &self,
        dataset: &str,
        signature: &str,
        dimension: u32,
    ) -> Result<String, String> {
        let _gate = self.open_gate.lock().unwrap();
        self.ensure_not_quiesced(dataset)?;
        if dimension == 0 {
            return Err("embedding dimension must be positive".to_string());
        }
        let index_dir = self.ensure_index_dir(dataset)?.index_dir;
        let build_id = format!(
            "{}-{}",
            chrono::Utc::now().timestamp(),
            BUILD_COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let path = self.build_db(&index_dir, &build_id);
        remove_db_files(&path);
        let mut store = SqliteVectorStore::open(&path, dimension)?;
        store.set_signature(signature, dimension)?;
        store.flush()?;
        let entry = Entry {
            path,
            slot: Arc::new(Mutex::new(Some(store))),
        };
        self.builds.lock().unwrap().insert(
            (dataset.to_string(), build_id.clone()),
            BuildEntry {
                dataset: dataset.to_string(),
                build_id: build_id.clone(),
                signature: signature.to_string(),
                dimension,
                entry,
            },
        );
        Ok(build_id)
    }

    /// Close the current handle, swap the finished build into place, and
    /// remove the old database (FR-RAG-15).
    pub fn swap_build(&self, dataset: &str, build_id: &str) -> Result<DatasetIndexStatus, String> {
        {
            let _gate = self.open_gate.lock().unwrap();
            self.ensure_not_quiesced(dataset)?;
            let index_dir = self.ensure_index_dir(dataset)?.index_dir;
            // Close current handle.
            let current_slot = self
                .entries
                .lock()
                .unwrap()
                .get(dataset)
                .map(|entry| entry.slot.clone());
            if let Some(slot) = current_slot {
                let mut slot = slot.lock().unwrap();
                if let Some(store) = slot.take() {
                    store.close()?;
                }
            }
            // Close and remove the build entry.
            let build = self
                .builds
                .lock()
                .unwrap()
                .remove(&(dataset.to_string(), build_id.to_string()))
                .ok_or_else(|| format!("no such index build {build_id}"))?;
            let build_path = build.entry.path.clone();
            {
                let mut slot = build.entry.slot.lock().unwrap();
                if let Some(store) = slot.take() {
                    store.close()?;
                }
            }
            let current_path = index_dir.join(CURRENT_DB);
            remove_db_files(&current_path);
            rename_db_files(&build_path, &current_path)?;
            // Drop the cached current entry so the next open opens the new file.
            self.entries.lock().unwrap().remove(dataset);
        }
        self.status(dataset)
    }

    /// Discard an unfinished build (provider failure/model change cancelled).
    pub fn discard_build(&self, dataset: &str, build_id: &str) -> Result<(), String> {
        let _gate = self.open_gate.lock().unwrap();
        self.ensure_not_quiesced(dataset)?;
        let build = self
            .builds
            .lock()
            .unwrap()
            .remove(&(dataset.to_string(), build_id.to_string()));
        if let Some(build) = build {
            {
                let mut slot = build.entry.slot.lock().unwrap();
                if let Some(store) = slot.take() {
                    let _ = store.close();
                }
            }
            remove_db_files(&build.entry.path);
        }
        Ok(())
    }

    /// Delete the index for a dataset (FR-RAG-06 disable/delete flow). Closes
    /// handles and removes the SQLite file; the next indexed file rebuilds it.
    pub fn delete_index(&self, dataset: &str) -> Result<(), String> {
        let _gate = self.open_gate.lock().unwrap();
        self.ensure_not_quiesced(dataset)?;
        validate_dataset_name(dataset).map_err(|e| e.to_string())?;
        let Some(index_dir) = self.index_dir_if_exists(dataset)? else {
            return Ok(());
        };
        // Close current and every build handle.
        if let Some(entry) = self.entries.lock().unwrap().remove(dataset) {
            let mut slot = entry.slot.lock().unwrap();
            if let Some(store) = slot.take() {
                let _ = store.close();
            }
        }
        let builds: Vec<_> = {
            let mut map = self.builds.lock().unwrap();
            let keys: Vec<_> = map
                .keys()
                .filter(|(ds, _)| ds == dataset)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| map.remove(&key))
                .collect()
        };
        for build in builds {
            let mut slot = build.entry.slot.lock().unwrap();
            if let Some(store) = slot.take() {
                let _ = store.close();
            }
            remove_db_files(&build.entry.path);
        }
        remove_db_files(&index_dir.join(CURRENT_DB));
        // Remove leftover build/corrupt databases too.
        if let Ok(entries) = std::fs::read_dir(&index_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("build-") || name.starts_with("index.sqlite.corrupt-") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Status for one dataset including any in-flight build (read-only view;
    /// creates no `.naslos/` when the dataset has never been indexed, and
    /// never opens a handle while quiesced).
    pub fn status(&self, dataset: &str) -> Result<DatasetIndexStatus, String> {
        validate_dataset_name(dataset).map_err(|e| e.to_string())?;
        let read_only = super::scan::dataset_read_only(&self.datasets_root, dataset)?;
        if self.is_quiesced(dataset) {
            let exists = match self.index_dir_if_exists(dataset)? {
                Some(dir) => check_db_file(&dir.join(CURRENT_DB)).unwrap_or(false),
                None => false,
            };
            return Ok(DatasetIndexStatus {
                dataset: dataset.to_string(),
                exists,
                read_only,
                keyword_available: false,
                semantic_available: false,
                fallback: Some("dataset is quiesced for maintenance; indexing paused".to_string()),
                ..Default::default()
            });
        }
        let Some(index_dir) = self.index_dir_if_exists(dataset)? else {
            return Ok(DatasetIndexStatus {
                dataset: dataset.to_string(),
                read_only,
                ..Default::default()
            });
        };
        let db_path = index_dir.join(CURRENT_DB);
        if !check_db_file(&db_path)? {
            return Ok(DatasetIndexStatus {
                dataset: dataset.to_string(),
                read_only,
                ..Default::default()
            });
        }
        let base = self.with_store(dataset, None, 0, |store| {
            status_from_store(dataset, store, 0)
        })?;
        let building = self.building_status(dataset)?;
        let mut status = base;
        status.read_only = read_only;
        if let Some(building) = &building {
            status.semantic_available = false;
            status.fallback = Some(format!(
                "rebuilding the index for a new embedding model (build {})",
                building.build_id
            ));
        }
        status.building = building;
        Ok(status)
    }

    fn building_status(&self, dataset: &str) -> Result<Option<BuildingStatus>, String> {
        let found = {
            let builds = self.builds.lock().unwrap();
            builds
                .values()
                .find(|build| build.dataset == dataset)
                .map(|build| {
                    (
                        build.build_id.clone(),
                        build.signature.clone(),
                        build.dimension,
                        build.entry.slot.clone(),
                    )
                })
        };
        let Some((build_id, signature, dimension, slot)) = found else {
            return Ok(None);
        };
        let counts = {
            let mut guard = slot.lock().unwrap();
            guard
                .as_mut()
                .and_then(|store| store.counts().ok())
                .unwrap_or_default()
        };
        Ok(Some(BuildingStatus {
            build_id,
            signature,
            dimension,
            counts,
        }))
    }

    /// Close every index handle for the dataset (and any build) and block
    /// index operations until resume. Returns the number of handles closed.
    pub fn quiesce(&self, dataset: &str) -> usize {
        let mut slots: Vec<(String, Slot)> = Vec::new();
        {
            let _gate = self.open_gate.lock().unwrap();
            {
                let mut quiesced = self.quiesced.lock().unwrap();
                quiesced.insert(dataset.to_string());
            }
            if dataset_related(&self.active.lock().unwrap(), dataset) {
                self.deferred_rebuild
                    .lock()
                    .unwrap()
                    .insert(dataset.to_string());
            }
            for (name, entry) in self.entries.lock().unwrap().iter() {
                if related(name, dataset) {
                    slots.push((name.clone(), entry.slot.clone()));
                }
            }
            for ((name, _), build) in self.builds.lock().unwrap().iter() {
                if related(name, dataset) {
                    slots.push((name.clone(), build.entry.slot.clone()));
                }
            }
        }
        let mut closed = 0usize;
        for (_, slot) in slots {
            let mut guard = slot.lock().unwrap();
            if let Some(store) = guard.take() {
                let _ = store.close();
                closed += 1;
            }
        }
        closed
    }

    /// Clear the quiesce marker. Returns true when an interrupted build or a
    /// corrupt-index rebuild must be requeued after unlock. When a broader
    /// related quiesce marker remains, do not open or inspect the database.
    pub fn resume(&self, dataset: &str) -> bool {
        let mut quiesced = self.quiesced.lock().unwrap();
        quiesced.remove(dataset);
        let still_quiesced = dataset_related(&quiesced, dataset);
        drop(quiesced);
        if still_quiesced {
            // Preserve any pending deferred rebuild for the final resume of the
            // remaining quiesced ancestor/descendant.
            return false;
        }
        let deferred = {
            let mut set = self.deferred_rebuild.lock().unwrap();
            let had = set.iter().any(|entry| related(entry, dataset));
            set.retain(|entry| !related(entry, dataset));
            had
        };
        let corrupt = self
            .index_dir_if_exists(dataset)
            .ok()
            .flatten()
            .and_then(|dir| {
                self.entries
                    .lock()
                    .unwrap()
                    .get(dataset)
                    .map(|entry| entry.path.clone())
                    .or_else(|| Some(dir.join(CURRENT_DB)))
            })
            .and_then(|path| {
                if check_db_file(&path).ok()? {
                    SqliteVectorStore::open(&path, 0)
                        .ok()
                        .and_then(|mut store| store.get_meta("needs_rebuild").ok().flatten())
                } else {
                    None
                }
            })
            .as_deref()
            == Some("1");
        deferred || corrupt
    }

    /// Number of currently open SQLite handles (tests and diagnostics).
    pub fn open_handles(&self) -> usize {
        let mut count = 0;
        for entry in self.entries.lock().unwrap().values() {
            if entry.slot.lock().unwrap().is_some() {
                count += 1;
            }
        }
        for build in self.builds.lock().unwrap().values() {
            if build.entry.slot.lock().unwrap().is_some() {
                count += 1;
            }
        }
        count
    }

    /// Close every open handle (process shutdown / tests).
    pub fn close_all(&self) {
        let entries = self.entries.lock().unwrap();
        for entry in entries.values() {
            if let Some(store) = entry.slot.lock().unwrap().take() {
                let _ = store.close();
            }
        }
        let builds = self.builds.lock().unwrap();
        for build in builds.values() {
            if let Some(store) = build.entry.slot.lock().unwrap().take() {
                let _ = store.close();
            }
        }
    }

    pub fn chunk_cap(&self, settings: &IndexSettings) -> u64 {
        max_chunks_for_dimension(settings.dimension)
    }
}

fn related(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

fn dataset_related(set: &HashSet<String>, dataset: &str) -> bool {
    set.iter().any(|entry| related(entry, dataset))
}

fn check_db_file(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(format!(
            "refusing index database {}: not a regular file",
            path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat index database {}: {e}", path.display())),
    }
}

fn move_corrupt_aside(path: &Path) -> Result<PathBuf, String> {
    let stamp = chrono::Utc::now().timestamp();
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut target = parent.join(format!("index.sqlite.corrupt-{stamp}"));
    let mut attempt = 1;
    while target.exists() {
        target = parent.join(format!("index.sqlite.corrupt-{stamp}-{attempt}"));
        attempt += 1;
    }
    std::fs::rename(path, &target).map_err(|e| format!("moving corrupt index aside: {e}"))?;
    for suffix in ["-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", path.display()));
        if from.exists() {
            let to = PathBuf::from(format!("{}{suffix}", target.display()));
            let _ = std::fs::rename(from, to);
        }
    }
    Ok(target)
}

fn remove_db_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(PathBuf::from(format!("{}{suffix}", path.display())));
    }
}

fn rename_db_files(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::rename(from, to).map_err(|e| format!("swapping index build into place: {e}"))?;
    for suffix in ["-wal", "-shm"] {
        let from_side = PathBuf::from(format!("{}{suffix}", from.display()));
        let to_side = PathBuf::from(format!("{}{suffix}", to.display()));
        if from_side.exists() {
            std::fs::rename(&from_side, &to_side)
                .map_err(|e| format!("swapping index sidecar into place: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    fn test_manager(root: &Path) -> IndexManager {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        IndexManager::new(root.to_path_buf(), uid, gid)
    }

    #[test]
    fn index_dir_operations_refuse_a_symlinked_naslos_or_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tank/docs");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join(CURRENT_DB), b"outside-db").unwrap();
        std::fs::create_dir(root.join(".naslos")).unwrap();
        symlink(&outside, root.join(".naslos/index")).unwrap();
        let manager = test_manager(dir.path());

        assert!(
            manager.index_dir_if_exists("tank/docs").is_err(),
            "a symlinked .naslos/index must be refused"
        );
        assert!(manager.status("tank/docs").is_err());
        assert!(manager.delete_index("tank/docs").is_err());
        assert!(!manager.resume("tank/docs"));
        assert!(manager.ensure_index_dir("tank/docs").is_err());
        assert_eq!(
            std::fs::read(outside.join(CURRENT_DB)).unwrap(),
            b"outside-db",
            "refused operations must not touch the symlink target"
        );

        // A symlinked .naslos itself is refused as well.
        let root2 = dir.path().join("tank/other");
        std::fs::create_dir_all(&root2).unwrap();
        symlink(&outside, root2.join(".naslos")).unwrap();
        assert!(manager.index_dir_if_exists("tank/other").is_err());
        assert!(manager.status("tank/other").is_err());
        let _ = manager.resume("tank/other");
        assert_eq!(
            std::fs::read(outside.join(CURRENT_DB)).unwrap(),
            b"outside-db"
        );
    }

    #[tokio::test]
    async fn quiesce_drain_waits_for_active_walk_and_read_guards() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tank/docs")).unwrap();
        let manager = test_manager(dir.path());
        let guard = manager.begin_activity("tank/docs").await.unwrap();
        manager.quiesce("tank/docs");
        assert!(manager.begin_activity("tank/docs").await.is_err());

        let drain_manager = manager.clone();
        let mut drain = tokio::spawn(async move {
            drain_manager.drain_activity("tank/docs").await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !drain.is_finished(),
            "drain must wait for the active index guard"
        );
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), &mut drain)
            .await
            .expect("drain finishes once the guard is dropped")
            .unwrap();
    }

    #[test]
    fn resume_does_not_clear_an_ancestor_quiesce_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tank/docs")).unwrap();
        let manager = test_manager(dir.path());
        manager.quiesce("tank");
        assert!(!manager.resume("tank/docs"));
        assert!(
            manager.is_quiesced("tank/docs"),
            "resuming a child must not clear the parent quiesce"
        );
        assert!(manager.is_quiesced("tank"));
    }

    #[test]
    fn resume_preserves_a_deferred_rebuild_until_the_final_related_resume() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tank/docs")).unwrap();
        let manager = test_manager(dir.path());
        manager.quiesce("tank");
        manager.quiesce("tank/docs");
        manager
            .deferred_rebuild
            .lock()
            .unwrap()
            .insert("tank/docs".to_string());

        assert!(
            !manager.resume("tank/docs"),
            "a remaining parent quiesce must not report a deferred rebuild"
        );
        assert!(manager
            .deferred_rebuild
            .lock()
            .unwrap()
            .contains("tank/docs"));
        assert!(manager.is_quiesced("tank/docs"));

        assert!(
            manager.resume("tank"),
            "the final resume must consume and report the deferred rebuild"
        );
        assert!(manager.deferred_rebuild.lock().unwrap().is_empty());
        assert!(!manager.is_quiesced("tank"));
    }
}
