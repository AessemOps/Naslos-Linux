//! Descriptor-relative file operations for the file browser (FR-FILE-04/08-14).
//!
//! Every operation runs in the already-dropped user worker (or, in unit tests
//! with `in_process_ops`, in the test process) and resolves paths through
//! `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`. Symlinks are never followed,
//! nested datasets are never traversed, `.zfs`/`.naslos` user paths are
//! refused and every input path is normalised before use or audit.

use crate::path::{self, PathError};
use crate::zipstream::{ZipEntry, ZipStream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Upload chunk size (FR-FILE-10).
pub const UPLOAD_CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// Hidden upload-part prefix/suffix. The fixed length keeps the part name
/// inside NAME_MAX regardless of the destination file name.
pub const PART_PREFIX: &str = ".naslos-upload-";
pub const PART_SUFFIX: &str = ".part";
/// Hidden staging prefix used by copy/move jobs.
pub const STAGING_PREFIX: &str = ".naslos-copy-";
/// Trash metadata suffix.
pub const TRASH_META_SUFFIX: &str = ".json";
pub const TRASH_ENTRY_SUFFIX: &str = ".entry";
/// Days before a trashed item is purged (FR-FILE-13).
pub const TRASH_RETENTION_DAYS: u64 = 30;
/// Hours before a stale upload part is removed (FR-FILE-10).
pub const STALE_PART_HOURS: u64 = 24;

/// An operation failure with the HTTP status the broker/API should answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpError {
    pub status: u16,
    pub error: String,
}

impl OpError {
    pub fn new(status: u16, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
        }
    }
    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(400, m)
    }
    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(403, m)
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self::new(404, m)
    }
    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(409, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(500, m)
    }
    pub fn insufficient(m: impl Into<String>) -> Self {
        Self::new(507, m)
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}
impl std::error::Error for OpError {}

pub type OpResult<T> = Result<T, OpError>;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub path: String,
    /// `file`, `dir`, `symlink` or `other`.
    pub kind: String,
    pub size: u64,
    pub mtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default)]
    pub previewable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Strong validator derived from inode/size/mtime (internal and UI-safe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Device and inode of the bound entry (FR-LINK-05 share-link binding).
    #[serde(default)]
    pub device: u64,
    #[serde(default)]
    pub inode: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ListResponse {
    pub entries: Vec<Entry>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TrashItem {
    pub id: String,
    pub dataset: String,
    pub name: String,
    pub original_path: String,
    pub kind: String,
    pub size: u64,
    pub deleted_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UploadWriteResult {
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub source_removed: bool,
}

struct Ds {
    fd: OwnedFd,
    dev: u64,
}

fn open_ds(datasets_root: &Path, dataset: &str) -> OpResult<Ds> {
    let fd = path::open_dataset_root(datasets_root, dataset).map_err(map_path_err)?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_dir(&st) {
        return Err(OpError::bad_request(format!(
            "dataset {dataset:?} root is not a directory"
        )));
    }
    Ok(Ds {
        dev: st.st_dev as u64,
        fd,
    })
}

fn map_path_err(e: PathError) -> OpError {
    match e {
        PathError::Invalid(m) => OpError::bad_request(format!("invalid path: {m}")),
        PathError::Escape => OpError::bad_request("path escapes the dataset root"),
        PathError::Io { errno, .. } => errno_error(errno, "resolving path"),
    }
}

fn errno_error(errno: i32, context: &str) -> OpError {
    let message = io::Error::from_raw_os_error(errno).to_string();
    let status = match errno {
        libc::EACCES | libc::EPERM | libc::EROFS => 403,
        libc::ENOENT | libc::ENOTDIR => 404,
        libc::EEXIST | libc::ENOTEMPTY => 409,
        libc::ENOSPC | libc::EDQUOT => 507,
        libc::ELOOP | libc::EXDEV | libc::EINVAL | libc::ENAMETOOLONG | libc::EISDIR => 400,
        _ => 500,
    };
    let specific = match errno {
        libc::ELOOP => Some("symlinks are not followed"),
        libc::EXDEV => Some("path crosses a dataset boundary (nested datasets are separate roots)"),
        libc::ENOSPC | libc::EDQUOT => Some("insufficient storage space or quota"),
        _ => None,
    };
    let full = match specific {
        Some(s) => format!("{context}: {message} ({s})"),
        None => format!("{context}: {message}"),
    };
    OpError::new(status, full)
}

fn io_errno(e: io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

fn normalize(raw: &str) -> OpResult<String> {
    if raw.chars().any(char::is_control) {
        return Err(OpError::bad_request("path contains a control character"));
    }
    path::normalize_relative_path(raw).map_err(map_path_err)
}

/// Validate a single path component from a user request.
pub fn validate_component(name: &str) -> OpResult<()> {
    if name.is_empty() {
        return Err(OpError::bad_request("name is required"));
    }
    if name.len() > 255 {
        return Err(OpError::bad_request("name is longer than 255 bytes"));
    }
    if name == "." || name == ".." || name == ".zfs" || name == ".naslos" {
        return Err(OpError::bad_request("reserved or invalid name"));
    }
    if path::is_internal_temp_name(name) {
        return Err(OpError::bad_request("name is reserved for internal use"));
    }
    if name.contains('/') || name.contains('\\') || name.chars().any(char::is_control) {
        return Err(OpError::bad_request("name contains an invalid character"));
    }
    Ok(())
}

fn split_parent(normalized: &str) -> OpResult<(String, String)> {
    if normalized.is_empty() {
        return Err(OpError::bad_request(
            "a path inside the dataset is required",
        ));
    }
    let (parent, name) = match normalized.rsplit_once('/') {
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => (String::new(), normalized.to_string()),
    };
    validate_component(&name)?;
    Ok((parent, name))
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn open_dir_rel(ds: &Ds, rel: &str) -> OpResult<OwnedFd> {
    path::open_beneath(
        ds.fd.as_raw_fd(),
        rel,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
    )
    .map_err(map_path_err)
}

fn open_parent(ds: &Ds, parent: &str) -> OpResult<OwnedFd> {
    open_dir_rel(ds, parent)
}

fn fstat(fd: RawFd) -> OpResult<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0 {
        Ok(st)
    } else {
        Err(errno_error(io_errno(io::Error::last_os_error()), "stat"))
    }
}

fn fstatat_nofollow(dirfd: RawFd, name: &str) -> OpResult<libc::stat> {
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dirfd, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        Ok(st)
    } else {
        Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "stat entry",
        ))
    }
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}
fn is_regular(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}
fn is_symlink(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFLNK
}

fn kind_of(st: &libc::stat) -> &'static str {
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => "file",
        libc::S_IFDIR => "dir",
        libc::S_IFLNK => "symlink",
        _ => "other",
    }
}

fn etag_of(st: &libc::stat) -> String {
    format!(
        "\"{:x}-{:x}-{:x}-{:x}\"",
        st.st_dev,
        st.st_ino,
        st.st_size.max(0) as u64,
        (st.st_mtime as i128) * 1_000_000_000i128 + st.st_mtime_nsec as i128
    )
}

/// RFC 3339 UTC timestamp from a unix timestamp.
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn st_mtime_rfc3339(st: &libc::stat) -> String {
    rfc3339(st.st_mtime)
}

/// Wall clock in unix seconds (small helper kept here so all file timestamps
/// have one conversion path).
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Preview classification shared by list/stat and the preview handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewClass {
    /// Raster image/audio/video/PDF; inline with its own media type.
    Media(&'static str),
    /// Text: inline as `text/plain; charset=utf-8`.
    Text,
    /// HTML/SVG/unknown/binary: always download.
    Download,
}

fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    }
}

/// The MIME type we advertise for a file name, if it is on the preview
/// allowlist. HTML/SVG are deliberately mapped to `text/html`/`image/svg+xml`
/// for download metadata but `classify_preview` always classifies them as
/// `Download`.
pub fn mime_for(name: &str) -> Option<&'static str> {
    Some(match extension(name).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "tif" | "tiff" => "image/tiff",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "opus" => "audio/opus",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "pdf" => "application/pdf",
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "svg" | "svgz" => "image/svg+xml",
        "txt" | "md" | "markdown" | "csv" | "tsv" | "json" | "log" | "yaml" | "yml" | "toml"
        | "ini" | "conf" | "sh" | "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "css" | "xml" => {
            "text/plain"
        }
        _ => return None,
    })
}

/// FR-FILE-14: inline only raster images, audio, video, PDF and text served
/// as `text/plain`; HTML/SVG (and anything unknown) always download.
pub fn classify_preview(name: &str) -> PreviewClass {
    let ext = extension(name);
    if matches!(
        ext.as_str(),
        "html" | "htm" | "xhtml" | "svg" | "svgz" | "xml" | "js" | "jsx"
    ) {
        return PreviewClass::Download;
    }
    match mime_for(name) {
        Some(m) if m.starts_with("image/") && m != "image/svg+xml" => PreviewClass::Media(m),
        Some(m) if m.starts_with("audio/") => PreviewClass::Media(m),
        Some(m) if m.starts_with("video/") => PreviewClass::Media(m),
        Some("application/pdf") => PreviewClass::Media("application/pdf"),
        Some("text/plain") => PreviewClass::Text,
        _ => PreviewClass::Download,
    }
}

fn readlink_raw(dirfd: RawFd, name: &str) -> Option<Vec<u8>> {
    let c = CString::new(name).ok()?;
    let mut cap = 256usize;
    loop {
        let mut buf = vec![0u8; cap];
        let n = unsafe {
            libc::readlinkat(
                dirfd,
                c.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
            )
        };
        if n < 0 {
            return None;
        }
        let n = n as usize;
        if n < cap || cap >= 65536 {
            buf.truncate(n);
            return Some(buf);
        }
        cap = (cap * 2).min(65536);
    }
}

