//! POSIX ACL reads and preset writes on the Talos host (FR-ACL-03/04/09).
//!
//! The API never touches a dataset. This module is the only place that runs
//! `getfacl`/`setfacl`, and it:
//!
//! - confines every path under [`DATASETS_BASE`] after resolving the nearest
//!   existing ancestor, so a symlink swapped into a writable share cannot
//!   redirect a write outside `/var/mnt` (mirrors `shares::folders`);
//! - passes argv only, never a shell string;
//! - uses numeric `-n`/`-p` `getfacl` output and numeric `setfacl` tags, since
//!   the host has no LDAP NSS name service;
//! - refuses a path whose ZFS dataset is not `acltype=posix` (with
//!   `xattr=sa`), instead of writing an ACL the dataset would ignore.
//!
//! OpenZFS 2.x stores and reports `acltype` as `posix`; `posixacl` (and
//! `noacl` for `off`) are only accepted as `zfs set` input aliases. Values are
//! parsed through [`AclType`]/[`Xattr`] so both spellings are equivalent and an
//! unexpected value is refused with a clear message rather than compared as a
//! raw string.
//!
//! The entry model, mask math, preset inference and effective-access
//! computation live in the API crate (`naslos_api::shares::acl`); the agent
//! only parses the wire shape, builds the `setfacl` argv from it and reports
//! what the write actually produced. The API validates the same typed shape
//! before the request leaves it, so the lockout guard (FR-ACL-02) runs before
//! any host write.

use super::folders::DATASETS_BASE;
use super::SharesClient;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// `getfacl` as bundled in the agent image. Talos does not ship `getfacl`; the
/// agent installs its own acl-tools (see the agent Dockerfile) and runs them
/// directly inside its container (no chroot) against the host `/var` it has
/// bind-mounted.
pub const GETFACL_BIN: &str = "/usr/bin/getfacl";
/// `setfacl`, bundled with the agent image and run directly (see
/// [`GETFACL_BIN`]).
pub const SETFACL_BIN: &str = "/usr/bin/setfacl";
/// `zfs` in the Talos host root (used to read `acltype`/`xattr`); unlike the
/// bundled ACL tools this runs through the host-root runner (`chroot /host`).
const ZFS_BIN: &str = "/usr/local/sbin/zfs";

/// The `acltype` value a POSIX ACL write requires.
///
/// OpenZFS 2.x stores and reports `posix`; `posixacl` is only an input alias
/// for `zfs set`, so both are accepted and compare equal.
const REQUIRED_ACLTYPE: AclType = AclType::Posix;
/// The `xattr` value a POSIX ACL write requires (system-attribute storage).
const REQUIRED_XATTR: Xattr = Xattr::Sa;

/// A parsed ZFS `acltype`.
///
/// OpenZFS reports `off`, `nfsv4` or `posix`; `noacl` (for `off`) and
/// `posixacl` (for `posix`) are accepted `zfs set` aliases, so the parser
/// accepts them too and normalises them to the reported form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclType {
    Off,
    Nfsv4,
    Posix,
}

impl AclType {
    /// Parse a `zfs get acltype` value (or a `zfs set` alias).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "off" | "noacl" => Ok(Self::Off),
            "nfsv4" => Ok(Self::Nfsv4),
            "posix" | "posixacl" => Ok(Self::Posix),
            other => Err(format!("unrecognised acltype {other:?}")),
        }
    }

    /// The value `zfs` reports for this ACL type.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Nfsv4 => "nfsv4",
            Self::Posix => "posix",
        }
    }

    /// Whether this type is an allowed migration target (FR-ACL-08).
    ///
    /// Only `posix` and `off` are offered: `nfsv4` is deliberately excluded
    /// until FR-ACL-07's spike is proven, so the API/agent never expose a
    /// target the rest of the stack cannot serve.
    pub const fn is_migration_target(self) -> bool {
        matches!(self, Self::Posix | Self::Off)
    }
}

/// Why `target` is not an allowed migration target for `current`, or `None`
/// when the migration may proceed.
///
/// Pure and argv-free so the API can reuse the same refusal text: `nfsv4` is
/// refused (FR-ACL-07 stays open), an unchanged type is a no-op, and only
/// `posix`/`off` are accepted.
pub fn acltype_migration_error(current: AclType, target: AclType) -> Option<String> {
    if target == AclType::Nfsv4 {
        return Some(
            "acltype=nfsv4 is not offered: NFSv4 datasets require Samba's ACL backend, Ganesha NFSv4 ACL support and Windows identity mapping (FR-ACL-07 remains open)".to_string(),
        );
    }
    if !target.is_migration_target() {
        return Some(format!(
            "acltype {:?} is not an allowed target",
            target.as_str()
        ));
    }
    if target == current {
        return Some(format!(
            "the dataset already uses acltype={}",
            current.as_str()
        ));
    }
    None
}

/// A parsed ZFS `xattr`.
///
/// OpenZFS 2.4 reports `off`, `dir` or `sa`. `on` is accepted for compatibility
/// but is ambiguous across releases (2.3+ aliases it to `sa`, while 2.2 and
/// earlier alias it to `dir`), so it keeps its own variant and is treated as
/// unsupported: only an explicit `sa` guarantees system-attribute storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Xattr {
    Off,
    Dir,
    /// System-attribute storage (`sa`; `on` reports as `sa` from 2.3 on).
    Sa,
    /// The literal `on` an older 2.x reports for directory-based xattrs.
    OnDir,
}

impl Xattr {
    /// Parse a `zfs get xattr` value (`on` is accepted for compatibility).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "off" => Ok(Self::Off),
            "dir" => Ok(Self::Dir),
            "sa" => Ok(Self::Sa),
            "on" => Ok(Self::OnDir),
            other => Err(format!("unrecognised xattr {other:?}")),
        }
    }

    /// The value `zfs` reports for this setting.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Dir => "dir",
            Self::Sa => "sa",
            Self::OnDir => "on",
        }
    }
}

