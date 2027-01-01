//! Path confinement for user paths (FR-FILE-04).
//!
//! Requests carry a dataset GUID and a relative path. The relative path is
//! normalized before use (so a benign `dir/../file` cannot confuse audit or
//! authorization), refuses absolute paths, `.zfs` and `.naslos` components,
//! and resolves with `openat2` using
//! `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Resolve flags for user-path opens (A0 spike mask `0x0f`).
pub const RESOLVE_NO_XDEV: u64 = 0x01;
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
pub const RESOLVE_NO_SYMLINKS: u64 = 0x04;
pub const RESOLVE_BENEATH: u64 = 0x08;
pub const RESOLVE_MASK: u64 =
    RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Why a relative path was rejected or could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Invalid(String),
    Escape,
    Io { errno: i32, message: String },
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PathError::Invalid(m) => write!(f, "invalid path: {m}"),
            PathError::Escape => write!(f, "path escapes the dataset root"),
            PathError::Io { errno, message } => write!(f, "{message} (errno {errno})"),
        }
    }
}

impl std::error::Error for PathError {}

/// Hidden internal temporary entry prefixes (in-progress uploads, copy/move
/// staging and trash temporaries). They are never addressable user names.
pub const INTERNAL_TEMP_PREFIXES: [&str; 3] =
    [".naslos-upload-", ".naslos-copy-", ".naslos-trash-"];

/// Whether `name` is one of the reserved internal temporary entries.
pub fn is_internal_temp_name(name: &str) -> bool {
    INTERNAL_TEMP_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Normalize a request path relative to a dataset root.
///
/// Returns an empty string for the root itself. Rejects absolute paths, NUL,
/// `.zfs`/`.naslos` components and any `..` that would escape the root.
pub fn normalize_relative_path(raw: &str) -> Result<String, PathError> {
    if raw.contains('\0') {
        return Err(PathError::Invalid("NUL byte".into()));
    }
    if raw.starts_with('/') {
        return Err(PathError::Invalid("absolute paths are not accepted".into()));
    }
    if raw.contains('\\') {
        return Err(PathError::Invalid(
            "backslash is not a path separator".into(),
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for component in raw.split('/') {
        match component {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(PathError::Escape);
                }
            }
            ".zfs" => {
                return Err(PathError::Invalid(
                    ".zfs components are not accepted".into(),
                ))
            }
            ".naslos" => {
                return Err(PathError::Invalid(
                    ".naslos components are not accepted".into(),
                ))
            }
            other if is_internal_temp_name(other) => {
                return Err(PathError::Invalid(
                    "internal temporary names are reserved".into(),
                ))
            }
            other => {
                if other.len() > 255 {
                    return Err(PathError::Invalid("component longer than 255 bytes".into()));
                }
                parts.push(other);
            }
        }
    }
    Ok(parts.join("/"))
}

/// Normalize a dataset name (no leading/trailing slash, no `..`, no `.zfs` or
/// `.naslos` component).
pub fn validate_dataset_name(name: &str) -> Result<(), PathError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(PathError::Invalid("dataset name is required".into()));
    }
    if trimmed != name {
        return Err(PathError::Invalid(
            "dataset name must not have surrounding whitespace".into(),
        ));
    }
    if name.contains('\\') || name.contains('\0') {
        return Err(PathError::Invalid(
            "dataset name contains an invalid character".into(),
        ));
    }
    for component in name.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(PathError::Invalid("invalid dataset component".into()));
        }
        if component == ".zfs" || component == ".naslos" {
            return Err(PathError::Invalid("reserved dataset component".into()));
        }
    }
    Ok(())
}

/// Open `raw` relative to `root_fd` with the full confinement mask.
pub fn open_beneath(root_fd: RawFd, raw: &str, flags: i32) -> Result<OwnedFd, PathError> {
    let normalized = normalize_relative_path(raw)?;
    openat2_at(root_fd, &normalized, flags, 0, RESOLVE_MASK)
}

/// Broker-internal child open (`.naslos/`, `index/`, `trash/`): still confined
/// with the full mask, but the reserved `.naslos` name is allowed for the
/// broker's own fd-relative state directory.
pub(crate) fn open_internal_beneath(
    root_fd: RawFd,
    raw: &str,
    flags: i32,
) -> Result<OwnedFd, PathError> {
    let normalized = normalize_internal_relative(raw)?;
    openat2_at(root_fd, &normalized, flags, 0, RESOLVE_MASK)
}

/// Internal child open that may create an entry (e.g. `.part` or staging), still
/// confined with the full `RESOLVE_*` mask.
pub(crate) fn open_internal_beneath_mode(
    root_fd: RawFd,
    raw: &str,
    flags: i32,
    mode: u32,
) -> Result<OwnedFd, PathError> {
    let normalized = normalize_internal_relative(raw)?;
    openat2_at(root_fd, &normalized, flags, mode, RESOLVE_MASK)
}

pub(crate) fn normalize_internal_relative(raw: &str) -> Result<String, PathError> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(PathError::Invalid("invalid character".into()));
    }
    if raw.starts_with('/') {
        return Err(PathError::Invalid("absolute paths are not accepted".into()));
    }
    let mut parts: Vec<&str> = Vec::new();
    for component in raw.split('/') {
        match component {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(PathError::Escape);
                }
            }
            other => {
                if other.len() > 255 {
                    return Err(PathError::Invalid("component longer than 255 bytes".into()));
                }
                parts.push(other);
            }
        }
    }
    Ok(parts.join("/"))
}

