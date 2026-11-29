//! Fixed POSIX ACL presets and the service-account lockout guard (FR-ACL).
//!
//! The allow-list of presets maps to POSIX mode bits and base ACL entries, and
//! a preset is refused when it would leave a Naslos service identity without
//! the access it needs (FR-ACL-02). The same module now also builds the typed
//! access/default entry sets the privileged agent turns into `setfacl` argv,
//! infers the preset of a live ACL, and computes effective access for the
//! editor's preview (FR-ACL-03/04/05).
//!
//! Nothing here executes a command: the agent owns `getfacl`/`setfacl` and the
//! filesystem, and the API only ever sends validated, numeric, allow-listed
//! entries (FR-ACL-09).

use std::fmt;
use std::str::FromStr;

/// The fixed ACL preset allow-list.
///
/// Presets are applied as a whole. Free-form ACL text and arbitrary ACL entries
/// are deliberately not accepted (FR-ACL-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AclPreset {
    /// Owner full access; group and others none (`0700`).
    Private,
    /// Owner full access; owning group read and traverse (`0750`).
    GroupRead,
    /// Owner and owning group full access (`0770`, the Naslos dataset access
    /// level; setgid is a separate dataset policy this module never applies).
    GroupWrite,
    /// Owner full access; group and others read and traverse (`0755`).
    PublicRead,
}

impl AclPreset {
    /// Every allowed preset, in the order the API/UI should present them.
    pub const ALL: [Self; 4] = [
        Self::Private,
        Self::GroupRead,
        Self::GroupWrite,
        Self::PublicRead,
    ];

    /// The stable wire name of the preset.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::GroupRead => "group-read",
            Self::GroupWrite => "group-write",
            Self::PublicRead => "public-read",
        }
    }

    /// The permissions the preset grants to one POSIX class.
    pub const fn permissions(self, class: PosixClass) -> PosixPermission {
        match self {
            Self::Private => match class {
                PosixClass::Owner => PosixPermission::READ_WRITE_EXECUTE,
                PosixClass::Group | PosixClass::Other => PosixPermission::NONE,
            },
            Self::GroupRead => match class {
                PosixClass::Owner => PosixPermission::READ_WRITE_EXECUTE,
                PosixClass::Group => PosixPermission::READ_EXECUTE,
                PosixClass::Other => PosixPermission::NONE,
            },
            Self::GroupWrite => match class {
                PosixClass::Owner | PosixClass::Group => PosixPermission::READ_WRITE_EXECUTE,
                PosixClass::Other => PosixPermission::NONE,
            },
            Self::PublicRead => match class {
                PosixClass::Owner => PosixPermission::READ_WRITE_EXECUTE,
                PosixClass::Group | PosixClass::Other => PosixPermission::READ_EXECUTE,
            },
        }
    }

    /// The classic UNIX mode bits (`0700`…`0755`) equivalent to the preset.
    ///
    /// The setgid bit is not part of an ACL preset: this module never sets it,
    /// and dataset creation does not apply it either.
    pub const fn mode_bits(self) -> u16 {
        ((self.permissions(PosixClass::Owner).bits() as u16) << 6)
            | ((self.permissions(PosixClass::Group).bits() as u16) << 3)
            | (self.permissions(PosixClass::Other).bits() as u16)
    }

    /// The base POSIX ACL entries for the preset, in canonical
    /// `u::,g::,m::,o::` order.
    ///
    /// The mask equals the group permissions because a preset on its own adds
    /// no named user or named group entries. [`AclEntrySet`] recomputes the
    /// mask when explicit groups are added.
    pub const fn entries(self) -> [PosixAclEntry; 4] {
        [
            PosixAclEntry {
                tag: PosixTag::UserObj,
                permissions: self.permissions(PosixClass::Owner),
            },
            PosixAclEntry {
                tag: PosixTag::GroupObj,
                permissions: self.permissions(PosixClass::Group),
            },
            PosixAclEntry {
                tag: PosixTag::Mask,
                permissions: self.permissions(PosixClass::Group),
            },
            PosixAclEntry {
                tag: PosixTag::Other,
                permissions: self.permissions(PosixClass::Other),
            },
        ]
    }

    /// A short human label for the preset picker.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Private => "Private",
            Self::GroupRead => "Group read",
            Self::GroupWrite => "Group write",
            Self::PublicRead => "Public read",
        }
    }

    /// A one-line description of what the preset grants.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Private => "Only the owner can read and write.",
            Self::GroupRead => {
                "The owner reads and writes; the owning and selected groups can read."
            }
            Self::GroupWrite => {
                "The owner and the owning/selected groups read and write; others have no access."
            }
            Self::PublicRead => "The owner reads and writes; everyone can read.",
        }
    }

    /// The default `inherit` setting for the preset (directories only).
    pub const fn inherits_by_default(self) -> bool {
        true
    }

    /// The permissions the preset gives `service` on a dataset owned as given.
    ///
    /// POSIX class selection: a matching owner uid wins, then any matching
    /// group id (including supplementary groups), otherwise the other class.
    /// Root bypasses these checks and is not a meaningful subject here; pass
    /// the non-root serving identity.
    pub fn effective_permissions(
        self,
        owner: DatasetOwner,
        service: ServiceAccount<'_>,
    ) -> PosixPermission {
        let class = if service.uid == owner.uid {
            PosixClass::Owner
        } else if service.gids.contains(&owner.gid) {
            PosixClass::Group
        } else {
            PosixClass::Other
        };
        self.permissions(class)
    }

    /// Refuse a preset that would leave the service account without the access
    /// `required` on a dataset owned as given (FR-ACL-02).
    pub fn validate_for_service_account(
        self,
        owner: DatasetOwner,
        service: ServiceAccount<'_>,
        required: AccessRequirement,
    ) -> Result<(), AclError> {
        AclEntrySet::from_preset(self).validate_for_service_account(owner, service, required)
    }
}

