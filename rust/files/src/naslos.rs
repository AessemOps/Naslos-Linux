//! `.naslos/` internal state directory (FR-FILE-06).
//!
//! Layout at the dataset root (root-owned, never a child dataset):
//!   `.naslos/`         mode 0711, root-owned, immutable flag when available
//!   `.naslos/index/`   mode 0700, root-owned
//!   `.naslos/trash/`   mode 0711, root-owned
//!   `.naslos/trash/<uid>/` mode 0700, owned by the user
//!
//! The directory is created lazily on first indexing or trash use. The
//! immutable flag is set on `.naslos/` itself; its subfolders stay writable.
//! If the flag is unavailable, ownership is verified on every open and a bad
//! `.naslos/` is recreated (its contents are rebuildable).
//!
//! Every privileged operation in the broker is descriptor-relative
//! (`openat2`/`mkdirat`/`fchmod`/`fchown`/`ioctl` on an already-open directory
//! fd) so a user cannot race a rename or symlink substitution between
//! validation and use.

use crate::path;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const NASLOS_DIR: &str = ".naslos";
pub const INDEX_DIR: &str = "index";
pub const TRASH_DIR: &str = "trash";
pub const NASLOS_MODE: u32 = 0o711;
pub const SUBDIR_MODE: u32 = 0o700;

const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;
const FS_IMMUTABLE_FL: libc::c_long = 0x0000_0010;

/// What created the directory; only these purposes may create `.naslos/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Index,
    Trash { uid: u32, gid: u32 },
}

/// Result of an ensure call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnsureReport {
    pub path: String,
    pub created: bool,
    pub rebuilt: bool,
    pub immutable: bool,
    pub ownership_verified: bool,
}

/// Ensure `.naslos/` and the requested subfolder, owned by root (uid 0).
/// The caller must pass an already-open, confined dataset-root fd (see
/// [`path::open_dataset_root`]).
pub fn ensure_naslos_fd(
    root_fd: RawFd,
    display_root: &Path,
    owner_uid: u32,
    owner_gid: u32,
    purpose: Purpose,
) -> Result<EnsureReport, String> {
    let root_st = fstat(root_fd)?;
    if !is_dir(&root_st) {
        return Err("dataset root fd is not a directory".into());
    }
    if let Purpose::Trash { uid, gid } = purpose {
        if uid == 0 || gid == 0 {
            return Err("trash directory refuses uid/gid 0".into());
        }
    }

    let mut created = false;
    let mut rebuilt = false;

    let naslos = match open_child_dir(root_fd, NASLOS_DIR) {
        Ok(fd) => match verify_naslos_fd(&fd, owner_uid, owner_gid, root_st.st_dev) {
            Ok(()) => fd,
            Err(reason) => {
                if is_immutable_fd(fd.as_raw_fd()).unwrap_or(false) {
                    return Err(format!(
                        "{NASLOS_DIR} is immutable and failed verification: {reason}"
                    ));
                }
                drop(fd);
                remove_tree_at(root_fd, NASLOS_DIR)?;
                mkdir_at(root_fd, NASLOS_DIR, NASLOS_MODE)?;
                let fd = open_child_dir(root_fd, NASLOS_DIR)
                    .map_err(|e| format!("opening {NASLOS_DIR}: {e}"))?;
                verify_naslos_fd(&fd, owner_uid, owner_gid, root_st.st_dev)?;
                rebuilt = true;
                fd
            }
        },
        Err(e) if e.errno == libc::ENOENT => {
            mkdir_at(root_fd, NASLOS_DIR, NASLOS_MODE)?;
            let fd = open_child_dir(root_fd, NASLOS_DIR)
                .map_err(|e| format!("opening {NASLOS_DIR}: {e}"))?;
            verify_naslos_fd(&fd, owner_uid, owner_gid, root_st.st_dev)?;
            created = true;
            fd
        }
        Err(e) => {
            return Err(format!(
            "refusing {NASLOS_DIR}: must be a real directory, not a symlink or child dataset ({e})"
        ))
        }
    };

    // Only chmod when needed: a subsequent ensure on an already-immutable
    // `.naslos/` whose mode matches must not call fchmod (EPERM).
    let current = fstat(naslos.as_raw_fd())?;
    if mode_of(&current) != NASLOS_MODE {
        if is_immutable_fd(naslos.as_raw_fd()).unwrap_or(false) {
            return Err(format!(
                "{NASLOS_DIR} is immutable with mode {:o}, expected {NASLOS_MODE:#o}",
                mode_of(&current)
            ));
        }
        fchmod(naslos.as_raw_fd(), NASLOS_MODE)?;
    }

    // The immutable flag on `.naslos/` also blocks creating top-level entries
    // inside it, so both fixed subfolders are created before the flag is set;
    // `index/` and `trash/` themselves stay writable afterwards.
    let _index = ensure_subdir_at(
        naslos.as_raw_fd(),
        INDEX_DIR,
        owner_uid,
        owner_gid,
        SUBDIR_MODE,
    )?;
    let trash = ensure_subdir_at(
        naslos.as_raw_fd(),
        TRASH_DIR,
        owner_uid,
        owner_gid,
        NASLOS_MODE,
    )?;

    let immutable = match is_immutable_fd(naslos.as_raw_fd()) {
        Ok(true) => true,
        Ok(false) => match set_immutable_fd(naslos.as_raw_fd(), true) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    "cannot set immutable flag on {}: {e}",
                    display_root.join(NASLOS_DIR).display()
                );
                false
            }
        },
        Err(e) => {
            tracing::warn!(
                "cannot read immutable flag on {}: {e}",
                display_root.join(NASLOS_DIR).display()
            );
            false
        }
    };

    // Ownership is always verified on open (required when the flag is absent).
    let meta = fstat(naslos.as_raw_fd())?;
    if !is_dir(&meta) || meta.st_uid != owner_uid || meta.st_gid != owner_gid {
        return Err(format!(
            "{NASLOS_DIR} ownership check failed (got {}:{}, want {}:{})",
            meta.st_uid, meta.st_gid, owner_uid, owner_gid
        ));
    }

    if let Purpose::Trash { uid, gid } = purpose {
        let name = uid.to_string();
        ensure_subdir_at(trash.as_raw_fd(), &name, uid, gid, SUBDIR_MODE)?;
    }

    Ok(EnsureReport {
        path: display_root.join(NASLOS_DIR).to_string_lossy().into_owned(),
        created,
        rebuilt,
        immutable,
        ownership_verified: true,
    })
}