/// One typed ACL entry on the wire. The tag is a short string so
/// `user::`, `group:20005:`, `mask::` and `other::` all round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclEntry {
    /// `user`, `group`, `mask` or `other`.
    pub tag: String,
    /// Numeric id for a named user/group entry, `None` for a base tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// `rwx`-style permissions (`r`, `w`, `x` each present or absent).
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl AclEntry {
    pub fn label(&self) -> String {
        let tag = match (&self.tag[..], self.id) {
            ("user", None) => "user::".to_string(),
            ("user", Some(id)) => format!("user:{id}:"),
            ("group", None) => "group::".to_string(),
            ("group", Some(id)) => format!("group:{id}:"),
            ("mask", _) => "mask::".to_string(),
            ("other", _) => "other::".to_string(),
            (name, id) => format!("{name}:{}:", id.map(|i| i.to_string()).unwrap_or_default()),
        };
        format!("{tag}{}", self.permissions())
    }

    pub fn permissions(&self) -> String {
        format!(
            "{}{}{}",
            if self.read { 'r' } else { '-' },
            if self.write { 'w' } else { '-' },
            if self.execute { 'x' } else { '-' }
        )
    }

    /// The short `setfacl` form: `u::rwx`, `g:20005:r-x`, `m::r-x`, `o::---`.
    pub fn setfacl_label(&self) -> String {
        let prefix = match (&self.tag[..], self.id) {
            ("user", None) => "u".to_string(),
            ("user", Some(id)) => format!("u:{id}"),
            ("group", None) => "g".to_string(),
            ("group", Some(id)) => format!("g:{id}"),
            ("mask", _) => "m".to_string(),
            ("other", _) => "o".to_string(),
            (name, id) => format!("{name}:{}", id.map(|i| i.to_string()).unwrap_or_default()),
        };
        if self.id.is_some() {
            format!("{prefix}:{}", self.permissions())
        } else {
            format!("{prefix}::{}", self.permissions())
        }
    }
}

/// A live ACL read from one path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclView {
    /// The canonical in-host path.
    #[serde(default)]
    pub path: String,
    /// The numeric owner (`# owner:`), as printed with `-n`.
    #[serde(default)]
    pub owner: String,
    /// The numeric owning group (`# group:`).
    #[serde(default)]
    pub group: String,
    /// The classic mode bits from `stat` (`0770`), zero-padded.
    #[serde(default)]
    pub mode: String,
    /// Whether the path is a directory (only directories carry defaults).
    #[serde(default, rename = "isDirectory")]
    pub is_directory: bool,
    pub access: Vec<AclEntry>,
    /// Present and non-empty only for a directory with inheritable entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Vec<AclEntry>>,
    /// `acltype` and `xattr` of the dataset holding the path, as `zfs` reports
    /// them (`acltype` is `posix`, not the `posixacl` input alias).
    #[serde(default, rename = "acltype")]
    pub acltype: String,
    #[serde(default)]
    pub xattr: String,
    /// True when the dataset satisfies `acltype=posix,xattr=sa`.
    #[serde(default, rename = "aclSupported")]
    pub acl_supported: bool,
    /// Why a write would be refused, or empty when supported.
    #[serde(default, rename = "aclSupportError")]
    pub acl_support_error: String,
}

/// Strip the `#effective:` comment `getfacl` appends when the mask narrows an
/// entry, keeping only the entry itself.
///
/// `getfacl` prints e.g. `group::r-x\t#effective:r--` (a tab, then the comment)
/// whenever the mask is narrower than the entry's own permission bits. The
/// comment is advisory: the mask entry that follows already carries the truth,
/// and the kernel applies it at access-check time. Removing it before parsing
/// keeps the entry set identical whether the caller passed `-E` or not.
fn strip_effective_comment(body: &str) -> &str {
    match body.find('#') {
        Some(idx) => body[..idx].trim_end(),
        None => body.trim_end(),
    }
}

/// The prefixed form of an access/default entry set.
///
/// `default:` is a `getfacl`/# output prefix, not a `setfacl` tag; this type
/// carries the parsed form so a round-trip is unambiguous.
fn parse_entry(body: &str) -> Option<AclEntry> {
    let (is_default, body) = match body.strip_prefix("default:") {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    // Drop a trailing `#effective:…` comment (see [`strip_effective_comment`]).
    let body = strip_effective_comment(body);
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let (tag, id) = match (parts[0], parts[1]) {
        ("user", "") => ("user".to_string(), None),
        ("group", "") => ("group".to_string(), None),
        ("mask", "") => ("mask".to_string(), None),
        ("other", "") => ("other".to_string(), None),
        ("user", id) => ("user".to_string(), Some(id.parse::<u32>().ok()?)),
        ("group", id) => ("group".to_string(), Some(id.parse::<u32>().ok()?)),
        _ => return None,
    };
    // `-n` output never carries the trailing `+`; refuse anything else.
    let perms = parts[2].as_bytes();
    if perms.len() != 3 {
        return None;
    }
    let read = match perms[0] {
        b'r' => true,
        b'-' => false,
        _ => return None,
    };
    let write = match perms[1] {
        b'w' => true,
        b'-' => false,
        _ => return None,
    };
    let execute = match perms[2] {
        b'x' => true,
        b'-' => false,
        _ => return None,
    };
    let entry = AclEntry {
        tag,
        id,
        read,
        write,
        execute,
    };
    if is_default {
        // A default entry is the same shape; the caller keeps the split.
        Some(entry)
    } else {
        Some(entry)
    }
}

/// Whether a `getfacl` line starts a default entry.
fn is_default_line(line: &str) -> bool {
    line.starts_with("default:")
}

/// Parse `getfacl -p -n -E --absolute-names` output for one path.
///
/// Strict by design: a header-less or truncated body is refused rather than
/// guessed at. Comments (`# file:`, `# owner:`, `# group:`) populate the
/// header; the four base tags and numeric named entries become [`AclEntry`]s.
///
/// A per-entry `#effective:` suffix (printed when the mask is narrower than an
/// entry, and suppressed by `-E`) is tolerated and ignored, so output captured
/// from either invocation parses to the same entry set.
pub fn parse_getfacl(output: &str) -> Result<AclView, String> {
    let mut access = Vec::new();
    let mut default = Vec::new();
    let mut path = String::new();
    let mut owner = String::new();
    let mut group = String::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            let comment = comment.trim();
            if let Some(rest) = comment.strip_prefix("file:") {
                path = rest.trim().to_string();
            } else if let Some(rest) = comment.strip_prefix("owner:") {
                owner = rest.trim().to_string();
            } else if let Some(rest) = comment.strip_prefix("group:") {
                group = rest.trim().to_string();
            }
            continue;
        }
        let (target, body) = if is_default_line(line) {
            (&mut default, line.strip_prefix("default:").unwrap_or(line))
        } else {
            (&mut access, line)
        };
        let entry = parse_entry(body)
            .ok_or_else(|| format!("unparsable ACL entry {line:?} in getfacl output"))?;
        target.push(entry);
    }
    if access.is_empty() {
        return Err("getfacl returned no access entries".to_string());
    }
    Ok(AclView {
        path,
        owner,
        group,
        mode: String::new(),
        is_directory: false,
        access,
        default: if default.is_empty() {
            None
        } else {
            Some(default)
        },
        acltype: String::new(),
        xattr: String::new(),
        acl_supported: false,
        acl_support_error: String::new(),
    })
}