fn openat2_at(
    root_fd: RawFd,
    normalized: &str,
    flags: i32,
    mode: u32,
    resolve: u64,
) -> Result<OwnedFd, PathError> {
    let path = if normalized.is_empty() {
        ".".to_string()
    } else {
        normalized.to_string()
    };
    let c_path = CString::new(path).map_err(|_| PathError::Invalid("path contains NUL".into()))?;
    let how = OpenHow {
        flags: (flags as u64) | libc::O_CLOEXEC as u64,
        mode: mode as u64,
        resolve,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root_fd,
            c_path.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd >= 0 {
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    } else {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Err(PathError::Io {
            errno,
            message: io::Error::from_raw_os_error(errno).to_string(),
        })
    }
}

/// Open a dataset root directory as the already-dropped worker.
///
/// The path is relative to the configured datasets root; it may cross a mount
/// point (the dataset root itself) but never follow a symlink in any parent
/// component.
pub fn open_dataset_root(
    datasets_root: &std::path::Path,
    relative: &str,
) -> Result<OwnedFd, PathError> {
    validate_dataset_name(relative)?;
    let root = CString::new(datasets_root.to_string_lossy().as_bytes().to_vec())
        .map_err(|_| PathError::Invalid("datasets root contains NUL".into()))?;
    let root_fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(PathError::Io {
            errno,
            message: format!(
                "opening datasets root: {}",
                io::Error::from_raw_os_error(errno)
            ),
        });
    }
    let root_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
    open_beneath_no_xdev(
        root_fd.as_raw_fd(),
        relative,
        libc::O_RDONLY | libc::O_DIRECTORY,
    )
}

/// Like [`open_beneath`] but without `NO_XDEV`, used only to open a dataset's
/// own mountpoint from the datasets root. Symlinks, magic links and escapes
/// are still refused.
fn open_beneath_no_xdev(root_fd: RawFd, relative: &str, flags: i32) -> Result<OwnedFd, PathError> {
    let c_path =
        CString::new(relative).map_err(|_| PathError::Invalid("path contains NUL".into()))?;
    let how = OpenHow {
        flags: (flags as u64) | libc::O_CLOEXEC as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root_fd,
            c_path.as_ptr() as *const libc::c_char,
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd >= 0 {
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    } else {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Err(PathError::Io {
            errno,
            message: io::Error::from_raw_os_error(errno).to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn normalizes_dot_segments_and_refuses_escapes() {
        assert_eq!(normalize_relative_path("").unwrap(), "");
        assert_eq!(normalize_relative_path(".").unwrap(), "");
        assert_eq!(normalize_relative_path("dir/../file").unwrap(), "file");
        assert_eq!(normalize_relative_path("a//b/./c").unwrap(), "a/b/c");
        assert_eq!(
            normalize_relative_path("../outside"),
            Err(PathError::Escape)
        );
        assert_eq!(normalize_relative_path("a/../../b"), Err(PathError::Escape));
    }

    #[test]
    fn refuses_absolute_reserved_and_control_paths() {
        for raw in [
            "/etc/hostname",
            ".zfs",
            "a/.zfs/snapshot",
            ".naslos",
            "dir/.naslos/index",
            "bad\0name",
            "a\\b",
        ] {
            assert!(
                normalize_relative_path(raw).is_err(),
                "{raw:?} must be rejected"
            );
        }
    }

    #[test]
    fn validate_dataset_name_rejects_traversal_and_reserved() {
        assert!(validate_dataset_name("tank/data").is_ok());
        assert!(validate_dataset_name("tank").is_ok());
        for bad in [
            "",
            "/tank",
            "tank/",
            "tank/../x",
            "tank/.zfs",
            "tank/.naslos",
            "tank//data",
        ] {
            assert!(validate_dataset_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn open_beneath_confines_paths_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("file"), b"ok").unwrap();
        fs::write(root.join("dir/inner"), b"ok").unwrap();
        symlink("file", root.join("link")).unwrap();
        symlink("/etc/hostname", root.join("link-abs")).unwrap();

        let root_fd = fs::File::open(root).unwrap();
        let flags = libc::O_RDONLY;

        let fd = open_beneath(root_fd.as_raw_fd(), "file", flags).unwrap();
        let mut buf = [0u8; 2];
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, 2) };
        assert_eq!(n, 2);

        // `dir/../file` resolves inside the root only after normalization.
        assert!(open_beneath(root_fd.as_raw_fd(), "dir/../file", flags).is_ok());
        assert!(matches!(
            open_beneath(root_fd.as_raw_fd(), "../outside", flags),
            Err(PathError::Escape)
        ));
        assert!(matches!(
            open_beneath(root_fd.as_raw_fd(), "link", flags),
            Err(PathError::Io { errno, .. }) if errno == libc::ELOOP
        ));
        assert!(matches!(
            open_beneath(root_fd.as_raw_fd(), "link-abs", flags),
            Err(PathError::Io { errno, .. }) if errno == libc::ELOOP || errno == libc::EXDEV
        ));
        assert!(matches!(
            open_beneath(root_fd.as_raw_fd(), "/etc/hostname", flags),
            Err(PathError::Invalid(_))
        ));
        assert!(matches!(
            open_beneath(root_fd.as_raw_fd(), ".naslos/x", flags),
            Err(PathError::Invalid(_))
        ));
    }

    #[test]
    fn open_dataset_root_opens_a_directory_beneath_the_base() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tank/data")).unwrap();
        let fd = open_dataset_root(dir.path(), "tank/data").unwrap();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
        assert_eq!(rc, 0);
        assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFDIR);
        assert!(open_dataset_root(dir.path(), "../escape").is_err());
    }
}