impl fmt::Display for AclPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AclPreset {
    type Err = AclError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "private" => Ok(Self::Private),
            "group-read" => Ok(Self::GroupRead),
            "group-write" => Ok(Self::GroupWrite),
            "public-read" => Ok(Self::PublicRead),
            other => Err(AclError::UnknownPreset(other.to_string())),
        }
    }
}

/// The POSIX permission classes a preset can grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PosixClass {
    Owner,
    Group,
    Other,
}

/// A read/write/execute permission set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PosixPermission {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl PosixPermission {
    pub const NONE: Self = Self {
        read: false,
        write: false,
        execute: false,
    };
    pub const READ: Self = Self {
        read: true,
        write: false,
        execute: false,
    };
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        execute: false,
    };
    pub const READ_EXECUTE: Self = Self {
        read: true,
        write: false,
        execute: true,
    };
    pub const READ_WRITE_EXECUTE: Self = Self {
        read: true,
        write: true,
        execute: true,
    };

    /// The permission as three bits (`r=4`, `w=2`, `x=1`).
    pub const fn bits(self) -> u8 {
        ((self.read as u8) << 2) | ((self.write as u8) << 1) | (self.execute as u8)
    }

    /// Whether every permission in `required` is present.
    pub const fn contains(self, required: Self) -> bool {
        self.bits() & required.bits() == required.bits()
    }
}

impl fmt::Display for PosixPermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let read = if self.read { 'r' } else { '-' };
        let write = if self.write { 'w' } else { '-' };
        let execute = if self.execute { 'x' } else { '-' };
        write!(f, "{read}{write}{execute}")
    }
}

/// A typed POSIX ACL tag: one of the four base tags, or a named user/group.
///
/// Named entries are always numeric (`uid`/`gid`); the editor resolves LDAP
/// names to their POSIX ids before the request leaves the API, because the
/// node has no LDAP NSS name service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "id")]
pub enum PosixTag {
    UserObj,
    User(u32),
    GroupObj,
    Group(u32),
    Mask,
    Other,
}

impl PosixTag {
    /// The `getfacl`/`setfacl` tag text, without permissions.
    pub fn label(self) -> String {
        match self {
            Self::UserObj => "user::".to_string(),
            Self::User(uid) => format!("user:{uid}:"),
            Self::GroupObj => "group::".to_string(),
            Self::Group(gid) => format!("group:{gid}:"),
            Self::Mask => "mask::".to_string(),
            Self::Other => "other::".to_string(),
        }
    }

    /// The numeric id of a named entry, if any.
    pub fn id(self) -> Option<u32> {
        match self {
            Self::User(id) | Self::Group(id) => Some(id),
            _ => None,
        }
    }

    fn is_group_class(self) -> bool {
        matches!(self, Self::GroupObj | Self::Group(_))
    }
}

/// One typed POSIX ACL entry. No string command line is produced here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PosixAclEntry {
    pub tag: PosixTag,
    pub permissions: PosixPermission,
}

impl PosixAclEntry {
    /// The entry as `getfacl` prints it, e.g. `group:20005:r-x`. A default
    /// entry is prefixed with `default:` by [`AclEntrySet::default_entries`].
    pub fn label(self) -> String {
        format!("{}{}", self.tag.label(), self.permissions)
    }
}

/// The dataset uid/gid the preset is evaluated against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatasetOwner {
    pub uid: u32,
    pub gid: u32,
}

/// The identity that must retain access after a preset is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceAccount<'a> {
    pub uid: u32,
    /// Primary and supplementary group ids.
    pub gids: &'a [u32],
}

impl<'a> ServiceAccount<'a> {
    pub const fn new(uid: u32, gids: &'a [u32]) -> Self {
        Self { uid, gids }
    }
}

/// The minimum access a caller requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRequirement {
    /// Read and traverse (`r-x`): enough to list and read.
    ReadOnly,
    /// Read, write and traverse (`rwx`): enough to serve and mutate.
    ReadWrite,
}

impl AccessRequirement {
    pub const fn permissions(self) -> PosixPermission {
        match self {
            Self::ReadOnly => PosixPermission::READ_EXECUTE,
            Self::ReadWrite => PosixPermission::READ_WRITE_EXECUTE,
        }
    }
}

/// A preset validation error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AclError {
    #[error(
        "unknown ACL preset {0:?}; allowed presets: private, group-read, group-write, public-read"
    )]
    UnknownPreset(String),
    #[error(
        "preset {preset} would remove the service account's required {needed} access (it would have {effective})"
    )]
    LocksOutServiceAccount {
        preset: AclPreset,
        needed: PosixPermission,
        effective: PosixPermission,
    },
    #[error("a named user entry is not allowed; only extra groups may be selected")]
    NamedUserNotAllowed,
    #[error("group gid 0 and the owner gid are reserved and cannot be selected")]
    ReservedGroup,
}

/// The maximum number of explicit extra groups a request may carry.
pub const MAX_EXTRA_GROUPS: usize = 32;

/// Compute the ACL mask for an entry set: the union of the group class.
///
/// POSIX defines the mask as the union of every group-class entry (owning
/// group and named groups), or `---` when there is no group-class entry.
pub fn group_class_union(entries: &[PosixAclEntry]) -> PosixPermission {
    let mut bits = 0u8;
    for entry in entries.iter().filter(|e| e.tag.is_group_class()) {
        bits |= entry.permissions.bits();
    }
    PosixPermission {
        read: bits & 0b100 != 0,
        write: bits & 0b010 != 0,
        execute: bits & 0b001 != 0,
    }
}