/// Parse `zfs get -H -o property,value acltype,xattr <dataset>` output.
///
/// Returns the raw values (so the UI can show what the dataset actually says)
/// alongside their parsed form. An unknown value is reported as a parse error
/// naming it, rather than being compared as a string.
pub fn parse_acl_properties(output: &str) -> Result<AclProperties, String> {
    let mut acltype = String::new();
    let mut xattr = String::new();
    for line in output.lines() {
        let mut fields = line.split('\t');
        let Some(property) = fields.next() else {
            continue;
        };
        let value = fields.next().unwrap_or("").trim();
        match property.trim() {
            "acltype" => acltype = value.to_string(),
            "xattr" => xattr = value.to_string(),
            _ => {}
        }
    }
    let parsed_acltype = AclType::parse(&acltype).map_err(|e| format!("{e} on dataset acltype"))?;
    let parsed_xattr = Xattr::parse(&xattr).map_err(|e| format!("{e} on dataset xattr"))?;
    Ok(AclProperties {
        acltype,
        xattr,
        parsed_acltype,
        parsed_xattr,
    })
}

/// The raw and parsed `acltype`/`xattr` of a dataset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclProperties {
    /// The value as `zfs` reported it.
    pub acltype: String,
    /// The value as `zfs` reported it.
    pub xattr: String,
    pub parsed_acltype: AclType,
    pub parsed_xattr: Xattr,
}

/// The ACL type of one dataset, with the scope a migration would touch
/// (FR-ACL-08). Read-only: nothing here changes a property.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetAclTypeView {
    /// The ZFS dataset whose mountpoint holds the requested path.
    pub dataset: String,
    /// The canonical in-host path that was resolved.
    pub path: String,
    /// The raw `acltype` value `zfs` reports (`posix`, `off` or `nfsv4`).
    pub acltype: String,
    /// The raw `xattr` value, so the editor can show the storage form.
    pub xattr: String,
    /// Descendant filesystem datasets a recursive migration would also change.
    #[serde(default)]
    pub descendants: Vec<String>,
    /// The targets this build may migrate to (`posix`, `off`; never `nfsv4`
    /// while FR-ACL-07 is open).
    #[serde(default, rename = "supportedTargets")]
    pub supported_targets: Vec<String>,
}

/// The outcome of an explicit ACL-type migration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclTypeMigration {
    pub dataset: String,
    pub path: String,
    /// The `acltype` before the change, so a rollback can restore it.
    #[serde(rename = "previousAcltype")]
    pub previous_acltype: String,
    /// The `acltype` after the change.
    pub acltype: String,
    /// Whether descendant datasets were changed too.
    pub recursive: bool,
    /// The descendant datasets captured by a recursive snapshot and re-typed
    /// (empty for a non-recursive migration).
    #[serde(default)]
    pub descendants: Vec<String>,
    /// The snapshot taken for the rollback, or empty when none was needed.
    #[serde(default)]
    pub snapshot: String,
    /// How to restore the previous ACLs (rollback instructions).
    pub rollback: String,
}

/// The ACL-type targets this build offers (FR-ACL-07 keeps `nfsv4` out).
pub fn supported_acltype_targets() -> Vec<String> {
    [AclType::Posix, AclType::Off]
        .iter()
        .map(|t| t.as_str().to_string())
        .collect()
}

/// The rollback instructions for a migration.
///
/// Setting `acltype` back does **not** translate ACL entries, so the exact
/// restoration is a snapshot rollback, which discards writes made after the
/// snapshot. Both facts are stated so the operator can choose.
///
/// ZFS flag semantics are deliberately explicit, because `-r` here means
/// "delete snapshots newer than the target on the **named** dataset", not
/// "recurse into children": a plain `zfs rollback <ds>@<snap>` fails once a
/// newer snapshot exists, so every instruction uses `zfs rollback -r`. A
/// recursive migration snapshotted and re-typed the whole tree with `zfs
/// snapshot -r`/`zfs set -r`, and `zfs rollback -r` restores only one dataset,
/// so the rollback loops over the base **and every snapshotted descendant**
/// (`zfs rollback -R` also fails to restore descendants and is not used). A
/// dataset created after the snapshot is not removed by rollback. An empty
/// snapshot name never yields a bogus `…@` target — it states there is no
/// automatic rollback and gives the manual path instead.
///
/// `descendants` are the datasets captured by a recursive snapshot; they are
/// ignored for a non-recursive migration (only the base was snapshotted).
pub fn rollback_instructions(
    dataset: &str,
    previous: &str,
    snapshot: &str,
    recursive: bool,
    descendants: &[String],
) -> String {
    if snapshot.trim().is_empty() {
        return format!(
            "No automatic rollback snapshot was taken. To restore the previous ACLs manually: run `zfs set acltype={previous} [-r] {dataset}` to set the type back, then re-apply the previous ACL entries with the editor (or `setfacl` on the host after quiescing the share). Setting acltype back alone does not restore or translate entries, because POSIX ACLs are not converted."
        );
    }
    let set = if recursive {
        format!("zfs set acltype={previous} -r {dataset}")
    } else {
        format!("zfs set acltype={previous} {dataset}")
    };
    if recursive {
        // Per-dataset rollback: each captured dataset must be rolled back
        // individually because `zfs rollback -r` does not descend.
        let mut members = vec![dataset.to_string()];
        members.extend(descendants.iter().cloned());
        let steps: Vec<String> = members
            .iter()
            .map(|member| format!("`zfs rollback -r {member}@{snapshot}`"))
            .collect();
        format!(
            "To restore the previous ACLs: run `{set}`, then roll back each snapshotted dataset individually (rollback does not recurse): {}. Each rollback destroys snapshots newer than the target on that dataset and discards writes made after the migration snapshot; datasets created after the snapshot are not removed by rollback. Setting acltype back alone does not translate entries, because POSIX ACLs are not converted.",
            steps.join(", then ")
        )
    } else {
        format!(
            "To restore the previous ACLs: run `{set}`, then `zfs rollback -r {dataset}@{snapshot}`. The rollback destroys snapshots newer than the target on {dataset} and discards writes made after the migration snapshot; inheriting descendant datasets follow the base dataset's acltype but were not snapshotted, so a recursive migration is the way to capture their ACL data too. Setting acltype back alone does not translate entries, because POSIX ACLs are not converted."
        )
    }
}

impl AclProperties {
    /// Why a dataset cannot carry a POSIX ACL write, or `None` when it can.
    pub fn support_error(&self) -> Option<String> {
        acl_support_error(self.parsed_acltype, self.parsed_xattr)
    }
}