fn readlink_target(dirfd: RawFd, name: &str) -> Option<String> {
    readlink_raw(dirfd, name).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn entry_from_stat(
    dataset: &str,
    rel_path: &str,
    name: &str,
    st: &libc::stat,
    parent_fd: Option<RawFd>,
) -> Entry {
    let kind = kind_of(st);
    let target = if kind == "symlink" {
        parent_fd.and_then(|fd| readlink_target(fd, name))
    } else {
        None
    };
    let mime = mime_for(name).map(str::to_string);
    let previewable = kind == "file" && classify_preview(name) != PreviewClass::Download;
    Entry {
        name: name.to_string(),
        path: join_path(rel_path, name),
        kind: kind.to_string(),
        size: if kind == "file" {
            st.st_size.max(0) as u64
        } else {
            0
        },
        mtime: st_mtime_rfc3339(st),
        mime,
        previewable,
        target,
        etag: if kind == "file" || kind == "dir" {
            Some(etag_of(st))
        } else {
            None
        },
        device: st.st_dev,
        inode: st.st_ino,
    }
    .with_dataset_guard(dataset)
}

impl Entry {
    fn with_dataset_guard(self, _dataset: &str) -> Self {
        self
    }
}

fn read_dir_names(dirfd: RawFd) -> OpResult<Vec<Vec<u8>>> {
    let dup = unsafe { libc::dup(dirfd) };
    if dup < 0 {
        return Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "reading directory",
        ));
    }
    let dir = unsafe { libc::fdopendir(dup) };
    if dir.is_null() {
        let err = io_errno(io::Error::last_os_error());
        unsafe { libc::close(dup) };
        return Err(errno_error(err, "reading directory"));
    }
    let mut names = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            break;
        }
        let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }
            .to_bytes()
            .to_vec();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(bytes);
    }
    unsafe { libc::closedir(dir) };
    Ok(names)
}

/// Paged directory listing (FR-FILE-08). Hidden `.naslos`/`.zfs`, nested
/// datasets and non-UTF-8 names are omitted so every listed entry can be
/// addressed unambiguously through the JSON API.
pub fn list(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    offset: usize,
    limit: usize,
) -> OpResult<ListResponse> {
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    let dirfd = open_dir_rel(&ds, &rel)?;
    let dir_st = fstat(dirfd.as_raw_fd())?;
    let limit = limit.clamp(1, 1000);
    let mut entries = Vec::new();
    for raw_name in read_dir_names(dirfd.as_raw_fd())? {
        let Ok(name) = std::str::from_utf8(&raw_name) else {
            continue;
        };
        if name == ".zfs"
            || name == ".naslos"
            || path::is_internal_temp_name(name)
            || name.chars().any(char::is_control)
        {
            continue;
        }
        let st = match fstatat_nofollow(dirfd.as_raw_fd(), name) {
            Ok(st) => st,
            Err(_) => continue,
        };
        if st.st_dev as u64 != ds.dev || (is_dir(&st) && st.st_dev != dir_st.st_dev) {
            // Nested dataset mountpoint: listed as its own root, never here.
            continue;
        }
        entries.push(entry_from_stat(
            dataset,
            &rel,
            name,
            &st,
            Some(dirfd.as_raw_fd()),
        ));
    }
    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    let total = entries.len();
    let start = offset.min(total);
    let end = (start.saturating_add(limit)).min(total);
    Ok(ListResponse {
        entries: entries[start..end].to_vec(),
        total,
        offset,
        limit,
    })
}

pub fn stat_entry(datasets_root: &Path, dataset: &str, raw_path: &str) -> OpResult<Entry> {
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    if rel.is_empty() {
        let st = fstat(ds.fd.as_raw_fd())?;
        let name = dataset.rsplit('/').next().unwrap_or(dataset).to_string();
        return Ok(Entry {
            name,
            path: String::new(),
            kind: "dir".into(),
            size: 0,
            mtime: st_mtime_rfc3339(&st),
            mime: None,
            previewable: false,
            target: None,
            etag: Some(etag_of(&st)),
            device: st.st_dev,
            inode: st.st_ino,
        });
    }
    let (parent, name) = split_parent(&rel)?;
    let parent_fd = open_parent(&ds, &parent)?;
    let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name)?;
    if st.st_dev != ds.dev {
        return Err(OpError::bad_request(
            "nested datasets are separate roots and cannot be accessed through a parent",
        ));
    }
    Ok(entry_from_stat(
        dataset,
        &parent,
        &name,
        &st,
        Some(parent_fd.as_raw_fd()),
    ))
}

fn ensure_same_device(ds: &Ds, st: &libc::stat) -> OpResult<()> {
    if st.st_dev != ds.dev {
        return Err(OpError::bad_request(
            "nested datasets are separate roots and cannot be modified through a parent",
        ));
    }
    Ok(())
}

pub fn mkdir(datasets_root: &Path, dataset: &str, raw_parent: &str, name: &str) -> OpResult<()> {
    validate_component(name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let parent = normalize(raw_parent)?;
    let parent_fd = open_parent(&ds, &parent)?;
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c.as_ptr(), 0o770) } == 0 {
        Ok(())
    } else {
        Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "creating directory",
        ))
    }
}

fn renameat2(
    old_dir: RawFd,
    old_name: &str,
    new_dir: RawFd,
    new_name: &str,
    flags: u32,
) -> OpResult<()> {
    let old = CString::new(old_name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let new = CString::new(new_name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            old_dir,
            old.as_ptr(),
            new_dir,
            new.as_ptr(),
            flags as libc::c_uint,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "renaming entry",
        ))
    }
}

const RENAME_NOREPLACE: u32 = 1;

pub fn rename_in_place(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    new_name: &str,
) -> OpResult<()> {
    validate_component(new_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    let (parent, name) = split_parent(&rel)?;
    if name == new_name {
        return Ok(());
    }
    let parent_fd = open_parent(&ds, &parent)?;
    let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name)?;
    ensure_same_device(&ds, &st)?;
    renameat2(
        parent_fd.as_raw_fd(),
        &name,
        parent_fd.as_raw_fd(),
        new_name,
        RENAME_NOREPLACE,
    )
}

pub fn move_within_dataset(
    datasets_root: &Path,
    dataset: &str,
    raw_from: &str,
    raw_to: &str,
) -> OpResult<()> {
    let ds = open_ds(datasets_root, dataset)?;
    let from = normalize(raw_from)?;
    let to = normalize(raw_to)?;
    if from.is_empty() || to.is_empty() {
        return Err(OpError::bad_request("the dataset root cannot be moved"));
    }
    if from == to {
        return Ok(());
    }
    let (from_parent, from_name) = split_parent(&from)?;
    let (to_parent, to_name) = split_parent(&to)?;
    let from_fd = open_parent(&ds, &from_parent)?;
    let to_fd = open_parent(&ds, &to_parent)?;
    let st = fstatat_nofollow(from_fd.as_raw_fd(), &from_name)?;
    ensure_same_device(&ds, &st)?;
    if is_dir(&st) && (to == from || to.starts_with(&format!("{from}/"))) {
        return Err(OpError::bad_request(
            "a folder cannot be moved inside itself",
        ));
    }
    renameat2(
        from_fd.as_raw_fd(),
        &from_name,
        to_fd.as_raw_fd(),
        &to_name,
        RENAME_NOREPLACE,
    )
}

fn create_dir_at(parent: RawFd, name: &str) -> OpResult<()> {
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    if unsafe { libc::mkdirat(parent, c.as_ptr(), 0o770) } == 0 {
        Ok(())
    } else {
        Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "creating directory",
        ))
    }
}

fn openat2_child(parent: RawFd, name: &str, flags: i32, mode: u32) -> OpResult<OwnedFd> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name == ".zfs"
        || name == ".naslos"
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(OpError::bad_request("invalid path component"));
    }
    path::open_internal_beneath_mode(parent, name, flags, mode).map_err(map_path_err)
}

/// Recursively remove one entry relative to `parent`, never following
/// symlinks and working with raw (possibly non-UTF-8) directory entry names.
/// Children on a different device (nested datasets / mountpoints) are skipped.
fn remove_tree_at(parent: RawFd, name: &str) -> OpResult<()> {
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let parent_st = fstat(parent)?;
    remove_tree_cstr(parent, &c, parent_st.st_dev)
}

fn remove_tree_cstr(parent: RawFd, name: &CStr, root_dev: u64) -> OpResult<()> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(parent, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        let err = io_errno(io::Error::last_os_error());
        if err == libc::ENOENT {
            return Ok(());
        }
        return Err(errno_error(err, "stat entry for removal"));
    }
    if st.st_dev != root_dev {
        // Never descend into or delete across a nested dataset/mountpoint.
        return Ok(());
    }
    if is_dir(&st) {
        let child = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if child < 0 {
            return Err(errno_error(
                io_errno(io::Error::last_os_error()),
                "opening directory for removal",
            ));
        }
        let dirfd = unsafe { OwnedFd::from_raw_fd(child) };
        let names = read_dir_names(dirfd.as_raw_fd())?;
        for raw in names {
            let Ok(child_name) = CString::new(raw) else {
                continue;
            };
            remove_tree_cstr(dirfd.as_raw_fd(), &child_name, root_dev)?;
        }
        drop(dirfd);
        if unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            return Err(errno_error(
                io_errno(io::Error::last_os_error()),
                "removing directory",
            ));
        }
        Ok(())
    } else {
        if unsafe { libc::unlinkat(parent, name.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(errno_error(
                io_errno(io::Error::last_os_error()),
                "removing entry",
            ))
        }
    }
}

