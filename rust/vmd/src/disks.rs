//! VM disk import/export (FR-VMT-14).
//!
//! Import converts a library file (`<pool>/vms/isos/<file>`, uploaded through
//! the existing chunked-upload path) into a VM's `disk.qcow2` with
//! `qemu-img convert`. Export converts a stopped VM's disk into a downloadable
//! qcow2/raw stream. Both use a fixed format allow-list: the source format is
//! detected by `qemu-img info`, never supplied by the caller, and a source
//! with a backing file is refused (it would pull an external chain into the
//! guest). Every path is confined to the VM/image directories and every
//! command is argv-only, so no shell string is ever built.

use crate::model::{
    library_path, qemu_img_binary, valid_library_name, valid_pool_component, vm_dir,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Source formats the importer accepts. `vdi` is in the spec's allow-list even
/// though the UI does not advertise it; a fixed list is what matters.
pub const IMPORT_FORMATS: [&str; 5] = ["qcow2", "raw", "vmdk", "vdi", "vhdx"];

/// Output formats the exporter accepts (the VM's on-disk format choices).
pub const EXPORT_FORMATS: [&str; 2] = ["qcow2", "raw"];

/// `qemu-img info` is a metadata read; a hung probe means a corrupt image.
const INFO_TIMEOUT: Duration = Duration::from_secs(60);
/// A conversion is bounded: a stuck or hostile image must not wedge vmd.
const CONVERT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The subset of `qemu-img info --output=json` the importer relies on.
#[derive(Debug, Deserialize)]
struct RawInfo {
    format: String,
    #[serde(rename = "virtual-size", default)]
    virtual_size: u64,
    /// Allocated bytes (how much the file really uses); the destination's
    /// rough size after conversion. Optional (`qemu-img` always emits it).
    #[serde(rename = "actual-size", default)]
    actual_size: u64,
    /// Present when the image references an external backing chain.
    #[serde(rename = "backing-filename", default)]
    backing_filename: Option<String>,
    /// Present when the backing file cannot be opened (also a refusal).
    #[serde(rename = "backing-filename-format", default)]
    backing_filename_format: Option<String>,
}

/// A validated source image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub format: String,
    pub virtual_size: u64,
    /// Allocated bytes of the source (a good estimate of the converted size).
    pub actual_size: u64,
}

/// Parse and validate `qemu-img info --output=json`. Rejects a backing file
/// (even an unreadable one: `backing-filename-format` alone is enough to let
/// an external chain leak into the guest) and any format outside the
/// allow-list.
pub fn parse_qemu_img_info(json: &str) -> Result<SourceInfo, String> {
    let raw: RawInfo =
        serde_json::from_str(json).map_err(|e| format!("parsing qemu-img info: {e}"))?;
    if raw.backing_filename.is_some() || raw.backing_filename_format.is_some() {
        return Err(
            "the source image has a backing file; flatten it with `qemu-img convert` before importing"
                .to_string(),
        );
    }
    if !IMPORT_FORMATS.contains(&raw.format.as_str()) {
        return Err(format!(
            "the source image format {:?} is not supported (allowed: {})",
            raw.format,
            IMPORT_FORMATS.join(", ")
        ));
    }
    if raw.virtual_size == 0 {
        return Err("the source image reports a zero virtual size".to_string());
    }
    Ok(SourceInfo {
        format: raw.format,
        virtual_size: raw.virtual_size,
        // Fall back to the virtual size when `actual-size` is absent so the
        // space preflight is never optimistic.
        actual_size: if raw.actual_size == 0 {
            raw.virtual_size
        } else {
            raw.actual_size
        },
    })
}

/// Refuse a path that exists as a symlink (or is not a regular file) so a
/// share-writable dataset cannot redirect qemu-img outside the pool. Returns
/// whether a regular file exists.
async fn refuse_symlink(path: &Path, what: &str) -> Result<bool, String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to follow the symlink at {}: {what} must be a regular file",
            path.display()
        )),
        Ok(meta) if !meta.is_file() => Err(format!(
            "{} exists but is not a regular file",
            path.display()
        )),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("checking {}: {e}", path.display())),
    }
}

fn on_disk_format(format: &str) -> Result<&'static str, String> {
    match format {
        "qcow2" => Ok("qcow2"),
        "raw" => Ok("raw"),
        other => Err(format!(
            "output format {other:?} is not supported (allowed: {})",
            EXPORT_FORMATS.join(", ")
        )),
    }
}