/// A full access-ACL and (on a directory) default-ACL pair.
///
/// This is the validated, typed shape both the agent and the UI exchange. It
/// is built from a preset plus optional extra group gids; arbitrary tags and
/// raw ACL text never reach it (FR-ACL-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclEntrySet {
    pub preset: AclPreset,
    pub access: Vec<PosixAclEntry>,
    /// `None` when default (inheritable) entries are absent, as on a file.
    pub default: Option<Vec<PosixAclEntry>>,
}

impl AclEntrySet {
    /// Build the entry set for `preset` plus explicit extra groups.
    ///
    /// The extra groups are granted exactly the owning-group permissions of
    /// the preset (`group-read` → `r-x`, `group-write` → `rwx`), so a preset
    /// stays a single access level rather than a free-form per-group matrix.
    /// `gid 0` and the owning group gid are refused: root and the owning group
    /// are already represented, and duplicating either makes the rendered ACL
    /// ambiguous. `with_default` adds the matching inheritable (default) set;
    /// it must be `false` for a regular file, which cannot carry default ACLs.
    pub fn for_preset(
        preset: AclPreset,
        owner_gid: u32,
        extra_groups: &[u32],
        with_default: bool,
    ) -> Result<Self, AclError> {
        if extra_groups.len() > MAX_EXTRA_GROUPS {
            return Err(AclError::UnknownPreset(format!(
                "at most {MAX_EXTRA_GROUPS} extra groups are allowed"
            )));
        }
        let mut access: Vec<PosixAclEntry> = Vec::new();
        let owner = PosixAclEntry {
            tag: PosixTag::UserObj,
            permissions: preset.permissions(PosixClass::Owner),
        };
        let group_obj = PosixAclEntry {
            tag: PosixTag::GroupObj,
            permissions: preset.permissions(PosixClass::Group),
        };
        access.push(owner);
        access.push(group_obj);
        let mut seen: Vec<u32> = Vec::new();
        for gid in extra_groups {
            if *gid == 0 || *gid == owner_gid {
                return Err(AclError::ReservedGroup);
            }
            if !seen.contains(gid) {
                seen.push(*gid);
                access.push(PosixAclEntry {
                    tag: PosixTag::Group(*gid),
                    permissions: preset.permissions(PosixClass::Group),
                });
            }
        }
        let mask = PosixAclEntry {
            tag: PosixTag::Mask,
            permissions: group_class_union(&access),
        };
        let other = PosixAclEntry {
            tag: PosixTag::Other,
            permissions: preset.permissions(PosixClass::Other),
        };
        // Canonical order: owner, named users, owning group, named groups,
        // mask, other. There are no named users in an allow-listed preset.
        access.push(mask);
        access.push(other);
        let access = canonical_order(access);
        let default = if with_default {
            Some(
                access
                    .iter()
                    .map(|e| PosixAclEntry {
                        tag: e.tag,
                        permissions: e.permissions,
                    })
                    .collect(),
            )
        } else {
            None
        };
        Ok(Self {
            preset,
            access,
            default,
        })
    }

    /// Build from a preset and derive the preset's own entries with no extra
    /// groups, with no default set.
    pub fn from_preset(preset: AclPreset) -> Self {
        Self {
            preset,
            access: canonical_order(preset.entries().to_vec()),
            default: None,
        }
    }

    /// Whether this set has default (inheritable) entries.
    pub fn has_default(&self) -> bool {
        self.default
            .as_ref()
            .map(|d| !d.is_empty())
            .unwrap_or(false)
    }

    /// Every tag/permission in the access set, with the mask recomputed so a
    /// caller cannot smuggle a mask narrower than the group class.
    pub fn normalised(mut self) -> Self {
        self.access = canonical_order(normalise_entries(self.access));
        if let Some(default) = self.default.take() {
            self.default = Some(canonical_order(normalise_entries(default)));
        }
        self
    }

    /// Validate that the set is a legal, allow-listed ACL shape.
    ///
    /// The access class must match the named preset's owner/group/other bits,
    /// extra entries must be named groups only, and the mask must equal the
    /// group-class union. This is the API's last check before a write reaches
    /// the agent.
    pub fn validate(&self) -> Result<(), AclError> {
        let expected_owner = self.preset.permissions(PosixClass::Owner);
        let expected_group = self.preset.permissions(PosixClass::Group);
        let expected_other = self.preset.permissions(PosixClass::Other);
        self.validate_class(&self.access, expected_owner, expected_group, expected_other)?;
        if let Some(default) = &self.default {
            if !default.is_empty() {
                self.validate_class(default, expected_owner, expected_group, expected_other)?;
            }
        }
        Ok(())
    }

    fn validate_class(
        &self,
        entries: &[PosixAclEntry],
        owner: PosixPermission,
        group: PosixPermission,
        other: PosixPermission,
    ) -> Result<(), AclError> {
        let mut user_obj = None;
        let mut group_obj = None;
        let mut other_entry = None;
        let mut mask = None;
        let mut groups: Vec<u32> = Vec::new();
        for entry in entries {
            match entry.tag {
                PosixTag::UserObj => user_obj = Some(entry.permissions),
                PosixTag::GroupObj => group_obj = Some(entry.permissions),
                PosixTag::Other => other_entry = Some(entry.permissions),
                PosixTag::Mask => mask = Some(entry.permissions),
                PosixTag::User(_) => return Err(AclError::NamedUserNotAllowed),
                PosixTag::Group(gid) => {
                    if gid == 0 || groups.contains(&gid) {
                        return Err(AclError::ReservedGroup);
                    }
                    groups.push(gid);
                }
            }
        }
        if user_obj != Some(owner) || group_obj != Some(group) || other_entry != Some(other) {
            return Err(AclError::UnknownPreset(format!(
                "entries do not describe the {} preset",
                self.preset
            )));
        }
        let union = group_class_union(entries);
        if mask != Some(union) {
            return Err(AclError::UnknownPreset(
                "the ACL mask must equal the group-class permissions".to_string(),
            ));
        }
        Ok(())
    }