fn copy_file_between(
    src_parent: RawFd,
    src_name: &str,
    dst_parent: RawFd,
    dst_name: &str,
) -> OpResult<u64> {
    let src = openat2_child(src_parent, src_name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    let st = fstat(src.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::bad_request(format!(
            "{src_name:?} is not a regular file"
        )));
    }
    let dst = openat2_child(
        dst_parent,
        dst_name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o660,
    )?;
    let mut src_hasher = Sha256::new();
    let mut copied: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = unsafe {
            libc::read(
                src.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno_error(io_errno(err), "reading source file"));
        }
        if n == 0 {
            break;
        }
        let chunk = &buf[..n as usize];
        src_hasher.update(chunk);
        write_all_fd(dst.as_raw_fd(), chunk)?;
        copied += n as u64;
    }
    if unsafe { libc::fsync(dst.as_raw_fd()) } != 0 {
        let err = io_errno(io::Error::last_os_error());
        return Err(errno_error(err, "flushing copied file"));
    }
    drop(dst);
    // Verify the destination by reading it back and comparing the SHA-256.
    let src_digest = src_hasher.finalize();
    let check = openat2_child(dst_parent, dst_name, libc::O_RDONLY, 0)?;
    let mut dst_hasher = Sha256::new();
    let mut check_len: u64 = 0;
    loop {
        let n = unsafe {
            libc::read(
                check.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno_error(io_errno(err), "verifying copied file"));
        }
        if n == 0 {
            break;
        }
        dst_hasher.update(&buf[..n as usize]);
        check_len += n as u64;
    }
    let dst_digest = dst_hasher.finalize();
    if check_len != copied || dst_digest != src_digest {
        return Err(OpError::internal(format!(
            "copy verification failed for {src_name:?}"
        )));
    }
    Ok(copied)
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) -> OpResult<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno_error(io_errno(err), "writing file"));
        }
        if n == 0 {
            return Err(OpError::internal("short write"));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

fn copy_node(
    src_parent: RawFd,
    src_name: &str,
    dst_parent: RawFd,
    dst_name: &str,
    stats: &mut CopyResult,
) -> OpResult<()> {
    let st = fstatat_nofollow(src_parent, src_name)?;
    let ft = st.st_mode & libc::S_IFMT;
    match ft {
        libc::S_IFREG => {
            let n = copy_file_between(src_parent, src_name, dst_parent, dst_name)?;
            stats.bytes += n;
            stats.files += 1;
            Ok(())
        }
        libc::S_IFLNK => {
            let target = readlink_raw(src_parent, src_name)
                .ok_or_else(|| OpError::internal("cannot read symlink target"))?;
            let ct =
                CString::new(target).map_err(|_| OpError::bad_request("symlink target NUL"))?;
            let cn = CString::new(dst_name).map_err(|_| OpError::bad_request("name NUL"))?;
            if unsafe { libc::symlinkat(ct.as_ptr(), dst_parent, cn.as_ptr()) } != 0 {
                return Err(errno_error(
                    io_errno(io::Error::last_os_error()),
                    "creating symlink",
                ));
            }
            stats.files += 1;
            Ok(())
        }
        libc::S_IFDIR => {
            create_dir_at(dst_parent, dst_name)?;
            let src_dir =
                openat2_child(src_parent, src_name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            let dst_dir =
                openat2_child(dst_parent, dst_name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            for raw in read_dir_names(src_dir.as_raw_fd())? {
                let name = std::str::from_utf8(&raw).map_err(|_| {
                    OpError::bad_request(
                        "a non-UTF-8 filename cannot be copied through the web file API",
                    )
                })?;
                if name == ".zfs" || name == ".naslos" || path::is_internal_temp_name(name) {
                    continue;
                }
                copy_node(src_dir.as_raw_fd(), name, dst_dir.as_raw_fd(), name, stats)?;
            }
            stats.dirs += 1;
            Ok(())
        }
        _ => Err(OpError::bad_request(format!(
            "{src_name:?} has an unsupported special file type"
        ))),
    }
}

/// Same-dataset synchronous copy: copy into a hidden staging entry in the
/// destination folder, verify each file, then rename without replacing.
pub fn copy_within_dataset(
    datasets_root: &Path,
    dataset: &str,
    raw_from: &str,
    raw_to: &str,
) -> OpResult<CopyResult> {
    let ds = open_ds(datasets_root, dataset)?;
    let from = normalize(raw_from)?;
    let to = normalize(raw_to)?;
    if from.is_empty() || to.is_empty() {
        return Err(OpError::bad_request("the dataset root cannot be copied"));
    }
    if from == to {
        return Err(OpError::conflict(
            "source and destination are the same path",
        ));
    }
    let (from_parent, from_name) = split_parent(&from)?;
    let (to_parent, to_name) = split_parent(&to)?;
    let from_fd = open_parent(&ds, &from_parent)?;
    let to_fd = open_parent(&ds, &to_parent)?;
    let st = fstatat_nofollow(from_fd.as_raw_fd(), &from_name)?;
    ensure_same_device(&ds, &st)?;
    if let Ok(existing) = fstatat_nofollow(to_fd.as_raw_fd(), &to_name) {
        let _ = existing;
        return Err(OpError::conflict("destination already exists"));
    }
    if is_dir(&st) && (to == from || to.starts_with(&format!("{from}/"))) {
        return Err(OpError::bad_request(
            "a folder cannot be copied inside itself",
        ));
    }
    // Random staging name in the destination folder so two per-identity
    // workers (or two users in a shared folder) can never collide or clean
    // each other's in-progress copy.
    let staging = format!("{}{}", STAGING_PREFIX, random_id());
    let result = (|| -> OpResult<CopyResult> {
        let mut stats = CopyResult::default();
        copy_node(
            from_fd.as_raw_fd(),
            &from_name,
            to_fd.as_raw_fd(),
            &staging,
            &mut stats,
        )?;
        renameat2(
            to_fd.as_raw_fd(),
            &staging,
            to_fd.as_raw_fd(),
            &to_name,
            RENAME_NOREPLACE,
        )?;
        if unsafe { libc::fsync(to_fd.as_raw_fd()) } != 0 {
            tracing::warn!("fsync destination directory after copy failed");
        }
        Ok(stats)
    })();
    if result.is_err() {
        let _ = remove_tree_at(to_fd.as_raw_fd(), &staging);
    }
    result
}

/// Recursively verify that a source tree contains no nested mountpoint
/// (`st_dev` different from the dataset root). A cross-dataset move must refuse
/// up front rather than commit the destination and then partially empty the
/// source when `remove_tree` skips a nested dataset.
fn ensure_tree_has_no_nested_mount(parent: RawFd, name: &str, root_dev: u64) -> OpResult<()> {
    let st = fstatat_nofollow(parent, name)?;
    if st.st_dev != root_dev {
        return Err(OpError::conflict(
            "cannot move an entry that contains a nested dataset or mountpoint",
        ));
    }
    if !is_dir(&st) {
        return Ok(());
    }
    let dir = openat2_child(
        parent,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )?;
    for raw in read_dir_names(dir.as_raw_fd())? {
        let child = std::str::from_utf8(&raw).map_err(|_| {
            OpError::bad_request("a non-UTF-8 filename cannot be moved through the web file API")
        })?;
        if child == ".zfs" || child == ".naslos" || path::is_internal_temp_name(child) {
            continue;
        }
        ensure_tree_has_no_nested_mount(dir.as_raw_fd(), child, root_dev)?;
    }
    Ok(())
}

/// Cross-dataset copy/move job body. Copies into `staging_name` in the
/// destination folder, verifies every file, renames into `to_name` without
/// replacing, and only then (for a move) deletes the source.
#[allow(clippy::too_many_arguments)]
pub fn copy_between_datasets(
    datasets_root: &Path,
    from_dataset: &str,
    raw_from: &str,
    to_dataset: &str,
    raw_to_dir: &str,
    to_name: &str,
    staging_name: &str,
    move_source: bool,
) -> OpResult<CopyResult> {
    validate_component(to_name)?;
    validate_staging_name(staging_name)?;
    let src_ds = open_ds(datasets_root, from_dataset)?;
    let dst_ds = open_ds(datasets_root, to_dataset)?;
    let from = normalize(raw_from)?;
    let to_dir = normalize(raw_to_dir)?;
    if from.is_empty() {
        return Err(OpError::bad_request("the dataset root cannot be copied"));
    }
    let (from_parent, from_name) = split_parent(&from)?;
    let from_fd = open_parent(&src_ds, &from_parent)?;
    let src_st = fstatat_nofollow(from_fd.as_raw_fd(), &from_name)?;
    ensure_same_device(&src_ds, &src_st)?;
    if move_source {
        ensure_tree_has_no_nested_mount(from_fd.as_raw_fd(), &from_name, src_ds.dev)?;
    }
    let dst_fd = open_parent(&dst_ds, &to_dir)?;
    if fstatat_nofollow(dst_fd.as_raw_fd(), to_name).is_ok() {
        return Err(OpError::conflict("destination already exists"));
    }
    let result = (|| -> OpResult<CopyResult> {
        let mut stats = CopyResult::default();
        copy_node(
            from_fd.as_raw_fd(),
            &from_name,
            dst_fd.as_raw_fd(),
            staging_name,
            &mut stats,
        )?;
        renameat2(
            dst_fd.as_raw_fd(),
            staging_name,
            dst_fd.as_raw_fd(),
            to_name,
            RENAME_NOREPLACE,
        )?;
        if move_source {
            remove_tree_at(from_fd.as_raw_fd(), &from_name)?;
            stats.source_removed = true;
        }
        Ok(stats)
    })();
    if result.is_err() {
        let _ = remove_tree_at(dst_fd.as_raw_fd(), staging_name);
    }
    result
}

/// Clean up a hidden staging entry inside `raw_dir`.
pub fn remove_staging(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    staging_name: &str,
) -> OpResult<()> {
    validate_staging_name(staging_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    remove_tree_at(dir_fd.as_raw_fd(), staging_name)
}

fn getuid() -> u32 {
    unsafe { libc::geteuid() }
}

/// A `.part` file may only be resumed/written/committed by the uid that owns
/// it, even when another user shares the same directory after a broker restart.
fn check_part_owner(st: &libc::stat) -> OpResult<()> {
    if st.st_uid != getuid() {
        return Err(OpError::forbidden("upload part belongs to another user"));
    }
    Ok(())
}

fn open_user_trash(ds: &Ds, uid: u32) -> OpResult<Option<OwnedFd>> {
    let rel = format!(".naslos/trash/{uid}");
    match path::open_internal_beneath(ds.fd.as_raw_fd(), &rel, libc::O_RDONLY | libc::O_DIRECTORY) {
        Ok(fd) => {
            let st = fstat(fd.as_raw_fd())?;
            if !is_dir(&st) || st.st_uid != uid || st.st_dev as u64 != ds.dev {
                return Err(OpError::forbidden(
                    "trash directory ownership or device check failed",
                ));
            }
            Ok(Some(fd))
        }
        Err(PathError::Io {
            errno: libc::ENOENT,
            ..
        }) => Ok(None),
        Err(e) => Err(map_path_err(e)),
    }
}

/// Fill `out` from the kernel CSPRNG; on failure or a short read, fill every
/// remaining byte from a mixed fallback (never leaving zeroed tail bytes).
pub fn fill_random(out: &mut [u8]) {
    let mut filled = 0usize;
    while filled < out.len() {
        let n = unsafe {
            libc::getrandom(
                out[filled..].as_mut_ptr() as *mut libc::c_void,
                out.len() - filled,
                0,
            )
        };
        if n > 0 {
            filled += n as usize;
            continue;
        }
        if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
    if filled < out.len() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut state = nanos
            ^ ((std::process::id() as u64) << 32)
            ^ (unsafe { libc::getpid() as u64 }.rotate_left(17))
            ^ (&out as *const _ as u64);
        for byte in &mut out[filled..] {
            // splitmix64 step
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            *byte = z as u8;
        }
    }
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    fill_random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_all_file_at(dirfd: RawFd, name: &str, bytes: &[u8], mode: u32) -> OpResult<()> {
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            dirfd,
            c.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "creating metadata file",
        ));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    write_all_fd(fd.as_raw_fd(), bytes)
}

fn read_file_at(dirfd: RawFd, name: &str, limit: usize) -> OpResult<Vec<u8>> {
    let c = CString::new(name).map_err(|_| OpError::bad_request("name contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            dirfd,
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(errno_error(
            io_errno(io::Error::last_os_error()),
            "reading metadata file",
        ));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno_error(io_errno(err), "reading metadata file"));
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() > limit {
            return Err(OpError::internal("metadata file too large"));
        }
    }
    Ok(out)
}

fn unlink_ignore_missing(dirfd: RawFd, name: &str) {
    if let Ok(c) = CString::new(name) {
        unsafe {
            libc::unlinkat(dirfd, c.as_ptr(), 0);
        }
    }
}

/// Move one entry into `.naslos/trash/<uid>/` and record its original path.
/// If the rename is not permitted the error is returned; there is never a
/// fallback to permanent deletion (FR-FILE-13).
pub fn delete_to_trash(datasets_root: &Path, dataset: &str, raw_path: &str) -> OpResult<TrashItem> {
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    if rel.is_empty() {
        return Err(OpError::bad_request("the dataset root cannot be deleted"));
    }
    let (parent, name) = split_parent(&rel)?;
    let parent_fd = open_parent(&ds, &parent)?;
    let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name)?;
    ensure_same_device(&ds, &st)?;
    let uid = getuid();
    let trash = open_user_trash(&ds, uid)?.ok_or_else(|| {
        OpError::conflict("trash is not initialized for this user on this dataset")
    })?;
    let id = format!("t-{}", random_id());
    let item = TrashItem {
        id: id.clone(),
        dataset: dataset.to_string(),
        name: name.clone(),
        original_path: rel.clone(),
        kind: kind_of(&st).to_string(),
        size: if is_regular(&st) {
            st.st_size.max(0) as u64
        } else {
            0
        },
        deleted_at: rfc3339(now_unix()),
    };
    let meta_name = format!("{id}{TRASH_META_SUFFIX}");
    let entry_name = format!("{id}{TRASH_ENTRY_SUFFIX}");
    let meta = serde_json::to_vec(&item).map_err(|e| OpError::internal(e.to_string()))?;
    write_all_file_at(trash.as_raw_fd(), &meta_name, &meta, 0o600)?;
    if let Err(e) = renameat2(
        parent_fd.as_raw_fd(),
        &name,
        trash.as_raw_fd(),
        &entry_name,
        RENAME_NOREPLACE,
    ) {
        unlink_ignore_missing(trash.as_raw_fd(), &meta_name);
        return Err(OpError::new(
            e.status,
            format!("cannot move entry to trash: {}", e.error),
        ));
    }
    if unsafe { libc::fsync(trash.as_raw_fd()) } != 0 {
        tracing::warn!("fsync trash directory failed");
    }
    Ok(item)
}

pub fn list_trash(datasets_root: &Path, dataset: &str) -> OpResult<Vec<TrashItem>> {
    let ds = open_ds(datasets_root, dataset)?;
    let uid = getuid();
    let Some(trash) = open_user_trash(&ds, uid)? else {
        return Ok(Vec::new());
    };
    let mut items = Vec::new();
    for raw in read_dir_names(trash.as_raw_fd())? {
        let Ok(name) = std::str::from_utf8(&raw) else {
            continue;
        };
        let Some(id) = name.strip_suffix(TRASH_META_SUFFIX) else {
            continue;
        };
        if !valid_trash_id(id) {
            continue;
        }
        let Ok(bytes) = read_file_at(trash.as_raw_fd(), name, 1024 * 1024) else {
            continue;
        };
        let Ok(mut item) = serde_json::from_slice::<TrashItem>(&bytes) else {
            continue;
        };
        let entry = format!("{id}{TRASH_ENTRY_SUFFIX}");
        if fstatat_nofollow(trash.as_raw_fd(), &entry).is_err() {
            continue;
        }
        item.id = id.to_string();
        item.dataset = dataset.to_string();
        items.push(item);
    }
    items.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
    Ok(items)
}

fn valid_trash_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn restore_trash(datasets_root: &Path, dataset: &str, id: &str) -> OpResult<TrashItem> {
    if !valid_trash_id(id) {
        return Err(OpError::bad_request("invalid trash item id"));
    }
    let ds = open_ds(datasets_root, dataset)?;
    let uid = getuid();
    let Some(trash) = open_user_trash(&ds, uid)? else {
        return Err(OpError::not_found("trash item not found"));
    };
    let meta_name = format!("{id}{TRASH_META_SUFFIX}");
    let entry_name = format!("{id}{TRASH_ENTRY_SUFFIX}");
    let bytes = read_file_at(trash.as_raw_fd(), &meta_name, 1024 * 1024)?;
    let item: TrashItem = serde_json::from_slice(&bytes)
        .map_err(|_| OpError::internal("trash metadata is corrupt"))?;
    let original = normalize(&item.original_path)?;
    let (parent, name) = split_parent(&original)?;
    if fstatat_nofollow(trash.as_raw_fd(), &entry_name).is_err() {
        return Err(OpError::not_found("trash item not found"));
    }
    let dest_fd = open_parent(&ds, &parent).map_err(|e| {
        if e.status == 404 {
            OpError::conflict("the original folder no longer exists")
        } else {
            e
        }
    })?;
    renameat2(
        trash.as_raw_fd(),
        &entry_name,
        dest_fd.as_raw_fd(),
        &name,
        RENAME_NOREPLACE,
    )?;
    unlink_ignore_missing(trash.as_raw_fd(), &meta_name);
    Ok(TrashItem {
        id: id.to_string(),
        dataset: dataset.to_string(),
        name,
        original_path: original,
        ..item
    })
}

pub fn empty_trash(datasets_root: &Path, dataset: &str) -> OpResult<usize> {
    let ds = open_ds(datasets_root, dataset)?;
    let uid = getuid();
    let Some(trash) = open_user_trash(&ds, uid)? else {
        return Ok(0);
    };
    let trash_st = fstat(trash.as_raw_fd())?;
    let mut removed = 0;
    for raw in read_dir_names(trash.as_raw_fd())? {
        let Ok(name) = CString::new(raw) else {
            continue;
        };
        remove_tree_cstr(trash.as_raw_fd(), &name, trash_st.st_dev)?;
        removed += 1;
    }
    Ok(removed)
}

fn validate_staging_name(staging_name: &str) -> OpResult<()> {
    if !staging_name.starts_with(STAGING_PREFIX) {
        return Err(OpError::bad_request("invalid staging name"));
    }
    if staging_name.len() > 255 {
        return Err(OpError::bad_request("staging name too long"));
    }
    if staging_name.contains('/')
        || staging_name.contains('\\')
        || staging_name.chars().any(char::is_control)
    {
        return Err(OpError::bad_request("invalid staging name"));
    }
    Ok(())
}

fn validate_part_name(part_name: &str) -> OpResult<()> {
    if !part_name.starts_with(PART_PREFIX) || !part_name.ends_with(PART_SUFFIX) {
        return Err(OpError::bad_request("invalid upload part name"));
    }
    if part_name.len() > 255 {
        return Err(OpError::bad_request("upload part name too long"));
    }
    if part_name.contains('/') || part_name.contains('\\') || part_name.contains('\0') {
        return Err(OpError::bad_request("invalid upload part name"));
    }
    Ok(())
}

pub fn upload_create(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    part_name: &str,
) -> OpResult<UploadWriteResult> {
    validate_part_name(part_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    let fd = openat2_child(
        dir_fd.as_raw_fd(),
        part_name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o660,
    )?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::internal(
            "created upload part is not a regular file",
        ));
    }
    Ok(UploadWriteResult { offset: 0, size: 0 })
}

pub fn upload_resume(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    part_name: &str,
) -> OpResult<UploadWriteResult> {
    validate_part_name(part_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    let fd = openat2_child(
        dir_fd.as_raw_fd(),
        part_name,
        libc::O_RDONLY | libc::O_NONBLOCK,
        0,
    )?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::conflict("upload part is not a regular file"));
    }
    check_part_owner(&st)?;
    let size = st.st_size.max(0) as u64;
    Ok(UploadWriteResult { offset: size, size })
}