/// Whether an `xattr` setting stores extended attributes as system attributes.
///
/// `sa` is the required form. `on` reports as `sa` on OpenZFS 2.3+, but 2.2
/// and earlier report `on` for the directory-based form, so `on` is treated as
/// unsupported: the dataset must opt into `sa` explicitly.
pub const fn xattr_is_sa(xattr: Xattr) -> bool {
    matches!(xattr, Xattr::Sa)
}

/// Why a dataset cannot carry a POSIX ACL write, or `None` when it can.
///
/// Both `acltype=posix`/`posixacl` and `xattr=sa` are required: on `xattr=dir`
/// ZFS cannot store the ACL efficiently, and on `acltype=off`/`nfsv4` a POSIX
/// ACL write is either ignored or means something else entirely. The pool
/// default (FR-STO-01) already sets both, so this only fires on a dataset that
/// drifted.
pub fn acl_support_error(acltype: AclType, xattr: Xattr) -> Option<String> {
    let mut problems = Vec::new();
    if acltype != REQUIRED_ACLTYPE {
        problems.push(format!(
            "acltype is {:?} (must be {:?})",
            acltype.as_str(),
            REQUIRED_ACLTYPE.as_str()
        ));
    }
    if !xattr_is_sa(xattr) {
        problems.push(format!(
            "xattr is {:?} (must be {:?})",
            xattr.as_str(),
            REQUIRED_XATTR.as_str()
        ));
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "the dataset does not support POSIX ACLs: {}; set acltype=posix (alias posixacl) and xattr=sa on the dataset before editing its permissions",
        problems.join("; ")
    ))
}

/// Why a dataset cannot carry a POSIX ACL write, from its raw values.
///
/// The convenience wrapper for callers that hold the `zfs get` strings (and for
/// the error text). An unparsable value is itself a refusal, never a pass.
pub fn acl_support_error_raw(acltype: &str, xattr: &str) -> Option<String> {
    let acltype = match AclType::parse(acltype) {
        Ok(value) => value,
        Err(e) => return Some(format!("the dataset does not support POSIX ACLs: {e}")),
    };
    let xattr = match Xattr::parse(xattr) {
        Ok(value) => value,
        Err(e) => return Some(format!("the dataset does not support POSIX ACLs: {e}")),
    };
    acl_support_error(acltype, xattr)
}

impl SharesClient {
    /// Read the live ACL of `path` (canonicalised, confined under
    /// [`DATASETS_BASE`]).
    ///
    /// The ACL read is `getfacl -p -n -E --absolute-names <path>` (`-E`
    /// suppresses the advisory `#effective:` comments); the mode bits
    /// and directory flag come from `stat` (`std::fs`), and the dataset
    /// properties from `zfs get`. A missing `getfacl` (an image without the
    /// `acl` tools) is reported with the install hint instead of a bare ENOENT.
    pub async fn read_acl(&self, path: &str) -> Result<AclView, String> {
        let clean = self.clean_folder_path(path)?;
        let host_path = self.host_path(&clean);
        let meta = std::fs::symlink_metadata(&host_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("path does not exist: {clean}")
            } else {
                format!("stat {clean}: {e}")
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to read the ACL of a symlink: {clean}"));
        }
        let is_directory = meta.is_dir();
        let mode = format!(
            "{:04o}",
            std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777
        );

        let out = self
            .run_acl_tool(GETFACL_BIN, &["-p", "-n", "-E", "--absolute-names", &clean])
            .await?;
        let mut view =
            parse_getfacl(&out).map_err(|e| format!("parsing getfacl for {clean}: {e}"))?;
        view.path = clean.clone();
        view.mode = mode;
        view.is_directory = is_directory;
        if !is_directory {
            view.default = None;
        }

        let dataset = self.dataset_for_path(&clean).await?;
        let properties = self.dataset_acl_properties(&dataset).await?;
        view.acl_support_error = properties.support_error().unwrap_or_default();
        view.acl_supported = view.acl_support_error.is_empty();
        view.acltype = properties.acltype;
        view.xattr = properties.xattr;
        Ok(view)
    }

    /// Apply an access ACL (and, for a directory, a default ACL) to `path`.
    ///
    /// `recursive` additionally applies the access preset to every existing
    /// child; default entries only ever land on directories (POSIX refuses
    /// them on files). The caller must have confirmed the recursive scope; the
    /// agent does not ask.
    ///
    /// Writes use `setfacl --set` with the exact entry list, so a write can
    /// never leave a stale named entry behind, and `-P` so recursive walks do
    /// not follow symlinks out of the tree.
    pub async fn write_acl(
        &self,
        path: &str,
        access: &[AclEntry],
        default: Option<&[AclEntry]>,
        recursive: bool,
    ) -> Result<AclView, String> {
        let clean = self.clean_folder_path(path)?;
        let host_path = self.host_path(&clean);
        let meta = std::fs::symlink_metadata(&host_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("path does not exist: {clean}")
            } else {
                format!("stat {clean}: {e}")
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to change the ACL of a symlink: {clean}"));
        }
        let is_directory = meta.is_dir();

        // Refuse before writing when the dataset would ignore the ACL.
        let dataset = self.dataset_for_path(&clean).await?;
        let properties = self.dataset_acl_properties(&dataset).await?;
        if let Some(err) = properties.support_error() {
            return Err(err);
        }

        validate_entry_set(access)?;
        if let Some(default) = default {
            if !default.is_empty() {
                if !is_directory {
                    return Err(format!(
                        "only a directory can carry default (inheritable) ACL entries: {clean}"
                    ));
                }
                validate_entry_set(default)?;
            }
        }

        // A recursive write uses the long-deadline runner: a large tree can
        // exceed the read deadline, and a kill mid-write would leave a partial
        // ACL behind.
        let write_recursive = recursive && is_directory;
        let args = access_setfacl_args(access, &clean, write_recursive);
        self.run_acl_tool_with(
            SETFACL_BIN,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            write_recursive,
        )
        .await?;

        if let Some(default) = default.filter(|d| !d.is_empty()) {
            let dargs = default_setfacl_args(default, &clean, recursive);
            self.run_acl_tool_with(
                SETFACL_BIN,
                &dargs.iter().map(String::as_str).collect::<Vec<_>>(),
                recursive,
            )
            .await?;
        }

        self.read_acl(&clean).await
    }