/// Path wrapper for tests/legacy callers. Opens the root directory with
/// `O_NOFOLLOW` and then uses the descriptor-relative implementation.
pub fn ensure_naslos(root: &Path, purpose: Purpose) -> Result<EnsureReport, String> {
    ensure_naslos_as(root, 0, 0, purpose)
}

/// Ensure with an explicit expected owner, used by tests (production always
/// passes root 0:0).
pub fn ensure_naslos_as(
    root: &Path,
    owner_uid: u32,
    owner_gid: u32,
    purpose: Purpose,
) -> Result<EnsureReport, String> {
    let fd = open_dir_nofollow(root)?;
    ensure_naslos_fd(fd.as_raw_fd(), root, owner_uid, owner_gid, purpose)
}

fn verify_naslos_fd(fd: &OwnedFd, uid: u32, gid: u32, root_dev: u64) -> Result<(), String> {
    let st = fstat(fd.as_raw_fd())?;
    if !is_dir(&st) {
        return Err("not a directory".into());
    }
    if st.st_dev != root_dev {
        return Err("child dataset/mountpoint is not allowed".into());
    }
    if st.st_uid != uid || st.st_gid != gid {
        return Err(format!(
            "ownership is {}:{}, want {uid}:{gid}",
            st.st_uid, st.st_gid
        ));
    }
    Ok(())
}