pub fn upload_write(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    part_name: &str,
    offset: u64,
    bytes: &[u8],
) -> OpResult<UploadWriteResult> {
    validate_part_name(part_name)?;
    if bytes.len() as u64 > UPLOAD_CHUNK_SIZE {
        return Err(OpError::new(
            413,
            format!("upload chunks must be {UPLOAD_CHUNK_SIZE} bytes or fewer"),
        ));
    }
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    let fd = openat2_child(
        dir_fd.as_raw_fd(),
        part_name,
        libc::O_WRONLY | libc::O_NONBLOCK,
        0,
    )?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::conflict("upload part is not a regular file"));
    }
    check_part_owner(&st)?;
    let size = st.st_size.max(0) as u64;
    if offset != size {
        return Err(OpError::conflict(format!(
            "offset mismatch: expected {size}, got {offset}"
        )));
    }
    let write_result = (|| -> OpResult<()> {
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::pwrite(
                    fd.as_raw_fd(),
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                    (offset as i64) + written as i64,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(errno_error(io_errno(err), "writing upload part"));
            }
            if n == 0 {
                return Err(OpError::internal("short write to upload part"));
            }
            written += n as usize;
        }
        Ok(())
    })();
    match write_result {
        Ok(()) => Ok(UploadWriteResult {
            offset,
            size: offset + bytes.len() as u64,
        }),
        Err(e) => {
            // A failed/full write must remove the partial data (FR-FILE-10/17).
            drop(fd);
            unlink_ignore_missing(dir_fd.as_raw_fd(), part_name);
            Err(OpError::new(
                e.status,
                format!(
                    "upload failed and the partial file was removed: {}",
                    e.error
                ),
            ))
        }
    }
}