    /// Read the `acltype` and `xattr` of a dataset already resolved for this
    /// path.
    async fn dataset_acl_properties(&self, dataset: &str) -> Result<AclProperties, String> {
        let out = self
            .run_zfs(&[
                "get",
                "-H",
                "-o",
                "property,value",
                "acltype,xattr",
                dataset,
            ])
            .await
            .map_err(|e| format!("reading ACL properties of {dataset}: {e}"))?;
        parse_acl_properties(&out).map_err(|e| format!("reading ACL properties of {dataset}: {e}"))
    }

    /// Read the ACL type of the dataset holding `path`, plus the descendant
    /// datasets a recursive migration would touch (FR-ACL-08).
    ///
    /// Read-only: it runs `zfs get`/`zfs list`, never `zfs set`. The targets
    /// list keeps `nfsv4` out while FR-ACL-07 is open.
    pub async fn read_dataset_acltype(&self, path: &str) -> Result<DatasetAclTypeView, String> {
        let clean = self.clean_folder_path(path)?;
        let dataset = self.dataset_for_path(&clean).await?;
        let properties = self.dataset_acl_properties(&dataset).await?;

        // A recursive migration changes every filesystem descendant; list them
        // so the confirmation can state the real scope.
        let out = self
            .run_zfs(&[
                "list",
                "-H",
                "-o",
                "name",
                "-t",
                "filesystem",
                "-r",
                dataset.as_str(),
            ])
            .await
            .map_err(|e| format!("listing descendants of {dataset}: {e}"))?;
        let prefix = format!("{dataset}/");
        let descendants: Vec<String> = out
            .lines()
            .map(str::trim)
            .filter(|name| name.starts_with(&prefix))
            .map(str::to_string)
            .collect();

        Ok(DatasetAclTypeView {
            dataset,
            path: clean,
            acltype: properties.acltype,
            xattr: properties.xattr,
            descendants,
            supported_targets: supported_acltype_targets(),
        })
    }

    /// Explicitly change the `acltype` of the dataset holding `path`
    /// (FR-ACL-08).
    ///
    /// Nothing here runs unless the caller has already confirmed the
    /// conversion limits; the agent re-checks that `target` is allowed
    /// (`posix`/`off`, never `nfsv4`) and that it actually changes the type. A
    /// snapshot named here is created first so the operator can roll back to
    /// the exact prior ACL data. All `zfs` calls are argv-only.
    pub async fn migrate_dataset_acltype(
        &self,
        path: &str,
        target: &str,
        recursive: bool,
        snapshot: &str,
    ) -> Result<AclTypeMigration, String> {
        let clean = self.clean_folder_path(path)?;
        let dataset = self.dataset_for_path(&clean).await?;
        let properties = self.dataset_acl_properties(&dataset).await?;
        let target = AclType::parse(target)?;
        if let Some(err) = acltype_migration_error(properties.parsed_acltype, target) {
            return Err(err);
        }
        if !snapshot.is_empty() {
            super::super::zfs::backup::validate_snapshot_name(snapshot)
                .map_err(|e| format!("invalid rollback snapshot name {snapshot:?}: {e}"))?;
        }

        // A recursive change is `zfs set -r`; ZFS applies it to the dataset and
        // every descendant property. Validate the resolved dataset first so a
        // malformed name never reaches argv.
        super::super::zfs::dataset::validate_dataset_path(&dataset).map_err(|e| e.to_string())?;

        // Capture the pre-migration ACLs in a snapshot so the rollback restores
        // exactly what existed, not a re-typed approximation. A recursive
        // migration snapshots the whole tree (`-r`), then reads the captured
        // set back from the snapshot list so the rollback names exactly the
        // datasets that carry `@<snapshot>` — a fresh live listing could miss a
        // dataset created after the snapshot (whose rollback target would not
        // exist) or double-count one created later (never snapshotted).
        let mut captured: Vec<String> = Vec::new();
        if !snapshot.is_empty() {
            let snap = format!("{dataset}@{snapshot}");
            let mut args: Vec<&str> = vec!["snapshot"];
            if recursive {
                args.push("-r");
            }
            args.push(&snap);
            self.run_zfs(&args)
                .await
                .map_err(|e| format!("creating the rollback snapshot {snap}: {e}"))?;
            if recursive {
                match self.snapshotted_datasets(&dataset, snapshot).await {
                    Ok(list) => captured = list,
                    Err(e) => {
                        // The tree-wide snapshot already exists but no type was
                        // applied, so it has no rollback value. Destroy it so a
                        // failed migration leaves nothing behind and the error
                        // names exactly what happened.
                        return Err(self.with_snapshot_cleanup(e, &snap, recursive).await);
                    }
                }
            }
        }

        let target_value = format!("acltype={}", target.as_str());
        let mut args: Vec<&str> = vec!["set"];
        if recursive {
            args.push("-r");
        }
        args.push(&target_value);
        args.push(dataset.as_str());
        if let Err(e) = self.run_zfs(&args).await {
            // Keep the rollback snapshot here: a partial `zfs set` may have
            // re-typed part of the tree, so this snapshot is the only pre-change
            // recovery. Name it so the operator can act (never orphan silently).
            let snap = format!("{dataset}@{snapshot}");
            let err = if snapshot.is_empty() {
                format!("setting acltype on {dataset}: {e}")
            } else {
                format!("setting acltype on {dataset}: {e}; the rollback snapshot {snap} was kept for recovery")
            };
            return Err(err);
        }

        let after = self.dataset_acl_properties(&dataset).await?;
        Ok(AclTypeMigration {
            dataset: dataset.clone(),
            path: clean,
            previous_acltype: properties.acltype.clone(),
            acltype: after.acltype,
            recursive,
            descendants: captured.clone(),
            snapshot: if snapshot.is_empty() {
                String::new()
            } else {
                format!("{dataset}@{snapshot}")
            },
            rollback: rollback_instructions(
                &dataset,
                &properties.acltype,
                snapshot,
                recursive,
                &captured,
            ),
        })
    }

    /// Prefix `err` with the outcome of destroying a rollback snapshot that has
    /// no value because the migration did not complete. Best-effort: a failed
    /// destroy is reported with the exact command so the operator can clean up.
    async fn with_snapshot_cleanup(&self, err: String, snap: &str, recursive: bool) -> String {
        let mut args: Vec<&str> = vec!["destroy"];
        if recursive {
            args.push("-r");
        }
        args.push(snap);
        match self.run_zfs(&args).await {
            Ok(_) => format!(
                "{err}; the rollback snapshot {snap} was removed because no ACL type was changed"
            ),
            Err(ce) => format!(
                "{err}; the rollback snapshot {snap} could not be removed automatically ({ce}) - delete it with `zfs destroy{flag} {snap}`",
                flag = if recursive { " -r" } else { "" }
            ),
        }
    }

