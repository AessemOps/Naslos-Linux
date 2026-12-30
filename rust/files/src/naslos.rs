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

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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
    let root_meta = fs::symlink_metadata(root)
        .map_err(|e| format!("stat dataset root {}: {e}", root.display()))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(format!(
            "dataset root {} is not a real directory",
            root.display()
        ));
    }
    if let Purpose::Trash { uid, .. } = purpose {
        if uid == 0 {
            return Err("trash directory refuses uid 0".into());
        }
    }

    let naslos = root.join(NASLOS_DIR);
    let mut created = false;
    let mut rebuilt = false;

    match fs::symlink_metadata(&naslos) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            create_owned_dir(&naslos, NASLOS_MODE, owner_uid, owner_gid)?;
            created = true;
        }
        Err(e) => return Err(format!("stat {}: {e}", naslos.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "{} must be a plain directory, not a symlink or file",
                    naslos.display()
                ));
            }
            if meta.dev() != root_meta.dev() {
                return Err(format!(
                    "{} is a mountpoint/child dataset; custom mountpoints are disallowed",
                    naslos.display()
                ));
            }
            let immutable = is_immutable(&naslos).unwrap_or(false);
            if meta.uid() != owner_uid || meta.gid() != owner_gid {
                if immutable {
                    return Err(format!(
                        "{} is immutable and not owned by the expected root identity",
                        naslos.display()
                    ));
                }
                // The immutable flag is unavailable or unset: recreate the
                // internal, rebuildable folder rather than trusting it.
                fs::remove_dir_all(&naslos)
                    .map_err(|e| format!("recreating {}: {e}", naslos.display()))?;
                create_owned_dir(&naslos, NASLOS_MODE, owner_uid, owner_gid)?;
                rebuilt = true;
            } else {
                if meta.mode() & 0o777 != NASLOS_MODE {
                    fs::set_permissions(&naslos, fs::Permissions::from_mode(NASLOS_MODE))
                        .map_err(|e| format!("chmod {}: {e}", naslos.display()))?;
                }
            }
        }
    }
    // The immutable flag on `.naslos/` also blocks creating top-level entries
    // inside it, so both fixed subfolders are created before the flag is set;
    // `index/` and `trash/` themselves stay writable afterwards.
    let index = naslos.join(INDEX_DIR);
    let trash = naslos.join(TRASH_DIR);
    ensure_subdir(&index, owner_uid, owner_gid, SUBDIR_MODE)?;
    ensure_subdir(&trash, owner_uid, owner_gid, NASLOS_MODE)?;

    let immutable = match is_immutable(&naslos) {
        Ok(true) => true,
        Ok(false) => match set_immutable(&naslos, true) {
            Ok(true) => true,
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("cannot set immutable flag on {}: {e}", naslos.display());
                false
            }
        },
        Err(e) => {
            tracing::warn!("cannot read immutable flag on {}: {e}", naslos.display());
            false
        }
    };
    // Ownership is always verified on open (required when the flag is absent).
    let meta =
        fs::symlink_metadata(&naslos).map_err(|e| format!("stat {}: {e}", naslos.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!("{} is not a directory", naslos.display()));
    }
    if meta.uid() != owner_uid || meta.gid() != owner_gid {
        return Err(format!(
            "{} ownership check failed (got {}:{}, want {}:{})",
            naslos.display(),
            meta.uid(),
            meta.gid(),
            owner_uid,
            owner_gid
        ));
    }

    if let Purpose::Trash { uid, gid } = purpose {
        let user_trash = trash.join(uid.to_string());
        ensure_subdir(&user_trash, uid, gid, SUBDIR_MODE)?;
    }

    Ok(EnsureReport {
        path: naslos.to_string_lossy().into_owned(),
        created,
        rebuilt,
        immutable,
        ownership_verified: true,
    })
}

fn ensure_subdir(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_owned_dir(path, mode, uid, gid),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "{} must be a plain directory, not a symlink or file",
                    path.display()
                ));
            }
            if meta.uid() != uid || meta.gid() != gid {
                return Err(format!(
                    "{} ownership check failed (got {}:{}, want {}:{})",
                    path.display(),
                    meta.uid(),
                    meta.gid(),
                    uid,
                    gid
                ));
            }
            if meta.mode() & 0o777 != mode {
                fs::set_permissions(path, fs::Permissions::from_mode(mode))
                    .map_err(|e| format!("chmod {}: {e}", path.display()))?;
            }
            Ok(())
        }
    }
}

fn create_owned_dir(path: &Path, mode: u32, uid: u32, gid: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("creating {}: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    if let Err(e) = chown(path, uid, gid) {
        let _ = fs::remove_dir(path);
        return Err(e);
    }
    Ok(())
}