pub fn upload_commit(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    name: &str,
    part_name: &str,
    overwrite: bool,
) -> OpResult<()> {
    validate_part_name(part_name)?;
    validate_component(name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    let fd = openat2_child(
        dir_fd.as_raw_fd(),
        part_name,
        libc::O_RDWR | libc::O_NONBLOCK,
        0,
    )?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::conflict("upload part is not a regular file"));
    }
    check_part_owner(&st)?;
    if unsafe { libc::fsync(fd.as_raw_fd()) } != 0 {
        let err = errno_error(io_errno(io::Error::last_os_error()), "syncing upload part");
        drop(fd);
        unlink_ignore_missing(dir_fd.as_raw_fd(), part_name);
        return Err(err);
    }
    drop(fd);
    let flags = if overwrite { 0 } else { RENAME_NOREPLACE };
    match renameat2(
        dir_fd.as_raw_fd(),
        part_name,
        dir_fd.as_raw_fd(),
        name,
        flags,
    ) {
        Ok(()) => {
            if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
                tracing::warn!("fsync destination directory after upload commit failed");
            }
            Ok(())
        }
        Err(e) if e.status == 409 => Err(OpError::conflict(
            "destination already exists; pass overwrite=true to replace it",
        )),
        Err(e) => {
            unlink_ignore_missing(dir_fd.as_raw_fd(), part_name);
            Err(e)
        }
    }
}

pub fn upload_cancel(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    part_name: &str,
) -> OpResult<()> {
    validate_part_name(part_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    unlink_ignore_missing(dir_fd.as_raw_fd(), part_name);
    Ok(())
}

/// Broker-root cleanup of a deferred/stale `.part` file after unlock.
pub fn remove_part_root(
    datasets_root: &Path,
    dataset: &str,
    raw_dir: &str,
    part_name: &str,
) -> OpResult<()> {
    validate_part_name(part_name)?;
    let ds = open_ds(datasets_root, dataset)?;
    let dir = normalize(raw_dir)?;
    let dir_fd = open_parent(&ds, &dir)?;
    unlink_ignore_missing(dir_fd.as_raw_fd(), part_name);
    Ok(())
}

/// Check whether the calling worker identity can open `raw_path` as a regular
/// file (FR-RAG C3 live permission check). The index is built as root, so every
/// search hit is re-opened under the requesting user's credentials before its
/// name or passage is returned. Symlinks, nested datasets and reserved paths
/// are refused by the same confinement rules as user downloads. When indexed
/// file metadata is supplied, the opened file must still match it so a
/// replacement with a user-readable file cannot surface the old snippet. A
/// denied, vanished or replaced entry is reported as `false`; the caller must
/// treat it as hidden.
#[allow(clippy::too_many_arguments)]
pub fn check_readable(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    expected_inode: Option<i64>,
    expected_size: Option<i64>,
    expected_mtime: Option<i64>,
    expected_ctime: Option<i64>,
) -> OpResult<bool> {
    let Ok(ds) = open_ds(datasets_root, dataset) else {
        return Ok(false);
    };
    let Ok(rel) = normalize(raw_path) else {
        return Ok(false);
    };
    if rel.is_empty() {
        return Ok(false);
    }
    let fd = match path::open_beneath(ds.fd.as_raw_fd(), &rel, libc::O_RDONLY | libc::O_NONBLOCK) {
        Ok(fd) => fd,
        Err(_) => return Ok(false),
    };
    let st = match fstat(fd.as_raw_fd()) {
        Ok(st) => st,
        Err(_) => return Ok(false),
    };
    if !is_regular(&st) {
        return Ok(false);
    }
    if let Some(inode) = expected_inode {
        if st.st_ino as i64 != inode {
            return Ok(false);
        }
    }
    if let Some(size) = expected_size {
        if st.st_size.max(0) as i64 != size {
            return Ok(false);
        }
    }
    let mtime_ns = (st.st_mtime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_mtime_nsec as i64);
    if let Some(mtime) = expected_mtime {
        if mtime_ns != mtime {
            return Ok(false);
        }
    }
    let ctime_ns = (st.st_ctime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_ctime_nsec as i64);
    if let Some(ctime) = expected_ctime {
        if ctime_ns != ctime {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Open a regular file for streaming download. Returns the opened descriptor
/// after the permission check; the caller streams exactly `len` bytes from
/// `offset`.
pub fn open_download(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    offset: u64,
    len: u64,
) -> OpResult<OwnedFd> {
    open_download_expected(datasets_root, dataset, raw_path, offset, len, None, None)
}

/// Open a download and optionally require it to still be the bound entry
/// (FR-LINK-05: a replaced file must not be exposed).
pub fn open_download_expected(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    offset: u64,
    len: u64,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
) -> OpResult<OwnedFd> {
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    if rel.is_empty() {
        return Err(OpError::bad_request("a file path is required"));
    }
    let fd = path::open_beneath(ds.fd.as_raw_fd(), &rel, libc::O_RDONLY | libc::O_NONBLOCK)
        .map_err(|e| {
            let mapped = map_path_err(e);
            if mapped.status == 400 && mapped.error.contains("symlink") {
                OpError::bad_request("symlinks cannot be downloaded as files")
            } else {
                mapped
            }
        })?;
    let st = fstat(fd.as_raw_fd())?;
    if !is_regular(&st) {
        return Err(OpError::bad_request("only regular files can be streamed"));
    }
    check_expected_binding(&st, expected_inode, expected_device)?;
    if offset > st.st_size.max(0) as u64 || offset.saturating_add(len) > st.st_size.max(0) as u64 {
        return Err(OpError::bad_request("requested range is outside the file"));
    }
    if offset > 0 {
        let rc = unsafe { libc::lseek(fd.as_raw_fd(), offset as i64, libc::SEEK_SET) };
        if rc < 0 {
            return Err(errno_error(
                io_errno(io::Error::last_os_error()),
                "seeking file",
            ));
        }
    }
    Ok(fd)
}

fn check_expected_binding(
    st: &libc::stat,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
) -> OpResult<()> {
    if let Some(inode) = expected_inode {
        if st.st_ino != inode {
            return Err(OpError::not_found(
                "entry no longer matches the shared link",
            ));
        }
    }
    if let Some(device) = expected_device {
        if st.st_dev != device {
            return Err(OpError::not_found(
                "entry no longer matches the shared link",
            ));
        }
    }
    Ok(())
}

/// Stream `len` bytes from an opened download descriptor into `out`.
pub fn stream_fd(fd: OwnedFd, len: u64, out: &mut dyn Write) -> OpResult<()> {
    let mut remaining = len;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, want) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno_error(io_errno(err), "reading file"));
        }
        if n == 0 {
            return Err(OpError::internal("file ended before the expected length"));
        }
        out.write_all(&buf[..n as usize])
            .map_err(|e| OpError::internal(format!("writing response stream: {e}")))?;
        remaining -= n as u64;
    }
    Ok(())
}

/// A prepared folder/single-file archive: the preflight/manifest work is done
/// so the caller can send response headers before streaming the archive.
pub struct PreparedZip {
    root_fd: OwnedFd,
    entries: Vec<ZipEntry>,
}

impl PreparedZip {
    pub fn write(self, out: &mut dyn Write) -> OpResult<()> {
        let mut zip = ZipStream::new();
        zip.write_entries(&self.entries, self.root_fd.as_raw_fd(), out)
            .map_err(|e| OpError::internal(format!("writing zip stream: {e}")))
    }
}

/// Stream a folder (or single file) as a ZIP64 archive without staging on
/// disk. Unreadable or unsafe entries are skipped and listed in a manifest
/// inside the archive (FR-FILE-09).
pub fn stream_zip(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    out: &mut dyn Write,
) -> OpResult<()> {
    prepare_zip(datasets_root, dataset, raw_path)?.write(out)
}

pub fn prepare_zip(datasets_root: &Path, dataset: &str, raw_path: &str) -> OpResult<PreparedZip> {
    prepare_zip_expected(datasets_root, dataset, raw_path, None, None)
}