    /// The effective permission the set grants `service`.
    ///
    /// POSIX order: a matching owner uid wins and is never masked; then a
    /// named user entry (masked); then any matching named group or the owning
    /// group (masked); otherwise the other class (unmasked). This mirrors the
    /// kernel's access check and the `getfacl -e` view.
    pub fn effective_permissions(
        &self,
        owner: DatasetOwner,
        service: ServiceAccount<'_>,
    ) -> PosixPermission {
        let mask = find_entry(&self.access, PosixTag::Mask);
        if service.uid == owner.uid {
            return find_entry(&self.access, PosixTag::UserObj).unwrap_or(PosixPermission::NONE);
        }
        if let Some(p) = find_entry(&self.access, PosixTag::User(service.uid)) {
            return cap(p, mask);
        }
        let mut group_matched = false;
        let mut granted = PosixPermission::NONE;
        for gid in service.gids {
            if let Some(p) = find_entry(&self.access, PosixTag::Group(*gid)) {
                group_matched = true;
                granted = union(granted, p);
            }
        }
        if service.gids.contains(&owner.gid) {
            if let Some(p) = find_entry(&self.access, PosixTag::GroupObj) {
                group_matched = true;
                granted = union(granted, p);
            }
        }
        if group_matched {
            return cap(granted, mask);
        }
        find_entry(&self.access, PosixTag::Other).unwrap_or(PosixPermission::NONE)
    }

    /// Refuse a set that would leave `service` without `required` access
    /// (FR-ACL-02).
    pub fn validate_for_service_account(
        &self,
        owner: DatasetOwner,
        service: ServiceAccount<'_>,
        required: AccessRequirement,
    ) -> Result<(), AclError> {
        let needed = required.permissions();
        let effective = self.effective_permissions(owner, service);
        if effective.contains(needed) {
            Ok(())
        } else {
            Err(AclError::LocksOutServiceAccount {
                preset: self.preset,
                needed,
                effective,
            })
        }
    }

    /// The `setfacl --set` arguments for the access entries, e.g.
    /// `u::rwx,g::r-x,g:20005:r-x,m::r-x,o::---`.
    ///
    /// The caller passes each joined argument as one argv element; nothing is
    /// shell-split (FR-ACL-09).
    pub fn access_acl_argument(&self) -> String {
        self.access
            .iter()
            .map(short_label)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The `setfacl --default --set` argument, or `None` without defaults.
    pub fn default_acl_argument(&self) -> Option<String> {
        self.default
            .as_ref()
            .filter(|d| !d.is_empty())
            .map(|d| d.iter().map(short_label).collect::<Vec<_>>().join(","))
    }
}

/// `setfacl` short tag form (`u:`, `g:`, `m:`, `o:`) for one entry.
fn short_label(entry: &PosixAclEntry) -> String {
    let prefix = match entry.tag {
        PosixTag::UserObj => "u".to_string(),
        PosixTag::User(id) => format!("u:{id}"),
        PosixTag::GroupObj => "g".to_string(),
        PosixTag::Group(id) => format!("g:{id}"),
        PosixTag::Mask => "m".to_string(),
        PosixTag::Other => "o".to_string(),
    };
    if matches!(
        entry.tag,
        PosixTag::UserObj | PosixTag::GroupObj | PosixTag::Mask | PosixTag::Other
    ) {
        format!("{prefix}::{}", entry.permissions)
    } else {
        format!("{prefix}:{}", entry.permissions)
    }
}

fn find_entry(entries: &[PosixAclEntry], tag: PosixTag) -> Option<PosixPermission> {
    entries.iter().find(|e| e.tag == tag).map(|e| e.permissions)
}

fn union(a: PosixPermission, b: PosixPermission) -> PosixPermission {
    PosixPermission {
        read: a.read || b.read,
        write: a.write || b.write,
        execute: a.execute || b.execute,
    }
}

/// Apply an ACL mask to a group-class grant.
fn cap(granted: PosixPermission, mask: Option<PosixPermission>) -> PosixPermission {
    match mask {
        Some(mask) => PosixPermission {
            read: granted.read && mask.read,
            write: granted.write && mask.write,
            execute: granted.execute && mask.execute,
        },
        None => granted,
    }
}

/// Canonical ACL order: `user::`, `user:*`, `group::`, `group:*`, `mask::`,
/// `other::`.
fn canonical_order(entries: Vec<PosixAclEntry>) -> Vec<PosixAclEntry> {
    let rank = |tag: PosixTag| match tag {
        PosixTag::UserObj => 0,
        PosixTag::User(_) => 1,
        PosixTag::GroupObj => 2,
        PosixTag::Group(_) => 3,
        PosixTag::Mask => 4,
        PosixTag::Other => 5,
    };
    let mut sorted = entries;
    sorted.sort_by_key(|e| (rank(e.tag), e.tag.id().unwrap_or(0)));
    sorted
}

/// Drop any mask entry and append the recomputed group-class union.
fn normalise_entries(mut entries: Vec<PosixAclEntry>) -> Vec<PosixAclEntry> {
    entries.retain(|e| !matches!(e.tag, PosixTag::Mask));
    let mask = group_class_union(&entries);
    entries.push(PosixAclEntry {
        tag: PosixTag::Mask,
        permissions: mask,
    });
    entries
}

/// Parse `getfacl -p -n --absolute-names` output for one path.
///
/// The parser is deliberately strict about the lines it consumes: it accepts
/// the `#` comment/header lines `getfacl` emits, the four base tags, named
/// numeric user/group entries and `default:`-prefixed entries, and refuses a
/// truncated or unparsable permission field instead of guessing. Names (rather
/// than numbers) are refused: the node runs `getfacl --numeric`, so a name
/// would mean the caller did not request numeric output.
///
/// A per-entry `#effective:` suffix (printed when the mask is narrower than an
/// entry) is tolerated and ignored, matching the agent-side parser, so output
/// captured with or without `getfacl -E` parses to the same entry set.
pub fn parse_getfacl(output: &str) -> Result<ParsedAcl, AclError> {
    let mut access: Vec<PosixAclEntry> = Vec::new();
    let mut default: Vec<PosixAclEntry> = Vec::new();
    let mut header = ParsedAclHeader::default();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            let comment = comment.trim();
            if let Some(rest) = comment.strip_prefix("file:") {
                header.path = rest.trim().to_string();
            } else if let Some(rest) = comment.strip_prefix("owner:") {
                header.owner = rest.trim().to_string();
            } else if let Some(rest) = comment.strip_prefix("group:") {
                header.group = rest.trim().to_string();
            }
            continue;
        }
        let (is_default, body) = match line.strip_prefix("default:") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let entry = parse_entry(body)?;
        if is_default {
            default.push(entry);
        } else {
            access.push(entry);
        }
    }
    if access.is_empty() {
        return Err(AclError::UnknownPreset(
            "getfacl output contained no access entries".to_string(),
        ));
    }
    Ok(ParsedAcl {
        header,
        access: canonical_order(access),
        default: if default.is_empty() {
            None
        } else {
            Some(canonical_order(default))
        },
    })
}