fn ensure_subdir_at(
    parent_fd: RawFd,
    name: &str,
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<OwnedFd, String> {
    match open_child_dir(parent_fd, name) {
        Ok(fd) => {
            let st = fstat(fd.as_raw_fd())?;
            if !is_dir(&st) {
                return Err(format!("{name} is not a directory"));
            }
            if st.st_uid != uid || st.st_gid != gid {
                return Err(format!(
                    "{name} ownership check failed (got {}:{}, want {uid}:{gid})",
                    st.st_uid, st.st_gid
                ));
            }
            if mode_of(&st) != mode {
                fchmod(fd.as_raw_fd(), mode)?;
            }
            Ok(fd)
        }
        Err(e) if e.errno == libc::ENOENT => {
            match mkdir_at(parent_fd, name, mode) {
                Ok(()) => {}
                Err(e) if e.errno == libc::EEXIST => {}
                Err(e) => return Err(format!("creating {name}: {e}")),
            }
            let fd = open_child_dir(parent_fd, name).map_err(|e| format!("opening {name}: {e}"))?;
            let st = fstat(fd.as_raw_fd())?;
            if !is_dir(&st) {
                return Err(format!("{name} is not a directory"));
            }
            fchmod(fd.as_raw_fd(), mode)?;
            fchown(fd.as_raw_fd(), uid, gid)?;
            let st = fstat(fd.as_raw_fd())?;
            if st.st_uid != uid || st.st_gid != gid {
                return Err(format!(
                    "{name} ownership check failed (got {}:{}, want {uid}:{gid})",
                    st.st_uid, st.st_gid
                ));
            }
            Ok(fd)
        }
        Err(e) => Err(format!(
            "refusing {name}: not a symlink-free directory ({e})"
        )),
    }
}

fn open_child_dir(parent_fd: RawFd, name: &str) -> Result<OwnedFd, Errno> {
    path::open_internal_beneath(parent_fd, name, libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(Errno::from)
}

fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, String> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("{} contains NUL", path.display()))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(format!(
            "open {} (O_NOFOLLOW|O_DIRECTORY): {}",
            path.display(),
            io::Error::last_os_error()
        ))
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn mkdir_at(parent_fd: RawFd, name: &str, mode: u32) -> Result<(), Errno> {
    let c = CString::new(name).map_err(|_| Errno::new(libc::EINVAL, "NUL in name"))?;
    let rc = unsafe { libc::mkdirat(parent_fd, c.as_ptr(), mode as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::last())
    }
}

fn fstat(fd: RawFd) -> Result<libc::stat, String> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc == 0 {
        Ok(st)
    } else {
        Err(format!("fstat: {}", io::Error::last_os_error()))
    }
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

fn mode_of(st: &libc::stat) -> u32 {
    st.st_mode & 0o7777
}

fn fchmod(fd: RawFd, mode: u32) -> Result<(), String> {
    if unsafe { libc::fchmod(fd, mode as libc::mode_t) } == 0 {
        Ok(())
    } else {
        Err(format!("fchmod({mode:#o}): {}", io::Error::last_os_error()))
    }
}

fn fchown(fd: RawFd, uid: u32, gid: u32) -> Result<(), String> {
    if unsafe { libc::fchown(fd, uid, gid) } == 0 {
        Ok(())
    } else {
        Err(format!(
            "fchown({uid}:{gid}): {}",
            io::Error::last_os_error()
        ))
    }
}

#[derive(Debug, Clone)]
struct Errno {
    errno: i32,
    message: String,
}

impl Errno {
    fn last() -> Self {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Self {
            errno,
            message: io::Error::from_raw_os_error(errno).to_string(),
        }
    }
    fn new(errno: i32, message: &str) -> Self {
        Self {
            errno,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (errno {})", self.message, self.errno)
    }
}

impl From<path::PathError> for Errno {
    fn from(e: path::PathError) -> Self {
        match e {
            path::PathError::Io { errno, message } => Self { errno, message },
            other => Self::new(libc::EINVAL, &other.to_string()),
        }
    }
}

impl From<Errno> for String {
    fn from(e: Errno) -> Self {
        e.to_string()
    }
}

/// Remove a tree descriptor-relative, never following symlinks. Used only to
/// rebuild a failed/ownership-invalid `.naslos/` when it is not immutable.
fn remove_tree_at(parent_fd: RawFd, name: &str) -> Result<(), String> {
    let c = CString::new(name).map_err(|_| "NUL in name".to_string())?;
    remove_tree_cstr(parent_fd, &c)
}

fn remove_tree_cstr(parent_fd: RawFd, name: &CStr) -> Result<(), String> {
    let display = name.to_string_lossy();
    let child = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if child < 0 {
        return Err(format!(
            "opening {display} for removal: {}",
            io::Error::last_os_error()
        ));
    }
    let dir = unsafe { libc::fdopendir(child) };
    if dir.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(child) };
        return Err(format!("reading {display} for removal: {err}"));
    }
    let dir_fd = unsafe { libc::dirfd(dir) };
    let mut result = Ok(());
    loop {
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            break;
        }
        let entry = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = entry.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let entry_name = match CString::new(bytes) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                entry_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            result = Err(format!(
                "stat entry {display}: {}",
                io::Error::last_os_error()
            ));
            break;
        }
        let step = if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            remove_tree_cstr(dir_fd, &entry_name)
        } else {
            let rc = unsafe { libc::unlinkat(dir_fd, entry_name.as_ptr(), 0) };
            if rc == 0 {
                Ok(())
            } else {
                Err(format!(
                    "unlink entry in {display}: {}",
                    io::Error::last_os_error()
                ))
            }
        };
        if let Err(e) = step {
            result = Err(e);
            break;
        }
    }
    unsafe { libc::closedir(dir) };
    result?;
    let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("rmdir {display}: {}", io::Error::last_os_error()))
    }
}