/// Prepare a folder/file archive and optionally require the bound inode/dev
/// still match (FR-LINK-05).
pub fn prepare_zip_expected(
    datasets_root: &Path,
    dataset: &str,
    raw_path: &str,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
) -> OpResult<PreparedZip> {
    let ds = open_ds(datasets_root, dataset)?;
    let rel = normalize(raw_path)?;
    let base_name = if rel.is_empty() {
        dataset.rsplit('/').next().unwrap_or(dataset).to_string()
    } else {
        rel.rsplit('/').next().unwrap_or(&rel).to_string()
    };
    let mut files: Vec<ZipEntry> = Vec::new();
    let mut dirs: Vec<ZipEntry> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let now = now_unix();

    if rel.is_empty() {
        if expected_inode.is_some() || expected_device.is_some() {
            let st = fstat(ds.fd.as_raw_fd())?;
            check_expected_binding(&st, expected_inode, expected_device)?;
        }
        collect_zip_tree(
            &ds,
            ds.fd.as_raw_fd(),
            "",
            "",
            &mut dirs,
            &mut files,
            &mut skipped,
        )?;
    } else {
        let (parent, name) = split_parent(&rel)?;
        let parent_fd = open_parent(&ds, &parent)?;
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), &name)?;
        ensure_same_device(&ds, &st)?;
        check_expected_binding(&st, expected_inode, expected_device)?;
        if is_symlink(&st) {
            skipped.push((rel.clone(), "symlink".into()));
        } else if is_dir(&st) {
            // Open the directory descriptor and re-verify the binding on the
            // opened fd (not just the path stat) so a swap between stat and
            // open/time does not expose a replacement folder (FR-LINK-05).
            let dir_fd = path::open_beneath(
                parent_fd.as_raw_fd(),
                &name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
            .map_err(map_path_err)?;
            let dir_st = fstat(dir_fd.as_raw_fd())?;
            ensure_same_device(&ds, &dir_st)?;
            if expected_inode.is_some() || expected_device.is_some() {
                check_expected_binding(&dir_st, expected_inode, expected_device)?;
                if dir_st.st_ino != st.st_ino || dir_st.st_dev != st.st_dev {
                    return Err(OpError::not_found(
                        "entry no longer matches the shared link",
                    ));
                }
            }
            dirs.push(ZipEntry::dir(base_name.clone(), dir_st.st_mtime as i64));
            collect_zip_tree(
                &ds,
                dir_fd.as_raw_fd(),
                &base_name,
                &rel,
                &mut dirs,
                &mut files,
                &mut skipped,
            )?;
        } else if is_regular(&st) {
            collect_zip_file(
                &ds,
                parent_fd.as_raw_fd(),
                &name,
                &base_name,
                &rel,
                expected_inode,
                expected_device,
                &mut files,
                &mut skipped,
            )?;
        } else {
            skipped.push((rel.clone(), "unsupported file type".into()));
        }
    }

    let mut manifest_name = "NASLOS-MANIFEST.txt".to_string();
    let mut suffix = 1;
    while files
        .iter()
        .chain(dirs.iter())
        .any(|e| e.name == manifest_name)
    {
        manifest_name = format!("NASLOS-MANIFEST-{suffix}.txt");
        suffix += 1;
    }
    let mut manifest = String::from("Naslos folder download manifest\n");
    manifest.push_str(&format!("Skipped entries: {}\n", skipped.len()));
    for (path, reason) in &skipped {
        manifest.push_str(&format!(
            "skipped\t{}\t{}\n",
            sanitize_line(path),
            sanitize_line(reason)
        ));
    }
    let mut all = Vec::with_capacity(1 + dirs.len() + files.len());
    all.push(ZipEntry::memory(manifest_name, manifest.into_bytes(), now));
    all.extend(dirs);
    all.extend(files);
    Ok(PreparedZip {
        root_fd: ds.fd,
        entries: all,
    })
}