/// Free bytes available to the VM dataset, from `statvfs` (ZFS reports the
/// dataset's remaining quota/available space here). Staging needs roughly the
/// converted file's size on top of the existing `disk.qcow2`, so a dataset
/// whose quota equals the disk size can run out during a replace-import or an
/// export; the preflight turns that into a clear error instead of a
/// half-finished `qemu-img` and a confusing ENOSPC.
async fn free_bytes(dir: &Path) -> Result<u64, String> {
    let dir = dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| "the dataset path contains a NUL byte".to_string())?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a valid NUL-terminated path and `stat` is a valid,
        // uniquely-owned statvfs buffer for the duration of the call.
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return Err(format!(
                "reading free space for {}: {}",
                dir.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    })
    .await
    .map_err(|e| format!("the free-space probe panicked: {e}"))?;
    result
}

/// Allocated bytes of a file (`st_blocks * 512`), not its apparent size.
/// A raw-format VM disk has `st_size` == the declared size but may allocate
/// almost nothing; the preflight must use the allocation, not `len()`.
async fn allocated_bytes(path: &Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map(|meta| {
            use std::os::unix::fs::MetadataExt;
            meta.blocks().saturating_mul(512)
        })
        .unwrap_or(0)
}

/// A VM dataset directory that must be a real directory (not a symlink).
async fn vm_dataset_dir(root: &Path, pool: &str, name: &str) -> Result<PathBuf, String> {
    let dir = vm_dir(root, pool, name);
    match tokio::fs::symlink_metadata(&dir).await {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to use the symlink at {}: the VM dataset directory must be a real directory",
            dir.display()
        )),
        Ok(meta) if meta.is_dir() => Ok(dir),
        Ok(_) => Err(format!("{} exists but is not a directory", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("the VM dataset {} does not exist", dir.display()))
        }
        Err(e) => Err(format!("checking {}: {e}", dir.display())),
    }
}

/// A unique staging path inside `dir` (`.import-<name>-<pid>-<nanos>`). The
/// name never ends in `.part` and starts with a dot, so it cannot collide with
/// a library upload.
fn staging_path(dir: &Path, kind: &str, name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(".{kind}-{name}-{}-{nanos}.tmp", std::process::id()))
}