/// The `#` header lines `getfacl` prints for a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedAclHeader {
    pub path: String,
    pub owner: String,
    pub group: String,
}

/// A parsed live ACL: its header and typed entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAcl {
    pub header: ParsedAclHeader,
    pub access: Vec<PosixAclEntry>,
    pub default: Option<Vec<PosixAclEntry>>,
}

impl ParsedAcl {
    /// Infer the allow-listed preset that best matches the access entries.
    ///
    /// The match is on the owner/group/other classes only, ignoring the mask
    /// and any named entries, so a live ACL that drifted (for example via
    /// `chmod` or a named entry) still maps to the closest preset. `None` when
    /// the classes match no preset, which the UI must present as "custom".
    pub fn infer_preset(&self) -> Option<AclPreset> {
        let owner = find_entry(&self.access, PosixTag::UserObj)?;
        let group = find_entry(&self.access, PosixTag::GroupObj)?;
        let other = find_entry(&self.access, PosixTag::Other)?;
        AclPreset::ALL.into_iter().find(|preset| {
            preset.permissions(PosixClass::Owner) == owner
                && preset.permissions(PosixClass::Group) == group
                && preset.permissions(PosixClass::Other) == other
        })
    }

    /// Named group gids present in the access entries (canonical order).
    pub fn extra_group_gids(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for entry in &self.access {
            if let PosixTag::Group(gid) = entry.tag {
                if !out.contains(&gid) {
                    out.push(gid);
                }
            }
        }
        out
    }
}

/// Strip the advisory `#effective:` comment `getfacl` appends to an entry when
/// the mask is narrower than the entry's own bits (`group::r-x\t#effective:r--`).
///
/// The comment restates what the mask entry already says, so dropping it keeps
/// the parsed set identical whether the output was captured with or without
/// `getfacl -E`. Without this, a masked entry (the normal state of a file under
/// a read-only default ACL) is refused as an unparsable permission field.
fn strip_effective_comment(body: &str) -> &str {
    match body.find('#') {
        Some(idx) => body[..idx].trim_end(),
        None => body.trim_end(),
    }
}

fn parse_entry(body: &str) -> Result<PosixAclEntry, AclError> {
    let body = strip_effective_comment(body);
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 3 {
        return Err(AclError::UnknownPreset(format!(
            "unparsable ACL entry {body:?}"
        )));
    }
    let tag = match (parts[0], parts[1]) {
        ("user", "") => PosixTag::UserObj,
        ("group", "") => PosixTag::GroupObj,
        ("mask", "") => PosixTag::Mask,
        ("other", "") => PosixTag::Other,
        ("user", id) => PosixTag::User(parse_numeric_id(id, body)?),
        ("group", id) => PosixTag::Group(parse_numeric_id(id, body)?),
        (tag, _) => {
            return Err(AclError::UnknownPreset(format!(
                "unsupported ACL tag {tag:?} in {body:?}"
            )))
        }
    };
    let permissions = parse_permissions(parts[2])
        .ok_or_else(|| AclError::UnknownPreset(format!("invalid permission field in {body:?}")))?;
    Ok(PosixAclEntry { tag, permissions })
}

fn parse_numeric_id(value: &str, body: &str) -> Result<u32, AclError> {
    value.parse::<u32>().map_err(|_| {
        AclError::UnknownPreset(format!(
            "ACL entry {body:?} is not numeric; request numeric getfacl output"
        ))
    })
}