    /// The datasets that carry `<snapshot>`, derived from the snapshot list
    /// itself rather than a live dataset listing.
    ///
    /// `zfs list -H -o name -t snapshot -r <dataset>` returns
    /// `<dataset>@<snap>` lines; the descendants are those under `<dataset>/`.
    /// Failing to enumerate is an error (the caller aborts before `zfs set -r`),
    /// never an empty list that would imply a complete base-only rollback.
    async fn snapshotted_datasets(
        &self,
        dataset: &str,
        snapshot: &str,
    ) -> Result<Vec<String>, String> {
        let out = self
            .run_zfs(&["list", "-H", "-o", "name", "-t", "snapshot", "-r", dataset])
            .await
            .map_err(|e| {
                format!("listing snapshots to build the rollback set for {dataset}: {e}")
            })?;
        let suffix = format!("@{snapshot}");
        let prefix = format!("{dataset}/");
        Ok(out
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_suffix(&suffix))
            .filter(|name| name.starts_with(&prefix))
            .map(str::to_string)
            .collect())
    }

    /// The ZFS dataset whose mountpoint contains `clean`.
    ///
    /// Uses `zfs list -H -o name,mountpoint -t filesystem` and picks the
    /// longest mountpoint that is an ancestor of the path, so a nested dataset
    /// wins over its parent. A path under no listed dataset is refused.
    async fn dataset_for_path(&self, clean: &str) -> Result<String, String> {
        let mut best: (String, usize) = (String::new(), 0);
        let out = self
            .run_zfs(&["list", "-H", "-o", "name,mountpoint", "-t", "filesystem"])
            .await?;
        for line in out.lines() {
            let mut fields = line.split('\t');
            let Some(name) = fields.next() else { continue };
            let mountpoint = fields.next().unwrap_or("").trim();
            if mountpoint.is_empty() || mountpoint == "-" || mountpoint == "none" {
                continue;
            }
            let matches = clean == mountpoint
                || clean
                    .strip_prefix(mountpoint)
                    .map(|rest| rest.starts_with('/'))
                    .unwrap_or(false);
            if matches && mountpoint.len() > best.1 {
                best = (name.trim().to_string(), mountpoint.len());
            }
        }
        if best.0.is_empty() {
            return Err(format!(
                "{clean} is not on a ZFS dataset; refusing to change an ACL on a path outside the pool"
            ));
        }
        Ok(best.0)
    }

    /// Run `zfs` through the host-root runner.
    async fn run_zfs(&self, args: &[&str]) -> Result<String, String> {
        let Some(runner) = self.zfs_runner() else {
            return Err(
                "the agent has no ZFS host runner configured, so ACL dataset checks are unavailable"
                    .to_string(),
            );
        };
        run_with(runner, ZFS_BIN, args).await
    }

    /// Run a bundled ACL tool against the bind-mounted host `/var`.
    async fn run_acl_tool(&self, bin: &str, args: &[&str]) -> Result<String, String> {
        self.run_acl_tool_with(bin, args, false).await
    }

    /// Like [`Self::run_acl_tool`], with the recursive-write deadline when
    /// `recursive` is set.
    async fn run_acl_tool_with(
        &self,
        bin: &str,
        args: &[&str],
        recursive: bool,
    ) -> Result<String, String> {
        let runner = if recursive {
            self.recursive_acl_runner()
        } else {
            self.acl_runner()
        };
        let Some(runner) = runner else {
            return Err(
                "the agent has no ACL runner configured, so ACL reads and writes are unavailable"
                    .to_string(),
            );
        };
        run_with(runner, bin, args).await
    }
}

/// Run `bin` with `args` on `runner`, mapping a failure to a clear message.
async fn run_with(
    runner: std::sync::Arc<dyn crate::zfs::runner::Runner>,
    bin: &str,
    args: &[&str],
) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    runner.run(bin, &args).await.map_err(|e| {
        let detail = if e.output.trim().is_empty() {
            e.message.clone()
        } else {
            format!("{bin}: {}", e.output.trim())
        };
        if detail.contains("No such file or directory") || detail.contains("not found") {
            format!("{detail}; the agent image must include the acl tools (getfacl/setfacl)")
        } else {
            detail
        }
    })
}

/// The `setfacl` argv for the access entries.
///
/// `--set` replaces the whole access ACL (so a stale named entry is removed),
/// `-R -P` recurses without following symlinks, and `--` stops option parsing
/// so a path that begins with `-` is still a path. Every element is a separate
/// argv entry: nothing is shell-split.
pub fn access_setfacl_args(access: &[AclEntry], path: &str, recursive: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if recursive {
        args.push("-R".to_string());
        args.push("-P".to_string());
    }
    args.push("--set".to_string());
    args.push(
        access
            .iter()
            .map(AclEntry::setfacl_label)
            .collect::<Vec<_>>()
            .join(","),
    );
    args.push("--".to_string());
    args.push(path.to_string());
    args
}

/// The `setfacl` argv for the default (inheritable) entries.
///
/// `--default --set` replaces the default set; `-R -P` makes a recursive apply
/// touch every descendant directory, which is the "apply to existing files"
/// scope the caller confirmed. Defaults never land on regular files (setfacl
/// skips them), so a recursive default write is directory-only in effect.
pub fn default_setfacl_args(default: &[AclEntry], path: &str, recursive: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if recursive {
        args.push("-R".to_string());
        args.push("-P".to_string());
    }
    args.push("--default".to_string());
    args.push("--set".to_string());
    args.push(
        default
            .iter()
            .map(AclEntry::setfacl_label)
            .collect::<Vec<_>>()
            .join(","),
    );
    args.push("--".to_string());
    args.push(path.to_string());
    args
}

/// Reject an entry set that is not the validated allow-listed shape.
fn validate_entry_set(entries: &[AclEntry]) -> Result<(), String> {
    if entries.is_empty() {
        return Err("the ACL entry list is empty".to_string());
    }
    let mut has_owner = false;
    let mut has_group = false;
    let mut has_other = false;
    for entry in entries {
        match (&entry.tag[..], entry.id) {
            ("user", None) => has_owner = true,
            ("group", None) => has_group = true,
            ("other", _) => has_other = true,
            ("user", Some(_)) | ("group", Some(_)) | ("mask", _) => {}
            (tag, _) => return Err(format!("unsupported ACL tag {tag:?}")),
        }
    }
    if !(has_owner && has_group && has_other) {
        return Err("an ACL must carry user::, group:: and other:: entries".to_string());
    }
    Ok(())
}