/// Remove a staging file, ignoring "not found".
async fn cleanup(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

/// fsync a converted staging file so the rename cannot make a truncated
/// inode durable while the previous disk is already unlinked. A sync failure
/// is a failed conversion (FR-VMT-14).
async fn sync_file(path: &Path) -> Result<(), String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("opening the converted file to sync it: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("syncing the converted file: {e}"))
}

/// fsync a directory so the rename itself is durable, not just the file
/// contents. Best-effort on filesystems that refuse directory fsync.
async fn sync_dir(path: &Path) -> Result<(), String> {
    let dir = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| "the dataset path contains a NUL byte".to_string())?;
        // SAFETY: `c` is a valid NUL-terminated path; open returns a fresh fd
        // owned here, and both calls are plain syscalls.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        if fd < 0 {
            return Err(format!(
                "opening the dataset directory to sync it: {}",
                std::io::Error::last_os_error()
            ));
        }
        let result = unsafe { libc::fsync(fd) };
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        if result != 0 {
            return Err(format!("syncing the dataset directory: {error}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("the directory sync panicked: {e}"))?
}

async fn run_qemu_img(args: &[String], timeout: Duration, what: &str) -> Result<String, String> {
    let output = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(qemu_img_binary())
            .args(args)
            .output(),
    )
    .await
    .map_err(|_| format!("{what} timed out after {}s", timeout.as_secs()))?
    .map_err(|e| format!("running qemu-img for {what}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Probe a source image and validate it against the declared disk size.
///
/// `max_bytes` is the declared disk size in bytes: the source's *virtual*
/// size may not exceed it, so a sparse image cannot smuggle more capacity than
/// the dataset quota (== declared size) allows.
pub async fn probe_source(path: &Path, max_bytes: u64) -> Result<SourceInfo, String> {
    refuse_symlink(path, "the source image").await?;
    let args = vec![
        "info".to_string(),
        "--output=json".to_string(),
        path.display().to_string(),
    ];
    let json = run_qemu_img(&args, INFO_TIMEOUT, "probing the source image").await?;
    let info = parse_qemu_img_info(&json)?;
    if info.virtual_size > max_bytes {
        return Err(format!(
            "the source image's virtual size ({} GiB) exceeds the disk's declared size ({} GiB)",
            info.virtual_size.div_ceil(1 << 30),
            max_bytes.div_ceil(1 << 30)
        ));
    }
    Ok(info)
}

/// Import a library image into a VM's disk.
///
/// `source` is a library reference (`isos/<file>`); `confirm_overwrite` must be
/// true to replace an existing disk. The destination is written to a staging
/// file in the VM dataset and renamed into place only after a successful
/// conversion, so a failed import leaves `disk.qcow2` untouched.
pub async fn import_disk(
    root: &Path,
    pool: &str,
    name: &str,
    source: &str,
    declared_gb: u32,
    disk_format: crate::model::DiskFormat,
    confirm_overwrite: bool,
) -> Result<u64, String> {
    if !valid_pool_component(pool) {
        return Err(format!("pool {pool:?} is not a valid dataset component"));
    }
    crate::model::validate_name(name)?;
    let bare = crate::model::library_file(source).map_err(|e| format!("source {e}"))?;
    if !valid_library_name(&bare) {
        return Err(format!("{bare:?} is not a valid library file name"));
    }
    let dir = vm_dataset_dir(root, pool, name).await?;
    let src = library_path(root, pool, &bare);
    let max_bytes = u64::from(declared_gb) * (1 << 30);
    let info = probe_source(&src, max_bytes).await?;

    let disk = dir.join("disk.qcow2");
    let exists = refuse_symlink(&disk, "the VM disk").await?;
    if exists && !confirm_overwrite {
        return Err(format!(
            "VM {name:?} already has a disk; pass confirm={name} to replace it"
        ));
    }
    let out_format = match disk_format {
        crate::model::DiskFormat::Qcow2 => "qcow2",
        crate::model::DiskFormat::Raw => "raw",
    };
    // Space preflight: the staged conversion is written inside the VM dataset
    // (a rename across ZFS datasets is EXDEV, so staging must share the
    // destination dataset), and that dataset's quota is the declared disk
    // size. `free` from `statvfs` is the dataset's *remaining* quota, so the
    // existing `disk.qcow2` (a replace-import) is already accounted for and
    // must not be added again. Refuse only when the converted copy cannot fit
    // (`actual-size` is a good estimate of the output); a source that fills
    // its declared disk is still importable when the copy fits the remainder.
    let free = free_bytes(&dir).await?;
    if info.actual_size > free {
        return Err(format!(
            "not enough free space in the VM dataset to import: the conversion needs about {} GiB but only {} GiB is free in the {} GiB dataset (the existing disk already occupies part of the quota). Import a smaller image or recreate the VM with a larger disk",
            info.actual_size.div_ceil(1 << 30),
            free.div_ceil(1 << 30),
            declared_gb
        ));
    }
    let staging = staging_path(&dir, "import", name);
    let args = vec![
        "convert".to_string(),
        "-f".to_string(),
        info.format.clone(),
        "-O".to_string(),
        out_format.to_string(),
        src.display().to_string(),
        staging.display().to_string(),
    ];
    if let Err(e) = run_qemu_img(&args, CONVERT_TIMEOUT, "converting the source image").await {
        cleanup(&staging).await;
        return Err(e);
    }
    // Durability: the converted data must be on disk before the rename makes
    // it the live disk, or a crash can leave disk.qcow2 pointing at a
    // truncated inode with the previous disk already replaced.
    if let Err(e) = sync_file(&staging).await {
        cleanup(&staging).await;
        return Err(e);
    }
    let size = match tokio::fs::metadata(&staging).await {
        Ok(meta) => meta.len(),
        Err(e) => {
            cleanup(&staging).await;
            return Err(format!("reading the converted disk: {e}"));
        }
    };
    if let Err(e) = tokio::fs::rename(&staging, &disk).await {
        cleanup(&staging).await;
        return Err(format!("installing the converted disk: {e}"));
    }
    if let Err(e) = sync_dir(&dir).await {
        // The rename already happened; report it but the disk is installed.
        tracing::warn!("import for VM {name}: {e}");
    }
    Ok(size)
}

/// An export that owns its staging file: dropping the stream (end of transfer,
/// client disconnect) removes the temporary copy.
struct ExportGuard {
    path: Option<PathBuf>,
}

impl Drop for ExportGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            // Blocking unlink in Drop is fine: the file is local to the VM
            // dataset and the guard runs once per completed/aborted export.
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Convert a stopped VM's disk into `format` (`qcow2`/`raw`) and return a byte
/// stream of the file plus its length. The staging copy is deleted when the
/// stream ends or is dropped.
///
/// The caller MUST have verified the VM is stopped; this function does not see
/// the supervisor state.
pub async fn export_disk(
    root: &Path,
    pool: &str,
    name: &str,
    format: &str,
) -> Result<
    (
        u64,
        futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>,
    ),
    String,
> {
    if !valid_pool_component(pool) {
        return Err(format!("pool {pool:?} is not a valid dataset component"));
    }
    crate::model::validate_name(name)?;
    let out_format = on_disk_format(format)?;
    let dir = vm_dataset_dir(root, pool, name).await?;
    let disk = dir.join("disk.qcow2");
    if !refuse_symlink(&disk, "the VM disk").await? {
        return Err(format!("VM {name:?} has no disk to export"));
    }
    // Space preflight: `free` is the dataset's remaining quota, already
    // excluding the existing disk, so compare the copy against it directly.
    // Use the disk's *allocated* bytes (`st_blocks`), not `st_size`: a
    // raw-format VM disk has `st_size` == the whole declared size but may
    // allocate almost nothing, and requiring that would reject every export.
    let disk_bytes = allocated_bytes(&disk).await;
    let free = free_bytes(&dir).await?;
    if disk_bytes > free {
        return Err(format!(
            "not enough free space in the VM dataset to export: the copy needs about {} GiB but only {} GiB is free (the disk already occupies part of the quota). The dataset quota equals the virtual disk size; export after freeing space, or recreate the VM with a larger disk",
            disk_bytes.div_ceil(1 << 30),
            free.div_ceil(1 << 30)
        ));
    }
    let staging = staging_path(&dir, "export", name);
    let args = vec![
        "convert".to_string(),
        "-O".to_string(),
        out_format.to_string(),
        disk.display().to_string(),
        staging.display().to_string(),
    ];
    if let Err(e) = run_qemu_img(&args, CONVERT_TIMEOUT, "converting the disk for export").await {
        cleanup(&staging).await;
        return Err(e);
    }
    // Flush the converted copy before streaming it: the bytes read below must
    // be the durable ones.
    if let Err(e) = sync_file(&staging).await {
        cleanup(&staging).await;
        return Err(e);
    }
    let file = match tokio::fs::File::open(&staging).await {
        Ok(file) => file,
        Err(e) => {
            cleanup(&staging).await;
            return Err(format!("opening the exported disk: {e}"));
        }
    };
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    // A copy of the staging path for the guard, and the file reader for the
    // stream. The guard is moved into the stream state, so a dropped response
    // body also removes the temporary file.
    let guard = ExportGuard {
        path: Some(staging),
    };
    let reader = tokio_util::io::ReaderStream::new(file);
    use futures::StreamExt;
    let stream = futures::stream::unfold((reader, guard), |(mut reader, guard)| async move {
        reader.next().await.map(|item| (item, (reader, guard)))
    });
    Ok((size, stream.boxed()))
}

/// Remove orphaned export/import staging files older than one hour. A crashed
/// export leaves a `.export-*.tmp` behind; a new export sweeps it so the VM
/// dataset cannot silently fill with stale copies.
pub async fn sweep_staging(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let now = std::time::SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(".export-") || name.starts_with(".import-"))
            || !name.ends_with(".tmp")
        {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if old {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = r#"{
        "virtual-size": 42949672960,
        "filename": "/var/mnt/tank/vms/isos/base.qcow2",
        "format": "qcow2",
        "actual-size": 1234,
        "dirty-flag": false
    }"#;

    #[test]
    fn a_plain_qcow2_is_accepted() {
        let info = parse_qemu_img_info(PLAIN).unwrap();
        assert_eq!(info.format, "qcow2");
        assert_eq!(info.virtual_size, 42_949_672_960);
    }

    #[test]
    fn every_allowlisted_input_format_parses() {
        for format in IMPORT_FORMATS {
            let json =
                format!(r#"{{"format":"{format}","virtual-size":1048576,"actual-size":1024}}"#);
            let info = parse_qemu_img_info(&json).unwrap();
            assert_eq!(info.format, format);
        }
    }

    #[test]
    fn a_backing_file_is_refused() {
        let json = r#"{
            "format": "qcow2",
            "virtual-size": 1048576,
            "backing-filename": "base.qcow2"
        }"#;
        let err = parse_qemu_img_info(json).unwrap_err();
        assert!(err.contains("backing file"), "{err}");

        // An unreadable backing file still exposes `backing-filename-format`.
        let json = r#"{
            "format": "qcow2",
            "virtual-size": 1048576,
            "backing-filename-format": "qcow2"
        }"#;
        assert!(parse_qemu_img_info(json).is_err());
    }

    #[test]
    fn a_format_outside_the_allow_list_is_refused() {
        for bad in ["qed", "parallels", "vpc", "bochs"] {
            let json = format!(r#"{{"format":"{bad}","virtual-size":1048576}}"#);
            let err = parse_qemu_img_info(&json).unwrap_err();
            assert!(err.contains("not supported"), "{bad}: {err}");
        }
    }

    #[test]
    fn actual_size_is_parsed_and_falls_back_to_virtual() {
        let info = parse_qemu_img_info(PLAIN).unwrap();
        assert_eq!(info.actual_size, 1234);
        // Missing `actual-size` falls back to virtual-size so the space
        // preflight is never optimistic.
        let no_actual = r#"{"format":"raw","virtual-size":1048576}"#;
        assert_eq!(parse_qemu_img_info(no_actual).unwrap().actual_size, 1048576);
    }

    #[test]
    fn a_zero_virtual_size_is_refused() {
        let json = r#"{"format":"raw","virtual-size":0}"#;
        assert!(parse_qemu_img_info(json).is_err());
    }

    #[test]
    fn malformed_json_is_a_clean_error() {
        let err = parse_qemu_img_info("not json").unwrap_err();
        assert!(err.contains("qemu-img info"), "{err}");
    }

    #[test]
    fn only_qcow2_and_raw_are_valid_output_formats() {
        assert_eq!(on_disk_format("qcow2").unwrap(), "qcow2");
        assert_eq!(on_disk_format("raw").unwrap(), "raw");
        for bad in ["vmdk", "../../etc/passwd", ""] {
            assert!(on_disk_format(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn staging_files_stay_inside_the_dataset_directory() {
        let dir = Path::new("/var/mnt/tank/vms/alpha");
        let path = staging_path(dir, "export", "alpha");
        assert_eq!(path.parent(), Some(dir));
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".export-alpha-"), "{name}");
        assert!(name.ends_with(".tmp"), "{name}");
        assert!(!name.contains('/'), "{name}");
    }

    // ---- Real qemu-img round-trips (skipped when qemu-img is absent) -----

    fn qemu_img_present() -> bool {
        std::process::Command::new("qemu-img")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn make_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("tank/vms/isos")).unwrap();
        std::fs::create_dir_all(root.path().join("tank/vms/alpha")).unwrap();
        root
    }

    fn qemu_img(args: &[&str]) {
        let status = std::process::Command::new("qemu-img")
            .args(args)
            .status()
            .expect("run qemu-img");
        assert!(status.success(), "qemu-img {args:?} failed");
    }

    #[tokio::test]
    async fn an_imported_qcow2_becomes_the_vm_disk() {
        if !qemu_img_present() {
            return;
        }
        let root = make_root();
        let src = root.path().join("tank/vms/isos/base.qcow2");
        qemu_img(&["create", "-f", "qcow2", src.to_str().unwrap(), "64M"]);
        // The VM dataset has no disk yet: import installs disk.qcow2.
        let size = import_disk(
            root.path(),
            "tank",
            "alpha",
            "isos/base.qcow2",
            1,
            crate::model::DiskFormat::Qcow2,
            false,
        )
        .await
        .unwrap();
        assert!(size > 0);
        let disk = root.path().join("tank/vms/alpha/disk.qcow2");
        assert!(disk.is_file());
        // No staging file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(root.path().join("tank/vms/alpha"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "staging files must be removed");

        // A second import without confirm is refused, leaving the disk intact.
        let err = import_disk(
            root.path(),
            "tank",
            "alpha",
            "isos/base.qcow2",
            1,
            crate::model::DiskFormat::Qcow2,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("already has a disk"), "{err}");
    }

    #[tokio::test]
    async fn importing_a_backing_chain_is_refused() {
        if !qemu_img_present() {
            return;
        }
        let root = make_root();
        let base = root.path().join("tank/vms/isos/base.qcow2");
        qemu_img(&["create", "-f", "qcow2", base.to_str().unwrap(), "64M"]);
        let overlay = root.path().join("tank/vms/isos/overlay.qcow2");
        qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-b",
            base.to_str().unwrap(),
            "-F",
            "qcow2",
            overlay.to_str().unwrap(),
            "64M",
        ]);
        let err = import_disk(
            root.path(),
            "tank",
            "alpha",
            "isos/overlay.qcow2",
            1,
            crate::model::DiskFormat::Qcow2,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("backing file"), "{err}");
        assert!(
            !root.path().join("tank/vms/alpha/disk.qcow2").exists(),
            "a refused import must not create a disk"
        );
    }

    #[tokio::test]
    async fn an_oversize_virtual_disk_is_refused() {
        if !qemu_img_present() {
            return;
        }
        let root = make_root();
        let src = root.path().join("tank/vms/isos/big.qcow2");
        // 2 GiB virtual against a 1 GiB declaration.
        qemu_img(&["create", "-f", "qcow2", src.to_str().unwrap(), "2G"]);
        let err = import_disk(
            root.path(),
            "tank",
            "alpha",
            "isos/big.qcow2",
            1,
            crate::model::DiskFormat::Qcow2,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("exceeds the disk"), "{err}");
    }

    #[tokio::test]
    async fn exporting_a_stopped_disk_streams_and_cleans_up() {
        use futures::StreamExt;
        if !qemu_img_present() {
            return;
        }
        let root = make_root();
        let disk = root.path().join("tank/vms/alpha/disk.qcow2");
        qemu_img(&["create", "-f", "qcow2", disk.to_str().unwrap(), "16M"]);

        let (size, mut stream) = export_disk(root.path(), "tank", "alpha", "raw")
            .await
            .unwrap();
        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            total += chunk.unwrap().len() as u64;
        }
        assert!(total > 0);
        assert_eq!(total, size, "the reported length matches the stream");
        // Dropping the stream (after full consumption) removes the staging
        // copy: only disk.qcow2 remains.
        drop(stream);
        let leftovers: Vec<_> = std::fs::read_dir(root.path().join("tank/vms/alpha"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "the export copy must be removed");
    }

    #[tokio::test]
    async fn export_refuses_an_unsupported_format_or_a_missing_disk() {
        let root = make_root();
        let err = match export_disk(root.path(), "tank", "alpha", "vmdk").await {
            Ok(_) => panic!("an unsupported export format must be refused"),
            Err(e) => e,
        };
        assert!(err.contains("not supported"), "{err}");
        let err = match export_disk(root.path(), "tank", "alpha", "qcow2").await {
            Ok(_) => panic!("a VM without a disk cannot be exported"),
            Err(e) => e,
        };
        assert!(err.contains("no disk to export"), "{err}");
    }

    #[tokio::test]
    async fn allocated_bytes_uses_blocks_not_apparent_size() {
        // A sparse file has a large apparent size but (near) zero allocation;
        // the export preflight must see the allocation, or a raw-format VM
        // (st_size == declared size) could never be exported.
        let root = make_root();
        let path = root.path().join("tank/vms/alpha/sparse.qcow2");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(1 << 30).unwrap(); // 1 GiB apparent size, no data
        drop(file);
        let apparent = std::fs::metadata(&path).unwrap().len();
        let allocated = allocated_bytes(&path).await;
        assert_eq!(apparent, 1 << 30);
        assert!(
            allocated < apparent,
            "allocated {allocated} must be below the {apparent}-byte apparent size"
        );
    }

    #[tokio::test]
    async fn free_bytes_reports_a_positive_number_for_a_real_directory() {
        let root = make_root();
        let free = free_bytes(&root.path().join("tank/vms/alpha"))
            .await
            .unwrap();
        assert!(free > 0, "a real directory must report free space");
        // A missing directory is a clean error, not a panic.
        let err = free_bytes(&root.path().join("tank/vms/missing"))
            .await
            .unwrap_err();
        assert!(err.contains("free space"), "{err}");
    }

    #[tokio::test]
    async fn a_symlinked_source_is_refused() {
        let root = make_root();
        let outside = root.path().join("outside.qcow2");
        std::fs::write(&outside, b"not a real image").unwrap();
        std::os::unix::fs::symlink(&outside, root.path().join("tank/vms/isos/evil.qcow2")).unwrap();
        let err = import_disk(
            root.path(),
            "tank",
            "alpha",
            "isos/evil.qcow2",
            1,
            crate::model::DiskFormat::Qcow2,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
    }
}