/// Parse an `rwx` permission field (`-` for none). Any other character is an
/// error, so a `+`/`.` style suffix or a truncated field never passes silently.
pub fn parse_permissions(field: &str) -> Option<PosixPermission> {
    let bytes = field.as_bytes();
    if bytes.len() != 3 {
        return None;
    }
    let mut read = false;
    let mut write = false;
    let mut execute = false;
    match bytes[0] {
        b'r' => read = true,
        b'-' => {}
        _ => return None,
    }
    match bytes[1] {
        b'w' => write = true,
        b'-' => {}
        _ => return None,
    }
    match bytes[2] {
        b'x' => execute = true,
        b'-' => {}
        _ => return None,
    }
    Some(PosixPermission {
        read,
        write,
        execute,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: DatasetOwner = DatasetOwner {
        uid: 10001,
        gid: 10000,
    };

    #[test]
    fn preset_allow_list_maps_to_posix_mode_and_entries() {
        assert_eq!(PosixPermission::NONE.bits(), 0o0);
        assert_eq!(PosixPermission::READ.bits(), 0o4);
        assert_eq!(PosixPermission::READ_WRITE.bits(), 0o6);
        assert_eq!(PosixPermission::READ_EXECUTE.bits(), 0o5);
        assert_eq!(PosixPermission::READ_WRITE_EXECUTE.bits(), 0o7);

        assert_eq!(AclPreset::Private.mode_bits(), 0o700);
        assert_eq!(AclPreset::GroupRead.mode_bits(), 0o750);
        assert_eq!(AclPreset::GroupWrite.mode_bits(), 0o770);
        assert_eq!(AclPreset::PublicRead.mode_bits(), 0o755);

        for preset in AclPreset::ALL {
            let entries = preset.entries();
            assert_eq!(
                entries[0],
                PosixAclEntry {
                    tag: PosixTag::UserObj,
                    permissions: preset.permissions(PosixClass::Owner),
                }
            );
            assert_eq!(
                entries[1],
                PosixAclEntry {
                    tag: PosixTag::GroupObj,
                    permissions: preset.permissions(PosixClass::Group),
                }
            );
            assert_eq!(
                entries[2],
                PosixAclEntry {
                    tag: PosixTag::Mask,
                    permissions: preset.permissions(PosixClass::Group),
                }
            );
            assert_eq!(
                entries[3],
                PosixAclEntry {
                    tag: PosixTag::Other,
                    permissions: preset.permissions(PosixClass::Other),
                }
            );
        }
    }

    #[test]
    fn preset_names_round_trip_and_unknown_names_are_refused() {
        for preset in AclPreset::ALL {
            assert_eq!(preset.as_str().parse::<AclPreset>(), Ok(preset));
        }
        assert_eq!(
            "public-write".parse::<AclPreset>(),
            Err(AclError::UnknownPreset("public-write".into()))
        );
        assert!("Public-Read".parse::<AclPreset>().is_err());
        assert!("".parse::<AclPreset>().is_err());
    }

    #[test]
    fn every_preset_keeps_owner_full_access() {
        for preset in AclPreset::ALL {
            assert_eq!(
                preset.permissions(PosixClass::Owner),
                PosixPermission::READ_WRITE_EXECUTE
            );
        }
    }

    #[test]
    fn no_preset_grants_world_write() {
        for preset in AclPreset::ALL {
            assert!(!preset.permissions(PosixClass::Other).write, "{preset}");
        }
    }

    #[test]
    fn effective_permissions_follow_owner_group_other() {
        let group_member = ServiceAccount::new(65532, &[10000, 65532]);
        assert_eq!(
            AclPreset::GroupWrite.effective_permissions(OWNER, group_member),
            PosixPermission::READ_WRITE_EXECUTE
        );

        let outsider = ServiceAccount::new(65532, &[65532]);
        assert_eq!(
            AclPreset::GroupWrite.effective_permissions(OWNER, outsider),
            PosixPermission::NONE
        );

        let dataset_owner = ServiceAccount::new(10001, &[]);
        assert_eq!(
            AclPreset::Private.effective_permissions(OWNER, dataset_owner),
            PosixPermission::READ_WRITE_EXECUTE
        );
    }

    #[test]
    fn preset_that_locks_out_the_service_account_is_refused() {
        let outsider = ServiceAccount::new(65532, &[65532]);
        for preset in [
            AclPreset::Private,
            AclPreset::GroupRead,
            AclPreset::GroupWrite,
        ] {
            assert_eq!(
                preset.validate_for_service_account(OWNER, outsider, AccessRequirement::ReadWrite),
                Err(AclError::LocksOutServiceAccount {
                    preset,
                    needed: PosixPermission::READ_WRITE_EXECUTE,
                    effective: PosixPermission::NONE,
                })
            );
        }

        let group_member = ServiceAccount::new(65532, &[10000]);
        assert!(AclPreset::GroupWrite
            .validate_for_service_account(OWNER, group_member, AccessRequirement::ReadWrite)
            .is_ok());
        assert_eq!(
            AclPreset::GroupRead.validate_for_service_account(
                OWNER,
                group_member,
                AccessRequirement::ReadWrite
            ),
            Err(AclError::LocksOutServiceAccount {
                preset: AclPreset::GroupRead,
                needed: PosixPermission::READ_WRITE_EXECUTE,
                effective: PosixPermission::READ_EXECUTE,
            })
        );
    }

    #[test]
    fn parses_getfacl_numeric_output_with_defaults_and_named_groups() {
        let output = "\
# file: /var/mnt/tank/media
# owner: 10001
# group: 10000
user::rwx
group::r-x
group:20005:r-x
group:20006:-w-
mask::rwx
other::---
default:user::rwx
default:group::r-x
default:mask::r-x
default:other::---
";
        let parsed = parse_getfacl(output).unwrap();
        assert_eq!(parsed.header.path, "/var/mnt/tank/media");
        assert_eq!(parsed.header.owner, "10001");
        assert_eq!(parsed.access.len(), 6);
        assert_eq!(
            parsed.access[2],
            PosixAclEntry {
                tag: PosixTag::Group(20005),
                permissions: PosixPermission::READ_EXECUTE,
            }
        );
        assert_eq!(
            parsed.access[3],
            PosixAclEntry {
                tag: PosixTag::Group(20006),
                permissions: PosixPermission {
                    read: false,
                    write: true,
                    execute: false,
                },
            }
        );
        let default = parsed.default.unwrap();
        assert_eq!(default.len(), 4);
        assert_eq!(default.last().unwrap().tag, PosixTag::Other);
    }

    #[test]
    fn getfacl_parser_refuses_named_entries_and_bad_permissions() {
        let named = "# file: /x\nuser::rwx\ngroup:staff:r-x\nmask::r-x\nother::---\n";
        assert!(parse_getfacl(named).is_err());

        let plus = "# file: /x\nuser::rwx+\ngroup::r-x\nmask::r-x\nother::---\n";
        assert!(parse_getfacl(plus).is_err());

        assert!(parse_getfacl("").is_err());
        assert!(parse_getfacl("# file: /x\n").is_err());
    }

    /// A mask-narrowed entry carries an advisory `#effective:` suffix. Both
    /// shapes must parse to the same set, otherwise the editor cannot read a
    /// file under a read-only default ACL. Regression for FR-ACL-03.
    #[test]
    fn getfacl_parser_tolerates_the_effective_comment() {
        let with_comments = "\
# file: /var/mnt/tank/media/note.txt
# owner: 10001
# group: 10000
user::rw-
group::r-x\t#effective:r--
group:23585:r-x\t#effective:r--
mask::r--
other::---
default:user::rwx
default:group::r-x\t#effective:r--
default:mask::r-x
default:other::---
";
        let without_comments = "\
# file: /var/mnt/tank/media/note.txt
# owner: 10001
# group: 10000
user::rw-
group::r-x
group:23585:r-x
mask::r--
other::---
default:user::rwx
default:group::r-x
default:mask::r-x
default:other::---
";
        let a = parse_getfacl(with_comments).expect("effective comments must parse");
        let b = parse_getfacl(without_comments).expect("plain output must parse");
        assert_eq!(a, b);
        assert_eq!(
            a.access
                .iter()
                .find(|e| e.tag == PosixTag::Group(23585))
                .map(|e| e.permissions),
            Some(PosixPermission::READ_EXECUTE)
        );
        let default = a.default.expect("default entries");
        assert_eq!(default.len(), 4);
        assert!(default.iter().all(|e| matches!(
            e.tag,
            PosixTag::UserObj | PosixTag::GroupObj | PosixTag::Mask | PosixTag::Other
        )));
    }

    /// The suffix strip must not weaken strictness: a real name, a `+` suffix
    /// or a truncated field is still refused, and a mid-line `#` does not make
    /// a bad tag acceptable.
    #[test]
    fn getfacl_parser_stays_strict_after_stripping_the_comment() {
        assert!(parse_getfacl("# file: /x\nuser::rwx+#effective:rwx\n").is_err());
        assert!(parse_getfacl("# file: /x\ngroup:staff:r-x\t#effective:r--\n").is_err());
        assert!(parse_getfacl("# file: /x\ngroup::r-\t#effective:r--\n").is_err());
    }

    #[test]
    fn permissions_round_trip_the_bits() {
        assert_eq!(
            parse_permissions("rwx"),
            Some(PosixPermission::READ_WRITE_EXECUTE)
        );
        assert_eq!(
            parse_permissions("r-x"),
            Some(PosixPermission::READ_EXECUTE)
        );
        assert_eq!(parse_permissions("---"), Some(PosixPermission::NONE));
        assert_eq!(parse_permissions("r--"), Some(PosixPermission::READ));
        assert_eq!(parse_permissions("rw"), None);
        assert_eq!(parse_permissions("rwa"), None);
    }

    #[test]
    fn mask_is_the_union_of_the_group_class() {
        let entries = vec![
            PosixAclEntry {
                tag: PosixTag::GroupObj,
                permissions: PosixPermission::READ,
            },
            PosixAclEntry {
                tag: PosixTag::Group(20005),
                permissions: PosixPermission::READ_WRITE_EXECUTE,
            },
        ];
        assert_eq!(
            group_class_union(&entries),
            PosixPermission::READ_WRITE_EXECUTE
        );
        assert_eq!(group_class_union(&[]), PosixPermission::NONE);
        // Owner and other entries never widen the mask.
        let owner_only = vec![PosixAclEntry {
            tag: PosixTag::UserObj,
            permissions: PosixPermission::READ_WRITE_EXECUTE,
        }];
        assert_eq!(group_class_union(&owner_only), PosixPermission::NONE);
    }

    #[test]
    fn for_preset_with_extra_groups_recomputes_a_wider_mask() {
        let set = AclEntrySet::for_preset(AclPreset::GroupRead, 10000, &[20005], true).unwrap();
        assert_eq!(
            set.access_acl_argument(),
            "u::rwx,g::r-x,g:20005:r-x,m::r-x,o::---"
        );
        assert!(set.has_default());
        // A read preset with a named group grants exactly the group read bits.
        let group_entry = set
            .access
            .iter()
            .find(|e| e.tag == PosixTag::Group(20005))
            .unwrap();
        assert_eq!(group_entry.permissions, PosixPermission::READ_EXECUTE);
    }

    #[test]
    fn for_preset_refuses_the_owner_gid_and_gid_zero() {
        assert_eq!(
            AclEntrySet::for_preset(AclPreset::GroupWrite, 10000, &[10000], false),
            Err(AclError::ReservedGroup)
        );
        assert_eq!(
            AclEntrySet::for_preset(AclPreset::GroupWrite, 10000, &[0], false),
            Err(AclError::ReservedGroup)
        );
    }

    #[test]
    fn for_preset_without_inherit_has_no_default_entries() {
        let set = AclEntrySet::for_preset(AclPreset::Private, 10000, &[], false).unwrap();
        assert!(!set.has_default());
        assert!(set.default_acl_argument().is_none());
    }

    #[test]
    fn default_argument_is_the_same_entry_list() {
        let set = AclEntrySet::for_preset(AclPreset::GroupWrite, 10000, &[20005], true).unwrap();
        assert_eq!(
            set.default_acl_argument().as_deref(),
            Some("u::rwx,g::rwx,g:20005:rwx,m::rwx,o::---")
        );
    }

    #[test]
    fn validate_accepts_a_built_set_and_rejects_a_tampered_one() {
        let set = AclEntrySet::for_preset(AclPreset::GroupRead, 10000, &[20005], true).unwrap();
        assert!(set.validate().is_ok());

        let mut tampered = set.clone();
        // A named user is outside the allow-list.
        tampered.access.push(PosixAclEntry {
            tag: PosixTag::User(10050),
            permissions: PosixPermission::READ,
        });
        assert!(tampered.validate().is_err());

        let mut wrong_class = set;
        for entry in &mut wrong_class.access {
            if entry.tag == PosixTag::Other {
                entry.permissions = PosixPermission::READ_WRITE_EXECUTE;
            }
        }
        assert!(wrong_class.validate().is_err());
    }

    #[test]
    fn infer_preset_matches_the_owner_group_other_classes() {
        let parsed =
            parse_getfacl("# file: /x\nuser::rwx\ngroup::rwx\nmask::rwx\nother::---\n").unwrap();
        assert_eq!(parsed.infer_preset(), Some(AclPreset::GroupWrite));

        // public-read is exactly rwx / r-x / r-x.
        let public =
            parse_getfacl("# file: /x\nuser::rwx\ngroup::r-x\nmask::r-x\nother::r-x\n").unwrap();
        assert_eq!(public.infer_preset(), Some(AclPreset::PublicRead));

        let drifted =
            parse_getfacl("# file: /x\nuser::rwx\ngroup::r-x\nmask::r-x\nother::--x\n").unwrap();
        // rwx / r-x / --x is not a preset, so it must read as custom.
        assert_eq!(drifted.infer_preset(), None);
    }

    #[test]
    fn extra_group_gids_lists_only_named_groups() {
        let parsed = parse_getfacl(
            "# file: /x\nuser::rwx\ngroup::r-x\ngroup:20005:r-x\ngroup:20006:r-x\nmask::r-x\nother::---\n",
        )
        .unwrap();
        assert_eq!(parsed.extra_group_gids(), vec![20005, 20006]);
    }

    #[test]
    fn effective_access_honours_the_mask_and_named_groups() {
        // group-write on a directory owned 10001:10000 with an extra group.
        let set = AclEntrySet::for_preset(AclPreset::GroupWrite, 10000, &[20005], false).unwrap();
        let owner = DatasetOwner {
            uid: 10001,
            gid: 10000,
        };
        // The owner always gets the owner class.
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10001, &[])),
            PosixPermission::READ_WRITE_EXECUTE
        );
        // The owning group gets the group class.
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10050, &[10000])),
            PosixPermission::READ_WRITE_EXECUTE
        );
        // The named group gets the group class too.
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10060, &[20005])),
            PosixPermission::READ_WRITE_EXECUTE
        );
        // An outsider falls through to other (none).
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10070, &[30000])),
            PosixPermission::NONE
        );
    }

    #[test]
    fn effective_access_is_capped_by_the_mask() {
        let mut set = AclEntrySet::for_preset(AclPreset::GroupWrite, 10000, &[], false).unwrap();
        // Narrow the mask to read-only: the group class loses w/x.
        for entry in &mut set.access {
            if entry.tag == PosixTag::Mask {
                entry.permissions = PosixPermission::READ;
            }
        }
        let owner = DatasetOwner {
            uid: 10001,
            gid: 10000,
        };
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10050, &[10000])),
            PosixPermission::READ
        );
        // The owner is never masked.
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10001, &[])),
            PosixPermission::READ_WRITE_EXECUTE
        );
    }

    #[test]
    fn effective_access_named_user_entry_wins_over_groups() {
        let mut set = AclEntrySet::for_preset(AclPreset::GroupRead, 10000, &[], false).unwrap();
        set.access.push(PosixAclEntry {
            tag: PosixTag::User(10050),
            permissions: PosixPermission::READ_WRITE_EXECUTE,
        });
        let owner = DatasetOwner {
            uid: 10001,
            gid: 10000,
        };
        // The named user entry is masked by the r-x mask, so write is dropped.
        assert_eq!(
            set.effective_permissions(owner, ServiceAccount::new(10050, &[10000])),
            PosixPermission::READ_EXECUTE
        );
    }

    #[test]
    fn read_only_requirement_accepts_read_presets() {
        let outsider = ServiceAccount::new(65532, &[65532]);
        assert!(AclPreset::PublicRead
            .validate_for_service_account(OWNER, outsider, AccessRequirement::ReadOnly)
            .is_ok());
        assert!(AclPreset::PublicRead
            .validate_for_service_account(OWNER, outsider, AccessRequirement::ReadWrite)
            .is_err());

        let group_member = ServiceAccount::new(65532, &[10000]);
        assert!(AclPreset::GroupRead
            .validate_for_service_account(OWNER, group_member, AccessRequirement::ReadOnly)
            .is_ok());
        assert!(AclPreset::Private
            .validate_for_service_account(OWNER, outsider, AccessRequirement::ReadOnly)
            .is_err());
    }
}