fn sanitize_line(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn collect_zip_tree(
    ds: &Ds,
    dirfd: RawFd,
    zip_prefix: &str,
    source_prefix: &str,
    dirs_out: &mut Vec<ZipEntry>,
    files_out: &mut Vec<ZipEntry>,
    skipped: &mut Vec<(String, String)>,
) -> OpResult<()> {
    let mut raw_names = read_dir_names(dirfd)?;
    raw_names.sort();
    for raw in raw_names {
        let Ok(name) = std::str::from_utf8(&raw) else {
            skipped.push((
                format!("{zip_prefix}<non-UTF-8>"),
                "non-UTF-8 filename".to_string(),
            ));
            continue;
        };
        if name == ".zfs" || name == ".naslos" || path::is_internal_temp_name(name) {
            continue;
        }
        let zip_path = join_path(zip_prefix, name);
        let source_rel = join_path(source_prefix, name);
        let st = match fstatat_nofollow(dirfd, name) {
            Ok(st) => st,
            Err(e) => {
                skipped.push((zip_path, e.error));
                continue;
            }
        };
        if st.st_dev as u64 != ds.dev {
            skipped.push((zip_path, "nested dataset".to_string()));
            continue;
        }
        if is_symlink(&st) {
            skipped.push((zip_path, "symlink".to_string()));
            continue;
        }
        if is_dir(&st) {
            dirs_out.push(ZipEntry::dir(zip_path.clone(), st.st_mtime as i64));
            match openat2_child(dirfd, name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
                Ok(child) => {
                    collect_zip_tree(
                        ds,
                        child.as_raw_fd(),
                        &zip_path,
                        &source_rel,
                        dirs_out,
                        files_out,
                        skipped,
                    )?;
                }
                Err(e) => skipped.push((zip_path, e.error)),
            }
            continue;
        }
        if is_regular(&st) {
            let _ = collect_zip_file(
                ds,
                dirfd,
                name,
                &zip_path,
                &source_rel,
                None,
                None,
                files_out,
                skipped,
            );
            continue;
        }
        skipped.push((zip_path, "unsupported file type".to_string()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_zip_file(
    _ds: &Ds,
    dirfd: RawFd,
    name: &str,
    zip_path: &str,
    source_rel: &str,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
    files_out: &mut Vec<ZipEntry>,
    skipped: &mut Vec<(String, String)>,
) -> OpResult<()> {
    // Preflight readability as the user so the manifest can list skips; the
    // archive writer re-opens and streams the file later (and re-verifies the
    // captured device/inode before sending any bytes).
    match path::open_beneath(dirfd, name, libc::O_RDONLY | libc::O_NONBLOCK) {
        Ok(fd) => {
            let st = match fstat(fd.as_raw_fd()) {
                Ok(st) => st,
                Err(e) => {
                    skipped.push((zip_path.to_string(), e.error));
                    return Ok(());
                }
            };
            if !is_regular(&st) {
                skipped.push((zip_path.to_string(), "not a regular file".into()));
                return Ok(());
            }
            check_expected_binding(&st, expected_inode, expected_device)?;
            files_out.push(ZipEntry::file(
                zip_path.to_string(),
                Some(source_rel.to_string()),
                st.st_size.max(0) as u64,
                st.st_mtime as i64,
                st.st_dev,
                st.st_ino,
            ));
        }
        Err(e) => {
            if expected_inode.is_some() || expected_device.is_some() {
                return Err(map_path_err(e));
            }
            let msg = map_path_err(e);
            skipped.push((zip_path.to_string(), msg.error));
        }
    }
    Ok(())
}

/// Purge trash items older than `max_age_days` in one dataset. Called from the
/// broker root (and from tests) after validating the dataset name; the walk is
/// descriptor-relative and never follows a symlink inside the trash.
pub fn purge_trash(
    datasets_root: &Path,
    dataset: &str,
    max_age_days: u64,
    now_unix_secs: i64,
) -> OpResult<usize> {
    let ds = open_ds(datasets_root, dataset)?;
    let trash_rel = ".naslos/trash";
    let trash = match path::open_internal_beneath(
        ds.fd.as_raw_fd(),
        trash_rel,
        libc::O_RDONLY | libc::O_DIRECTORY,
    ) {
        Ok(fd) => fd,
        Err(PathError::Io {
            errno: libc::ENOENT,
            ..
        }) => return Ok(0),
        Err(e) => return Err(map_path_err(e)),
    };
    let days = i64::try_from(max_age_days).unwrap_or(i64::MAX);
    let cutoff = now_unix_secs.saturating_sub(days.saturating_mul(86_400));
    let mut removed = 0;
    for raw_uid in read_dir_names(trash.as_raw_fd())? {
        let Ok(uid_name) = std::str::from_utf8(&raw_uid) else {
            continue;
        };
        if !uid_name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let c_uid = match CString::new(uid_name) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let user_fd = unsafe {
            libc::openat(
                trash.as_raw_fd(),
                c_uid.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if user_fd < 0 {
            continue;
        }
        let user_fd = unsafe { OwnedFd::from_raw_fd(user_fd) };
        for raw in read_dir_names(user_fd.as_raw_fd()).unwrap_or_default() {
            let Ok(name) = std::str::from_utf8(&raw) else {
                continue;
            };
            let Some(id) = name.strip_suffix(TRASH_META_SUFFIX) else {
                continue;
            };
            if !valid_trash_id(id) {
                continue;
            }
            let meta_st = match fstatat_nofollow(user_fd.as_raw_fd(), name) {
                Ok(st) => st,
                Err(_) => continue,
            };
            let mtime = meta_st.st_mtime as i64;
            if mtime >= cutoff {
                continue;
            }
            let entry = format!("{id}{TRASH_ENTRY_SUFFIX}");
            if remove_tree_at(user_fd.as_raw_fd(), &entry).is_ok()
                && remove_tree_at(user_fd.as_raw_fd(), name).is_ok()
            {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Create a per-user trash folder via the broker root path. Production calls
/// this before a worker rename so `.naslos/` is root-owned and immutable while
/// `trash/<uid>` is owned by the user. Non-root (in-process tests) uses the
/// current ids; production always runs this as root.
pub fn ensure_trash_for_identity(
    datasets_root: &Path,
    dataset: &str,
    uid: u32,
    gid: u32,
) -> OpResult<()> {
    let fd = path::open_dataset_root(datasets_root, dataset).map_err(map_path_err)?;
    let display = datasets_root.join(dataset);
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        crate::naslos::ensure_naslos_fd(
            fd.as_raw_fd(),
            &display,
            0,
            0,
            crate::naslos::Purpose::Trash { uid, gid },
        )
        .map_err(OpError::conflict)?;
    } else {
        // Test/in-process mode: `.naslos` is owned by the current test user.
        let egid = unsafe { libc::getegid() };
        crate::naslos::ensure_naslos_fd(
            fd.as_raw_fd(),
            &display,
            euid,
            egid,
            crate::naslos::Purpose::Trash {
                uid: euid,
                gid: egid,
            },
        )
        .map_err(OpError::conflict)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn setup(dataset: &str) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(dataset);
        fs::create_dir_all(&root).unwrap();
        let dsroot = dir.path().to_path_buf();
        (dir, root, dsroot)
    }

    #[test]
    fn lists_pages_skips_reserved_and_reports_kinds() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("b.txt"), b"hello").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/c.txt"), b"c").unwrap();
        symlink("b.txt", root.join("link")).unwrap();
        fs::create_dir(root.join(".naslos")).unwrap();
        fs::create_dir(root.join(".zfs")).unwrap();
        let all = list(&dsroot, "tank/data", "", 0, 100).unwrap();
        let names: Vec<&str> = all.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["b.txt", "dir", "link"]);
        assert_eq!(all.total, 3);
        let page = list(&dsroot, "tank/data", "", 1, 1).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].name, "dir");
        assert_eq!(page.offset, 1);
        assert_eq!(page.limit, 1);
        let link = all.entries.iter().find(|e| e.name == "link").unwrap();
        assert_eq!(link.kind, "symlink");
        assert_eq!(link.target.as_deref(), Some("b.txt"));
        let stat = stat_entry(&dsroot, "tank/data", "b.txt").unwrap();
        assert_eq!(stat.kind, "file");
        assert_eq!(stat.size, 5);
        assert!(stat.previewable);
    }

    #[test]
    fn path_attacks_are_refused_and_symlinks_are_never_followed() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("file"), b"ok").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        symlink("file", root.join("link")).unwrap();
        symlink("/etc", root.join("abs")).unwrap();
        fs::write(root.join("dir/inner"), b"x").unwrap();
        // `..` inside the root is normalised; escaping is refused.
        assert_eq!(
            stat_entry(&dsroot, "tank/data", "dir/../file")
                .unwrap()
                .path,
            "file"
        );
        assert!(stat_entry(&dsroot, "tank/data", "../outside").is_err());
        assert!(stat_entry(&dsroot, "tank/data", "/etc/passwd").is_err());
        assert!(stat_entry(&dsroot, "tank/data", ".zfs/snapshot").is_err());
        assert!(stat_entry(&dsroot, "tank/data", ".naslos/index").is_err());
        assert!(mkdir(&dsroot, "tank/data", ".naslos", "x").is_err());
        // Listing a symlink path does not follow it.
        assert!(list(&dsroot, "tank/data", "link", 0, 100).is_err());
        assert!(stat_entry(&dsroot, "tank/data", "link/x").is_err());
        // Trash a symlink renames the link itself, not its target.
        ensure_trash_for_identity(&dsroot, "tank/data", getuid(), unsafe { libc::getegid() })
            .unwrap();
        delete_to_trash(&dsroot, "tank/data", "link").unwrap();
        assert!(
            root.join("file").exists(),
            "symlink target must be untouched"
        );
    }

    #[test]
    fn odd_and_non_utf8_names_are_skipped_or_refused_without_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("ok.txt"), b"ok").unwrap();
        fs::write(
            root.join(OsString::from_vec(b"bad\xffname".to_vec())),
            b"odd",
        )
        .unwrap();
        fs::write(root.join("new\nline"), b"odd").unwrap();
        let listed = list(&dsroot, "tank/data", "", 0, 100).unwrap();
        let names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["ok.txt"]);
        // A newline/control character cannot be used as a path or name.
        assert!(stat_entry(&dsroot, "tank/data", "new\nline").is_err());
        assert!(validate_component("bad\u{0}name").is_err());
        assert!(validate_component("bad/name").is_err());
        assert!(validate_component(name_too_long().as_str()).is_err());
        // Non-UTF-8 path strings cannot be submitted through JSON, and the
        // reserved/dot components are refused before reaching the filesystem.
        assert!(stat_entry(&dsroot, "tank/data", "..").is_err());
        assert!(mkdir(&dsroot, "tank/data", "", ".zfs").is_err());
        assert!(mkdir(&dsroot, "tank/data", "", ".naslos").is_err());
        assert!(validate_component(".zfs").is_err());
    }

    fn name_too_long() -> String {
        "a".repeat(256)
    }

    #[test]
    fn hard_links_are_supported_without_escape() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("a"), b"data").unwrap();
        fs::hard_link(root.join("a"), root.join("hard")).unwrap();
        assert_eq!(stat_entry(&dsroot, "tank/data", "hard").unwrap().size, 4);
    }

    #[test]
    fn mkdir_rename_move_copy_and_delete_behavior() {
        let (_dir, root, dsroot) = setup("tank/data");
        mkdir(&dsroot, "tank/data", "", "docs").unwrap();
        assert!(root.join("docs").is_dir());
        fs::write(root.join("docs/a.txt"), b"a").unwrap();
        rename_in_place(&dsroot, "tank/data", "docs/a.txt", "b.txt").unwrap();
        assert!(root.join("docs/b.txt").exists());
        // rename without replacing
        fs::write(root.join("docs/c.txt"), b"c").unwrap();
        assert_eq!(
            rename_in_place(&dsroot, "tank/data", "docs/c.txt", "b.txt")
                .unwrap_err()
                .status,
            409
        );
        mkdir(&dsroot, "tank/data", "", "other").unwrap();
        move_within_dataset(&dsroot, "tank/data", "docs/b.txt", "other/b.txt").unwrap();
        assert!(root.join("other/b.txt").exists());
        copy_within_dataset(&dsroot, "tank/data", "other", "copy").unwrap();
        assert_eq!(fs::read(root.join("copy/b.txt")).unwrap(), b"a");
        assert!(
            root.join("other/b.txt").exists(),
            "copy must not modify source"
        );
        ensure_trash_for_identity(&dsroot, "tank/data", getuid(), unsafe { libc::getegid() })
            .unwrap();
        let trash = delete_to_trash(&dsroot, "tank/data", "copy").unwrap();
        assert_eq!(trash.original_path, "copy");
        assert!(!root.join("copy").exists());
        assert!(root.join("other/b.txt").exists());
        let items = list_trash(&dsroot, "tank/data").unwrap();
        assert_eq!(items.len(), 1);
        restore_trash(&dsroot, "tank/data", &trash.id).unwrap();
        assert!(root.join("copy/b.txt").exists());
    }

    #[test]
    fn trash_failure_returns_error_never_permanent_delete() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("keep"), b"x").unwrap();
        ensure_trash_for_identity(&dsroot, "tank/data", getuid(), unsafe { libc::getegid() })
            .unwrap();
        // Make the trash directory unwritable after it exists so rename fails.
        let trash = root.join(".naslos/trash").join(getuid().to_string());
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o500)).unwrap();
        let err = delete_to_trash(&dsroot, "tank/data", "keep").unwrap_err();
        assert_eq!(err.status, 403, "{err:?}");
        assert!(root.join("keep").exists(), "source must not be deleted");
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn trash_purge_removes_only_items_older_than_thirty_days() {
        let (_dir, root, dsroot) = setup("tank/data");
        ensure_trash_for_identity(&dsroot, "tank/data", getuid(), unsafe { libc::getegid() })
            .unwrap();
        fs::write(root.join("old"), b"old").unwrap();
        fs::write(root.join("new"), b"new").unwrap();
        let old = delete_to_trash(&dsroot, "tank/data", "old").unwrap();
        let new = delete_to_trash(&dsroot, "tank/data", "new").unwrap();
        let trash = root.join(".naslos/trash").join(getuid().to_string());
        let old_meta = fs::File::options()
            .write(true)
            .open(trash.join(format!("{}.json", old.id)))
            .unwrap();
        old_meta
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(31 * 86_400))
            .unwrap();
        let now = now_unix();
        assert_eq!(purge_trash(&dsroot, "tank/data", 30, now).unwrap(), 1);
        let items = list_trash(&dsroot, "tank/data").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, new.id);
    }

    #[test]
    fn uploads_create_hidden_part_resume_write_commit_and_overwrite() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::create_dir(root.join("dir")).unwrap();
        let part = format!("{PART_PREFIX}0123456789abcdef0123456789abcdef{PART_SUFFIX}");
        upload_create(&dsroot, "tank/data", "dir", &part).unwrap();
        let hidden = root.join("dir").join(&part);
        assert!(hidden.exists());
        assert!(part.starts_with('.'));
        let r = upload_write(&dsroot, "tank/data", "dir", &part, 0, b"hello ").unwrap();
        assert_eq!(r.size, 6);
        // Offsets are explicit and must match the server offset.
        assert_eq!(
            upload_write(&dsroot, "tank/data", "dir", &part, 0, b"x")
                .unwrap_err()
                .status,
            409
        );
        let resume = upload_resume(&dsroot, "tank/data", "dir", &part).unwrap();
        assert_eq!(resume.offset, 6);
        upload_write(&dsroot, "tank/data", "dir", &part, 6, b"world").unwrap();
        upload_commit(&dsroot, "tank/data", "dir", "file.txt", &part, false).unwrap();
        assert_eq!(fs::read(root.join("dir/file.txt")).unwrap(), b"hello world");
        assert!(!hidden.exists());

        // Without explicit overwrite commit refuses and leaves the original.
        upload_create(&dsroot, "tank/data", "dir", &part).unwrap();
        upload_write(&dsroot, "tank/data", "dir", &part, 0, b"new").unwrap();
        assert_eq!(
            upload_commit(&dsroot, "tank/data", "dir", "file.txt", &part, false)
                .unwrap_err()
                .status,
            409
        );
        assert_eq!(fs::read(root.join("dir/file.txt")).unwrap(), b"hello world");
        assert!(hidden.exists());
        upload_commit(&dsroot, "tank/data", "dir", "file.txt", &part, true).unwrap();
        assert_eq!(fs::read(root.join("dir/file.txt")).unwrap(), b"new");

        // Cancel removes the part.
        upload_create(&dsroot, "tank/data", "dir", &part).unwrap();
        upload_cancel(&dsroot, "tank/data", "dir", &part).unwrap();
        assert!(!hidden.exists());
    }

    #[test]
    fn zip_manifest_lists_skipped_entries_and_is_zip64() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::create_dir_all(root.join("folder/sub")).unwrap();
        fs::write(root.join("folder/a.txt"), b"hello").unwrap();
        fs::write(root.join("folder/sub/b.txt"), b"world").unwrap();
        symlink("a.txt", root.join("folder/link")).unwrap();
        fs::create_dir(root.join("folder/.naslos")).unwrap();
        let unreadable = root.join("folder/secret.txt");
        fs::write(&unreadable, b"secret").unwrap();
        // Non-root can make a file unreadable; root ignores DAC so skip fixture.
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        }
        let mut zip_bytes = Vec::new();
        stream_zip(&dsroot, "tank/data", "folder", &mut zip_bytes).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Extract with python's zipfile to prove validity (zip64 end records).
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("out.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();
        let out = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); print('\\n'.join(sorted(z.namelist()))); print('---'); print(z.read('folder/a.txt').decode()); print(z.read('folder/sub/b.txt').decode()); print('---'); print(z.read('NASLOS-MANIFEST.txt').decode())",
            )
            .arg(&zip_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("folder/a.txt"), "{text}");
        assert!(text.contains("folder/sub/b.txt"), "{text}");
        assert!(
            text.contains("folder/link"),
            "symlink is skipped in manifest: {text}"
        );
        assert!(text.contains("hello") && text.contains("world"), "{text}");
        if unsafe { libc::geteuid() } != 0 {
            assert!(text.contains("folder/secret.txt"), "{text}");
        }
        assert!(!text.contains(".naslos"), "{text}");
        assert!(
            zip_bytes.windows(4).any(|w| w == b"PK\x06\x06"),
            "ZIP64 end-of-central-directory record present"
        );
    }

    #[test]
    fn zip_of_nested_folder_streams_files_relative_to_dataset_root() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::create_dir_all(root.join("top/sub")).unwrap();
        fs::write(root.join("top/sub/nested.txt"), b"nested-content").unwrap();
        let mut bytes = Vec::new();
        stream_zip(&dsroot, "tank/data", "top/sub", &mut bytes).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("nested.zip");
        fs::write(&zip_path, &bytes).unwrap();
        let out = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); print(sorted(z.namelist())); print(z.read('sub/nested.txt').decode())",
            )
            .arg(&zip_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("sub/nested.txt"), "{text}");
        assert!(text.contains("nested-content"), "{text}");
    }

    #[test]
    fn preview_classification_never_inlines_html_or_svg() {
        assert_eq!(classify_preview("a.png"), PreviewClass::Media("image/png"));
        assert_eq!(classify_preview("a.svg"), PreviewClass::Download);
        assert_eq!(classify_preview("a.html"), PreviewClass::Download);
        assert_eq!(classify_preview("a.xhtml"), PreviewClass::Download);
        assert_eq!(classify_preview("a.mp4"), PreviewClass::Media("video/mp4"));
        assert_eq!(
            classify_preview("a.pdf"),
            PreviewClass::Media("application/pdf")
        );
        assert_eq!(classify_preview("a.txt"), PreviewClass::Text);
        assert_eq!(classify_preview("a.bin"), PreviewClass::Download);
    }

    #[test]
    fn cross_dataset_copy_verifies_and_move_deletes_only_after_copy() {
        let dir = tempfile::tempdir().unwrap();
        let dsroot = dir.path().to_path_buf();
        let a = dsroot.join("tank/a");
        let b = dsroot.join("tank/b");
        fs::create_dir_all(a.join("tree/sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("tree/file"), b"payload").unwrap();
        fs::write(a.join("tree/sub/inner"), b"inner").unwrap();
        let staging = format!("{STAGING_PREFIX}job1");
        copy_between_datasets(
            &dsroot, "tank/a", "tree", "tank/b", "", "copied", &staging, false,
        )
        .unwrap();
        assert_eq!(fs::read(b.join("copied/file")).unwrap(), b"payload");
        assert!(a.join("tree/file").exists(), "copy must not modify source");
        copy_between_datasets(
            &dsroot, "tank/a", "tree", "tank/b", "", "moved", &staging, true,
        )
        .unwrap();
        assert!(
            !a.join("tree").exists(),
            "move deletes source after verified copy"
        );
        assert_eq!(fs::read(b.join("moved/sub/inner")).unwrap(), b"inner");
    }
    #[test]
    fn expected_inode_binding_refuses_a_replaced_file_and_folder() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::write(root.join("file.txt"), b"original").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        fs::write(root.join("folder/a.txt"), b"a").unwrap();
        let file = stat_entry(&dsroot, "tank/data", "file.txt").unwrap();
        let folder = stat_entry(&dsroot, "tank/data", "folder").unwrap();
        assert_ne!(file.inode, 0);
        assert_ne!(folder.inode, 0);
        // Matching binding opens and streams.
        let fd = open_download_expected(
            &dsroot,
            "tank/data",
            "file.txt",
            0,
            8,
            Some(file.inode),
            Some(file.device),
        )
        .unwrap();
        let mut out = Vec::new();
        stream_fd(fd, 8, &mut out).unwrap();
        assert_eq!(out, b"original");
        // Replacing the file (new inode) is refused even under the same path.
        let tmp = root.join("replacement.tmp");
        fs::write(&tmp, b"replaced").unwrap();
        fs::rename(&tmp, root.join("file.txt")).unwrap();
        let err = open_download_expected(
            &dsroot,
            "tank/data",
            "file.txt",
            0,
            8,
            Some(file.inode),
            Some(file.device),
        );
        assert!(err.is_err(), "a replaced file must not be exposed");
        // Folder binding is also checked before preparing the archive.
        assert!(prepare_zip_expected(
            &dsroot,
            "tank/data",
            "folder",
            Some(folder.inode + 999),
            Some(folder.device),
        )
        .is_err());
        let mut zip = Vec::new();
        prepare_zip_expected(
            &dsroot,
            "tank/data",
            "folder",
            Some(folder.inode),
            Some(folder.device),
        )
        .unwrap()
        .write(&mut zip)
        .unwrap();
        assert!(!zip.is_empty());
    }

    #[test]
    fn check_readable_binds_indexed_metadata_and_refuses_replacement() {
        let (_dir, root, dsroot) = setup("tank/data");
        let path = root.join("doc.txt");
        fs::write(&path, b"indexed content").unwrap();
        let md = fs::symlink_metadata(&path).unwrap();
        let mtime = md.mtime().saturating_mul(1_000_000_000) + md.mtime_nsec();
        let ctime = md.ctime().saturating_mul(1_000_000_000) + md.ctime_nsec();
        let inode = md.ino() as i64;
        let size = md.size() as i64;
        assert!(check_readable(&dsroot, "tank/data", "doc.txt", None, None, None, None).unwrap());
        assert!(check_readable(
            &dsroot,
            "tank/data",
            "doc.txt",
            Some(inode),
            Some(size),
            Some(mtime),
            Some(ctime)
        )
        .unwrap());
        assert!(!check_readable(
            &dsroot,
            "tank/data",
            "doc.txt",
            Some(inode + 1),
            Some(size),
            Some(mtime),
            None
        )
        .unwrap());
        assert!(!check_readable(
            &dsroot,
            "tank/data",
            "doc.txt",
            Some(inode),
            Some(size + 1),
            Some(mtime),
            None
        )
        .unwrap());
        assert!(!check_readable(
            &dsroot,
            "tank/data",
            "doc.txt",
            Some(inode),
            Some(size),
            Some(mtime + 1),
            None
        )
        .unwrap());
        // Replace the path with a different user-readable file: the old
        // indexed metadata no longer matches and the hit must be hidden.
        let replacement = root.join("replacement.tmp");
        fs::write(&replacement, b"different content!").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(
            !check_readable(
                &dsroot,
                "tank/data",
                "doc.txt",
                Some(inode),
                Some(size),
                Some(mtime),
                Some(ctime),
            )
            .unwrap(),
            "a replaced file must not match the indexed identity"
        );
    }

    #[test]
    fn nested_mount_scan_refuses_a_foreign_device_before_move() {
        let (_dir, root, _dsroot) = setup("tank/data");
        fs::create_dir_all(root.join("tree/sub")).unwrap();
        fs::write(root.join("tree/sub/inner"), b"inner").unwrap();
        let tree = fs::File::open(root.join("tree")).unwrap();
        let md = fs::metadata(root.join("tree")).unwrap();
        let dev = md.dev();
        assert!(ensure_tree_has_no_nested_mount(
            std::os::fd::AsRawFd::as_raw_fd(&tree),
            "sub",
            dev
        )
        .is_ok());
        let err = ensure_tree_has_no_nested_mount(
            std::os::fd::AsRawFd::as_raw_fd(&tree),
            "sub",
            dev.wrapping_add(1),
        )
        .unwrap_err();
        assert_eq!(err.status, 409, "nested mount must be refused upfront");
    }

    #[test]
    fn hidden_internal_temp_entries_are_reserved_and_omitted() {
        let (_dir, root, dsroot) = setup("tank/data");
        fs::create_dir(root.join("folder")).unwrap();
        fs::write(root.join("visible.txt"), b"visible").unwrap();
        fs::write(root.join("folder/visible.txt"), b"visible").unwrap();
        for prefix in path::INTERNAL_TEMP_PREFIXES {
            let name = format!("{prefix}123");
            assert!(
                validate_component(&name).is_err(),
                "{name} must be reserved"
            );
            assert!(stat_entry(&dsroot, "tank/data", &name).is_err());
            assert!(mkdir(&dsroot, "tank/data", "", &name).is_err());
            fs::write(root.join("folder").join(&name), b"temp").unwrap();
            fs::write(root.join(&name), b"temp").unwrap();
        }
        let listed = list(&dsroot, "tank/data", "", 0, 100).unwrap();
        let names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["folder", "visible.txt"]);
        // Copying a directory must skip internal temporary entries.
        copy_within_dataset(&dsroot, "tank/data", "folder", "copied").unwrap();
        let copied: Vec<String> = fs::read_dir(root.join("copied"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(copied, vec!["visible.txt"]);
        // ZIP collection must not include them either.
        let mut zip_bytes = Vec::new();
        stream_zip(&dsroot, "tank/data", "folder", &mut zip_bytes).unwrap();
        for prefix in path::INTERNAL_TEMP_PREFIXES {
            assert!(
                !zip_bytes
                    .windows(prefix.len())
                    .any(|w| w == prefix.as_bytes()),
                "{prefix} leaked into the archive"
            );
        }
    }

    #[test]
    fn upload_part_owner_check_binds_the_caller_uid() {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_uid = getuid();
        assert!(check_part_owner(&st).is_ok());
        st.st_uid = getuid().wrapping_add(1);
        let err = check_part_owner(&st).unwrap_err();
        assert_eq!(err.status, 403, "{err:?}");
    }

    #[test]
    fn upload_resume_refuses_a_part_owned_by_another_uid() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let (_dir, root, dsroot) = setup("tank/data");
        let part = format!("{PART_PREFIX}0123456789abcdef0123456789abcdef{PART_SUFFIX}");
        upload_create(&dsroot, "tank/data", "", &part).unwrap();
        let c = std::ffi::CString::new(root.join(&part).to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(c.as_ptr(), 65534, 65534) }, 0);
        let err = upload_resume(&dsroot, "tank/data", "", &part).unwrap_err();
        assert_eq!(err.status, 403, "{err:?}");
        let err = upload_write(&dsroot, "tank/data", "", &part, 0, b"x").unwrap_err();
        assert_eq!(err.status, 403, "{err:?}");
        let err = upload_commit(&dsroot, "tank/data", "", "x.txt", &part, false).unwrap_err();
        assert_eq!(err.status, 403, "{err:?}");
    }
}