/// Read the immutable flag on an open directory descriptor.
pub fn is_immutable_fd(fd: RawFd) -> Result<bool, String> {
    let mut flags: libc::c_long = 0;
    let rc = unsafe { libc::ioctl(fd, FS_IOC_GETFLAGS, &mut flags) };
    if rc != 0 {
        return Err(format!("FS_IOC_GETFLAGS: {}", io::Error::last_os_error()));
    }
    Ok(flags & FS_IMMUTABLE_FL != 0)
}

/// Set or clear the immutable flag on an open directory descriptor. Clearing
/// is only used by tests; the running broker never clears it to serve a
/// request.
pub fn set_immutable_fd(fd: RawFd, enabled: bool) -> Result<(), String> {
    let mut flags: libc::c_long = 0;
    if unsafe { libc::ioctl(fd, FS_IOC_GETFLAGS, &mut flags) } != 0 {
        return Err(format!("FS_IOC_GETFLAGS: {}", io::Error::last_os_error()));
    }
    if enabled {
        flags |= FS_IMMUTABLE_FL;
    } else {
        flags &= !FS_IMMUTABLE_FL;
    }
    if unsafe { libc::ioctl(fd, FS_IOC_SETFLAGS, &flags) } != 0 {
        return Err(format!("FS_IOC_SETFLAGS: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Path wrapper: opens the directory with `O_NOFOLLOW` and reads flags on the
/// descriptor. The broker uses [`is_immutable_fd`] on an already-open fd.
pub fn is_immutable(path: &Path) -> Result<bool, String> {
    let fd = open_dir_nofollow(path)?;
    is_immutable_fd(fd.as_raw_fd())
}

/// Path wrapper: opens the directory with `O_NOFOLLOW` and sets flags on the
/// descriptor. The broker uses [`set_immutable_fd`].
pub fn set_immutable(path: &Path, enabled: bool) -> Result<bool, String> {
    let fd = open_dir_nofollow(path)?;
    set_immutable_fd(fd.as_raw_fd(), enabled).map(|()| true)
}

/// Exposed for integration tests only; production callers must never clear
/// the flag to serve a user request.
#[doc(hidden)]
pub fn clear_immutable_for_tests(path: &Path) -> Result<bool, String> {
    set_immutable(path, false)
}

/// Validate the JSON purpose from the broker API and construct a `Purpose`.
/// Trash requires both the user's uid and primary gid; never default gid to 0.
pub fn parse_purpose(purpose: &str, uid: Option<u32>, gid: Option<u32>) -> Result<Purpose, String> {
    match purpose {
        "index" => Ok(Purpose::Index),
        "trash" => {
            let uid = uid.ok_or_else(|| "trash requires a numeric uid".to_string())?;
            let gid = gid.ok_or_else(|| "trash requires a numeric gid".to_string())?;
            if uid == 0 || gid == 0 {
                return Err("trash refuses uid/gid 0".into());
            }
            Ok(Purpose::Trash { uid, gid })
        }
        other => Err(format!(
            "unknown purpose {other:?}; expected \"index\" or \"trash\""
        )),
    }
}

/// Path of the `.naslos` state directory for a dataset root.
pub fn naslos_path(root: &Path) -> PathBuf {
    root.join(NASLOS_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn current_ids() -> (u32, u32) {
        unsafe { (libc::geteuid(), libc::getegid()) }
    }

    #[test]
    fn creates_index_tree_and_verifies_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, gid) = current_ids();
        let report = ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap();
        assert!(report.created);
        assert!(report.ownership_verified);
        let naslos = dir.path().join(".naslos");
        let meta = fs::symlink_metadata(&naslos).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, NASLOS_MODE);
        assert_eq!(meta.uid(), uid);
        let index = naslos.join("index");
        let imeta = fs::symlink_metadata(&index).unwrap();
        assert_eq!(imeta.permissions().mode() & 0o777, 0o700);
        assert_eq!(imeta.uid(), uid);
        let again = ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap();
        assert!(!again.created);
        assert!(!again.rebuilt);
    }

    #[test]
    fn creates_trash_subdir_owned_by_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, gid) = current_ids();
        let report = ensure_naslos_as(dir.path(), uid, gid, Purpose::Trash { uid, gid }).unwrap();
        assert!(report.created);
        let user_trash = dir.path().join(".naslos/trash").join(uid.to_string());
        let meta = fs::symlink_metadata(&user_trash).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.gid(), gid);
        assert_eq!(
            parse_purpose("trash", Some(uid), Some(gid)).unwrap(),
            Purpose::Trash { uid, gid }
        );
        assert!(parse_purpose("trash", None, Some(gid)).is_err());
        assert!(parse_purpose("trash", Some(uid), None).is_err());
        assert!(parse_purpose("trash", Some(0), Some(gid)).is_err());
        assert!(parse_purpose("trash", Some(uid), Some(0)).is_err());
        assert!(parse_purpose("other", None, None).is_err());
    }

    #[test]
    fn rejects_symlink_naslos_and_refuses_uid_zero_trash() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, gid) = current_ids();
        symlink("/tmp", dir.path().join(".naslos")).unwrap();
        let err = ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap_err();
        assert!(
            err.contains("symlink") || err.contains("real directory"),
            "{err}"
        );
        assert!(ensure_naslos_as(dir.path(), uid, gid, Purpose::Trash { uid: 0, gid: 0 }).is_err());
    }

    #[test]
    fn second_ensure_accepts_an_already_immutable_naslos() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, gid) = current_ids();
        ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap();
        let naslos = dir.path().join(".naslos");
        let fd = open_dir_nofollow(&naslos).unwrap();
        if set_immutable_fd(fd.as_raw_fd(), true).is_ok() {
            drop(fd);
            let again = ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap();
            assert!(!again.created);
            assert!(!again.rebuilt);
            let fd = open_dir_nofollow(&naslos).unwrap();
            let _ = set_immutable_fd(fd.as_raw_fd(), false);
        }
    }

    #[test]
    fn fd_relative_ops_do_not_follow_a_parent_symlink() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let tank = base.path().join("tank");
        fs::create_dir(&tank).unwrap();
        symlink(outside.path(), tank.join("data")).unwrap();
        let err = path::open_dataset_root(base.path(), "tank/data").unwrap_err();
        let _ = err;
        assert!(!outside.path().join(".naslos").exists());
    }

    #[test]
    fn remove_tree_at_cleans_non_utf8_entries() {
        let dir = tempfile::tempdir().unwrap();
        let naslos = dir.path().join(".naslos");
        fs::create_dir(&naslos).unwrap();
        let bad_dir = std::ffi::OsString::from_vec(b"bad\xffdir".to_vec());
        let bad_file = std::ffi::OsString::from_vec(b"bad\xfefile".to_vec());
        fs::create_dir(naslos.join(&bad_dir)).unwrap();
        fs::write(naslos.join(&bad_dir).join(&bad_file), b"data").unwrap();
        fs::write(naslos.join(&bad_file), b"top").unwrap();
        let root_fd = open_dir_nofollow(dir.path()).unwrap();
        remove_tree_at(root_fd.as_raw_fd(), ".naslos").unwrap();
        assert!(
            !naslos.exists(),
            "fallback cleanup must remove non-UTF-8 entries"
        );
    }

    #[test]
    fn recreates_a_wrong_owner_non_immutable_naslos() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, _gid) = current_ids();
        fs::create_dir(dir.path().join(".naslos")).unwrap();
        if uid != 0 {
            assert!(
                ensure_naslos_as(dir.path(), 0, 0, Purpose::Index).is_err(),
                "a wrong-owner .naslos must be refused when it cannot be recreated"
            );
        } else {
            let naslos = dir.path().join(".naslos");
            let fd = open_dir_nofollow(&naslos).unwrap();
            fchown(fd.as_raw_fd(), 65534, 65534).unwrap();
            drop(fd);
            let report = ensure_naslos_as(dir.path(), 0, 0, Purpose::Index).unwrap();
            assert!(report.rebuilt);
        }
    }
}