fn chown(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{} contains NUL", path.display()))?;
    let rc = unsafe { libc::chown(c.as_ptr(), uid, gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "chown {} to {uid}:{gid}: {}",
            path.display(),
            io::Error::last_os_error()
        ))
    }
}

/// Read the immutable flag on a path. An unsupported filesystem/ioctl is
/// reported as an error, not silently treated as immutable.
pub fn is_immutable(path: &Path) -> Result<bool, String> {
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{} contains NUL", path.display()))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "open {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    struct Fd(i32);
    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }
    let fd = Fd(fd);
    let mut flags: libc::c_long = 0;
    let rc = unsafe { libc::ioctl(fd.0, FS_IOC_GETFLAGS, &mut flags) };
    if rc != 0 {
        return Err(format!(
            "FS_IOC_GETFLAGS {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(flags & FS_IMMUTABLE_FL != 0)
}

/// Set or clear the immutable flag on `.naslos/`. Clearing is only used by
/// tests; the running broker never clears it to serve a request.
pub fn set_immutable(path: &Path, enabled: bool) -> Result<bool, String> {
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{} contains NUL", path.display()))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "open {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    struct Fd(i32);
    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }
    let fd = Fd(fd);
    let mut flags: libc::c_long = 0;
    if unsafe { libc::ioctl(fd.0, FS_IOC_GETFLAGS, &mut flags) } != 0 {
        return Err(format!(
            "FS_IOC_GETFLAGS {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    if enabled {
        flags |= FS_IMMUTABLE_FL;
    } else {
        flags &= !FS_IMMUTABLE_FL;
    }
    if unsafe { libc::ioctl(fd.0, FS_IOC_SETFLAGS, &flags) } != 0 {
        return Err(format!(
            "FS_IOC_SETFLAGS {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(true)
}

/// Exposed for integration tests only; production callers must never clear
/// the flag to serve a user request.
#[doc(hidden)]
pub fn clear_immutable_for_tests(path: &Path) -> Result<bool, String> {
    set_immutable(path, false)
}

/// Validate the JSON purpose from the broker API and construct a `Purpose`.
pub fn parse_purpose(purpose: &str, uid: Option<u32>, gid: Option<u32>) -> Result<Purpose, String> {
    match purpose {
        "index" => Ok(Purpose::Index),
        "trash" => {
            let uid = uid.ok_or_else(|| "trash requires a numeric uid".to_string())?;
            let gid = gid.unwrap_or(0);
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
    use std::os::unix::fs::symlink;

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
        assert_eq!(meta.mode() & 0o777, NASLOS_MODE);
        assert_eq!(meta.uid(), uid);
        let index = naslos.join("index");
        let imeta = fs::symlink_metadata(&index).unwrap();
        assert_eq!(imeta.mode() & 0o777, 0o700);
        assert_eq!(imeta.uid(), uid);
        // Second call is idempotent.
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
        assert_eq!(meta.mode() & 0o777, 0o700);
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.gid(), gid);
        assert_eq!(
            parse_purpose("trash", Some(uid), Some(gid)).unwrap(),
            Purpose::Trash { uid, gid }
        );
        assert!(parse_purpose("trash", None, None).is_err());
        assert!(parse_purpose("other", None, None).is_err());
    }

    #[test]
    fn rejects_symlink_naslos_and_refuses_uid_zero_trash() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, gid) = current_ids();
        symlink("/tmp", dir.path().join(".naslos")).unwrap();
        let err = ensure_naslos_as(dir.path(), uid, gid, Purpose::Index).unwrap_err();
        assert!(err.contains("plain directory"), "{err}");
        assert!(ensure_naslos_as(dir.path(), uid, gid, Purpose::Trash { uid: 0, gid: 0 }).is_err());
    }

    #[test]
    fn recreates_a_wrong_owner_non_immutable_naslos() {
        let dir = tempfile::tempdir().unwrap();
        let (uid, _gid) = current_ids();
        fs::create_dir(dir.path().join(".naslos")).unwrap();
        // Expected owner root (0) differs from the current non-root test user,
        // or (when the tests run as root) from a deliberately wrong owner.
        if uid != 0 {
            // Non-root cannot chown to 0; the ownership failure must be
            // reported rather than silently accepted.
            assert!(
                ensure_naslos_as(dir.path(), 0, 0, Purpose::Index).is_err(),
                "a wrong-owner .naslos must be refused when it cannot be recreated"
            );
        } else {
            let naslos = dir.path().join(".naslos");
            let c = std::ffi::CString::new(naslos.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::chown(c.as_ptr(), 65534, 65534) }, 0);
            let report = ensure_naslos_as(dir.path(), 0, 0, Purpose::Index).unwrap();
            assert!(report.rebuilt);
        }
    }
}