/// The canonical in-host path helper for tests: the path must resolve inside
/// [`DATASETS_BASE`].
pub fn confined_path(clean: &str) -> Result<PathBuf, String> {
    if clean != DATASETS_BASE && !clean.starts_with(&format!("{DATASETS_BASE}/")) {
        return Err(format!("path must be inside {DATASETS_BASE}"));
    }
    Ok(Path::new(clean).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numeric_getfacl_with_named_group_and_defaults() {
        let output = "\
# file: /var/mnt/tank/media
# owner: 10001
# group: 10000
user::rwx
group::r-x
group:20005:r-x
mask::r-x
other::---
default:user::rwx
default:group::r-x
default:mask::r-x
default:other::---
";
        let view = parse_getfacl(output).unwrap();
        assert_eq!(view.path, "/var/mnt/tank/media");
        assert_eq!(view.owner, "10001");
        assert_eq!(view.group, "10000");
        assert_eq!(view.access.len(), 5);
        assert_eq!(
            view.access[2],
            AclEntry {
                tag: "group".into(),
                id: Some(20005),
                read: true,
                write: false,
                execute: true,
            }
        );
        assert_eq!(view.access[2].label(), "group:20005:r-x");
        let default = view.default.as_ref().unwrap();
        assert_eq!(default.len(), 4);
        assert_eq!(default[3].label(), "other::---");
    }

    #[test]
    fn getfacl_parser_refuses_names_and_truncated_fields() {
        // A non-numeric id means the caller did not ask for numeric output.
        let named = "# file: /var/mnt/tank/x\nuser::rwx\ngroup:staff:r-x\nmask::r-x\nother::---\n";
        assert!(parse_getfacl(named).unwrap_err().contains("unparsable"));

        let truncated = "# file: /var/mnt/tank/x\nuser::rwx\ngroup::r-x\nmask::r\nother::---\n";
        assert!(parse_getfacl(truncated).is_err());

        assert!(parse_getfacl("").is_err());
    }

    #[test]
    fn setfacl_request_label_is_short_form() {
        let owner = AclEntry {
            tag: "user".into(),
            id: None,
            read: true,
            write: true,
            execute: true,
        };
        assert_eq!(owner.setfacl_label(), "u::rwx");
        let group = AclEntry {
            tag: "group".into(),
            id: Some(10000),
            read: true,
            write: false,
            execute: true,
        };
        assert_eq!(group.setfacl_label(), "g:10000:r-x");
        let mask = AclEntry {
            tag: "mask".into(),
            id: None,
            read: true,
            write: false,
            execute: true,
        };
        assert_eq!(mask.setfacl_label(), "m::r-x");
        let other = AclEntry {
            tag: "other".into(),
            id: None,
            read: false,
            write: false,
            execute: false,
        };
        assert_eq!(other.setfacl_label(), "o::---");
    }

    #[test]
    fn acl_property_parser_accepts_the_real_openzfs_2_4_output() {
        // The exact shape `zfs get -H -o property,value acltype,xattr` prints on
        // OpenZFS 2.4: the stored/reported acltype is `posix`, never the
        // `posixacl` input alias.
        let out = "acltype\tposix\nxattr\tsa\n";
        let parsed = parse_acl_properties(out).expect("real 2.4 output parses");
        assert_eq!(parsed.acltype, "posix");
        assert_eq!(parsed.xattr, "sa");
        assert_eq!(parsed.parsed_acltype, AclType::Posix);
        assert_eq!(parsed.parsed_xattr, Xattr::Sa);
        assert!(parsed.support_error().is_none());
    }

    #[test]
    fn posixacl_is_an_accepted_alias_for_posix() {
        let out = "acltype\tposixacl\nxattr\tsa\n";
        let parsed = parse_acl_properties(out).expect("the alias parses");
        assert_eq!(parsed.acltype, "posixacl");
        assert_eq!(parsed.parsed_acltype, AclType::Posix);
        assert!(parsed.support_error().is_none());
        // Both spellings are equivalent everywhere the type is compared.
        assert!(acl_support_error_raw("posix", "sa").is_none());
        assert!(acl_support_error_raw("posixacl", "sa").is_none());
    }

    #[test]
    fn off_and_nfsv4_are_refused_with_a_clear_message() {
        for (acltype, message) in [
            ("off", "acltype is \"off\""),
            ("noacl", "acltype is \"off\""),
            ("nfsv4", "acltype is \"nfsv4\""),
        ] {
            let err = acl_support_error_raw(acltype, "sa").expect("refused");
            assert!(err.contains(message), "{acltype}: {err}");
            assert!(!err.contains("xattr is"), "{acltype}: {err}");
            assert!(err.contains("set acltype=posix"), "{err}");
        }
    }

    #[test]
    fn unrecognised_property_values_are_refused_not_passed() {
        let err = acl_support_error_raw("posix", "bogus").expect("refused");
        assert!(err.contains("unrecognised xattr"), "{err}");
        let err = acl_support_error_raw("bogus", "sa").expect("refused");
        assert!(err.contains("unrecognised acltype"), "{err}");
        assert!(parse_acl_properties("acltype\tbogus\nxattr\tsa\n").is_err());
        assert!(parse_acl_properties("acltype\tnfsv4\nxattr\tbogus\n").is_err());
    }

    #[test]
    fn xattr_sa_is_required_and_on_is_not_accepted() {
        assert!(acl_support_error_raw("posix", "sa").is_none());
        // `on` means directory-based storage through 2.2 and does not guarantee
        // `sa`; the dataset must say `sa`.
        let on = acl_support_error_raw("posix", "on").expect("refused");
        assert!(on.contains("xattr is \"on\""), "{on}");
        assert!(!on.contains("acltype is"), "{on}");
    }

    #[test]
    fn acl_support_error_names_each_missing_property() {
        let off = acl_support_error(AclType::Off, Xattr::Sa).unwrap();
        assert!(off.contains("acltype is \"off\""), "{off}");
        assert!(!off.contains("xattr is"), "{off}");

        let dir = acl_support_error(AclType::Posix, Xattr::Dir).unwrap();
        assert!(dir.contains("xattr is \"dir\""), "{dir}");
        assert!(!dir.contains("acltype is"), "{dir}");

        let both = acl_support_error(AclType::Nfsv4, Xattr::Dir).unwrap();
        assert!(both.contains("acltype is \"nfsv4\""), "{both}");
        assert!(both.contains("xattr is \"dir\""), "{both}");
    }

    #[test]
    fn entry_set_validation_requires_the_three_base_tags() {
        let good = vec![
            AclEntry {
                tag: "user".into(),
                id: None,
                read: true,
                write: true,
                execute: true,
            },
            AclEntry {
                tag: "group".into(),
                id: None,
                read: true,
                write: false,
                execute: true,
            },
            AclEntry {
                tag: "other".into(),
                id: None,
                read: false,
                write: false,
                execute: false,
            },
        ];
        assert!(validate_entry_set(&good).is_ok());
        assert!(validate_entry_set(&good[..2]).is_err());
        assert!(validate_entry_set(&[]).is_err());
    }

    fn base_entries() -> Vec<AclEntry> {
        vec![
            AclEntry {
                tag: "user".into(),
                id: None,
                read: true,
                write: true,
                execute: true,
            },
            AclEntry {
                tag: "group".into(),
                id: None,
                read: true,
                write: false,
                execute: true,
            },
            AclEntry {
                tag: "group".into(),
                id: Some(20005),
                read: true,
                write: false,
                execute: true,
            },
            AclEntry {
                tag: "mask".into(),
                id: None,
                read: true,
                write: false,
                execute: true,
            },
            AclEntry {
                tag: "other".into(),
                id: None,
                read: false,
                write: false,
                execute: false,
            },
        ]
    }

    #[test]
    fn access_argv_is_argv_only_and_numeric() {
        let args = access_setfacl_args(&base_entries(), "/var/mnt/tank/media", false);
        assert_eq!(
            args,
            vec![
                "--set",
                "u::rwx,g::r-x,g:20005:r-x,m::r-x,o::---",
                "--",
                "/var/mnt/tank/media",
            ]
        );
    }

    #[test]
    fn recursive_access_argv_adds_dash_r_and_dash_p_once() {
        let args = access_setfacl_args(&base_entries(), "/var/mnt/tank/media", true);
        assert_eq!(args[0], "-R");
        assert_eq!(args[1], "-P");
        assert_eq!(args.iter().filter(|a| *a == "-R").count(), 1);
        assert_eq!(args.iter().filter(|a| *a == "-P").count(), 1);
        assert_eq!(args.last().map(String::as_str), Some("/var/mnt/tank/media"));
    }

    #[test]
    fn default_argv_uses_the_default_flag() {
        let args = default_setfacl_args(&base_entries(), "/var/mnt/tank/media", false);
        assert_eq!(
            args,
            vec![
                "--default",
                "--set",
                "u::rwx,g::r-x,g:20005:r-x,m::r-x,o::---",
                "--",
                "/var/mnt/tank/media",
            ]
        );
        let recursive = default_setfacl_args(&base_entries(), "/var/mnt/tank/media", true);
        assert_eq!(recursive[0], "-R");
        assert_eq!(recursive[1], "-P");
        assert_eq!(recursive[2], "--default");
    }

    #[test]
    fn argv_keeps_a_dash_path_after_the_option_terminator() {
        let args = access_setfacl_args(&base_entries(), "/var/mnt/tank/-weird", false);
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dash + 1], "/var/mnt/tank/-weird");
    }

    #[test]
    fn confined_path_stays_under_datasets_base() {
        assert!(confined_path("/var/mnt/tank/media").is_ok());
        assert!(confined_path("/var/mnt").is_ok());
        assert!(confined_path("/etc/passwd").is_err());
        assert!(confined_path("/var/mntx/no").is_err());
    }

    #[test]
    fn acltype_migration_only_offers_posix_and_off() {
        // Only the two implementable targets are exposed as migration targets.
        assert!(AclType::Posix.is_migration_target());
        assert!(AclType::Off.is_migration_target());
        assert!(!AclType::Nfsv4.is_migration_target());
        assert_eq!(supported_acltype_targets(), vec!["posix", "off"]);
    }

    #[test]
    fn acltype_migration_refuses_nfsv4_and_a_no_op() {
        // nfsv4 is refused (FR-ACL-07 stays open) and an unchanged type is a
        // no-op rather than a silent rewrite.
        let err = acltype_migration_error(AclType::Posix, AclType::Nfsv4).unwrap();
        assert!(err.contains("not offered"), "{err}");
        assert!(err.contains("FR-ACL-07"), "{err}");
        let err = acltype_migration_error(AclType::Posix, AclType::Posix).unwrap();
        assert!(err.contains("already uses acltype=posix"), "{err}");
        assert!(acltype_migration_error(AclType::Posix, AclType::Off).is_none());
        assert!(acltype_migration_error(AclType::Off, AclType::Posix).is_none());
    }

    #[test]
    fn rollback_instructions_use_zfs_flag_semantics() {
        // `zfs rollback -r` destroys newer snapshots on the named dataset; a
        // plain rollback would fail once a newer snapshot exists, so the
        // instruction always uses `-r`.
        let single = rollback_instructions("tank/media", "posix", "pre-acltype", false, &[]);
        assert!(
            single.contains("zfs set acltype=posix tank/media"),
            "{single}"
        );
        assert!(
            single.contains("zfs rollback -r tank/media@pre-acltype"),
            "{single}"
        );
        // A non-recursive migration restores only the one dataset (no
        // per-descendant rollback steps) and must never imply a plain
        // (no-flag) rollback.
        assert_eq!(
            single.matches("zfs rollback -r ").count(),
            1,
            "one rollback target only: {single}"
        );
        assert!(
            !single.contains("then `zfs rollback -r tank/media/"),
            "{single}"
        );
        assert!(single.contains("does not translate entries"), "{single}");
    }

    #[test]
    fn rollback_instructions_name_every_snapshotted_descendant() {
        // A recursive snapshot captures the whole tree, but `zfs rollback -r`
        // restores only the named dataset, so each member is rolled back.
        let descendants = vec![
            "tank/media/photos".to_string(),
            "tank/media/photos/2026".to_string(),
        ];
        let text = rollback_instructions("tank/media", "posix", "pre-acltype", true, &descendants);
        assert!(
            text.contains("zfs set acltype=posix -r tank/media"),
            "{text}"
        );
        assert!(
            text.contains("rollback -r tank/media@pre-acltype"),
            "{text}"
        );
        assert!(
            text.contains("rollback -r tank/media/photos@pre-acltype"),
            "{text}"
        );
        assert!(
            text.contains("rollback -r tank/media/photos/2026@pre-acltype"),
            "{text}"
        );
        assert!(text.contains("does not recurse"), "{text}");
    }

    #[test]
    fn rollback_instructions_never_emit_an_empty_snapshot() {
        let text = rollback_instructions("tank/media", "posix", "", false, &[]);
        assert!(
            !text.contains('@'),
            "must not name an empty snapshot: {text}"
        );
        assert!(text.contains("No automatic rollback snapshot"), "{text}");
        assert!(text.contains("zfs set acltype=posix"), "{text}");
    }
}
