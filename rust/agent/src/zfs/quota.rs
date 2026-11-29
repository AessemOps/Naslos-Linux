//! Per-user and per-group ZFS quotas (FR-QUO).
//!
//! Talos and the agent have **no NSS/LDAP name resolution**, so every quota is
//! addressed by a numeric POSIX id and read back numerically:
//!
//! ```text
//! zfs set userquota@<uid>=<bytes> <dataset>
//! zfs set groupquota@<gid>=<bytes> <dataset>
//! zfs userspace -Hp -n -o type,name,used,quota <dataset>
//! zfs groupspace -Hp -n -o type,name,used,quota <dataset>
//! ```
//!
//! The API resolves LDAP names to ids and back; the agent only ever sees a
//! validated dataset and a numeric id, so a name can never reach an argv
//! element and `zfs` never has to consult a NSS database it does not have.
//!
//! `userobjquota`/`groupobjquota` (quotas on the number of objects) are not
//! implemented and are `[OPEN]` in FR-QUO-07.

use super::dataset::validate_dataset_path;
use super::validation::{ZfsError, ZfsResult};
use super::{ZfsClient, ZFS_BIN};
use crate::invalid;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The lowest POSIX id a quota may be set for. `0` (root) is always refused and
/// ids below this bound are the node's system range, not a Naslos identity.
pub const MIN_QUOTA_ID: u32 = 1000;

/// Which POSIX space a quota belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaKind {
    User,
    Group,
}

impl QuotaKind {
    /// Parse the wire value. Anything else is refused, so a typo cannot select
    /// a different ZFS property.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
        }
    }

    /// The `zfs` subcommand that reports usage for this space.
    fn space_command(self) -> &'static str {
        match self {
            Self::User => "userspace",
            Self::Group => "groupspace",
        }
    }

    /// The `zfs` property prefix a quota is stored in.
    fn property(self) -> &'static str {
        match self {
            Self::User => "userquota",
            Self::Group => "groupquota",
        }
    }
}

/// One id's usage and quota on a dataset. `quota_bytes: None` means "no quota"
/// (ZFS's `-`/`none`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaEntry {
    pub id: u32,
    #[serde(rename = "usedBytes")]
    pub used_bytes: u64,
    #[serde(rename = "quotaBytes")]
    pub quota_bytes: Option<u64>,
}

/// Validate a POSIX id a quota may target.
pub fn validate_quota_id(id: u32) -> ZfsResult<()> {
    if id == 0 {
        return Err(invalid!("a quota cannot target root (id 0)"));
    }
    if id < MIN_QUOTA_ID {
        return Err(invalid!(
            "id {id} is in the system range (below {MIN_QUOTA_ID}); set quotas for a directory user or group"
        ));
    }
    Ok(())
}

/// Parse `zfs userspace`/`groupspace -Hp -n` output into entries keyed by id.
///
/// The requested columns are `type,name,used,quota`; a three-column line
/// (`name,used,quota`) is also accepted so a host that omits `type` still
/// parses. ZFS prints `-` for an unset quota and may print `-` for `used` on a
/// row that only carries a quota. Rows with a non-numeric id are skipped, and
/// duplicate ids (ZFS can report one id per id-type) collapse to the larger
/// usage/quota so a listing never double-counts.
pub fn parse_space_output(out: &str) -> Vec<QuotaEntry> {
    let mut entries: BTreeMap<u32, QuotaEntry> = BTreeMap::new();
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let (id_field, used_field, quota_field) = match fields.as_slice() {
            [_, id, used, quota, ..] => (*id, *used, *quota),
            [id, used, quota] => (*id, *used, *quota),
            _ => continue,
        };
        let Ok(id) = id_field.trim().parse::<u32>() else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let Some(used_bytes) = parse_bytes_field(used_field) else {
            continue;
        };
        let quota_bytes = match parse_bytes_field(quota_field) {
            Some(0) => None,
            value => value,
        };
        entries
            .entry(id)
            .and_modify(|entry| {
                entry.used_bytes = entry.used_bytes.max(used_bytes);
                entry.quota_bytes = match (entry.quota_bytes, quota_bytes) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            })
            .or_insert(QuotaEntry {
                id,
                used_bytes,
                quota_bytes,
            });
    }
    entries.into_values().collect()
}

/// A numeric byte field: `-`, `none` and an empty cell mean "not reported".
fn parse_bytes_field(field: &str) -> Option<u64> {
    let value = field.trim();
    if value.is_empty() || value == "-" || value == "none" {
        return Some(0);
    }
    value.parse::<u64>().ok()
}

/// Build the exact `zfs` argv for a quota mutation. Kept pure so the test suite
/// can pin every element: the property (including `@id`) is ONE argv element
/// and the dataset is another, so no shell ever parses the value.
pub fn quota_property_value(kind: QuotaKind, id: u32, bytes: Option<u64>) -> String {
    let value = match bytes {
        Some(bytes) => bytes.to_string(),
        None => "none".to_string(),
    };
    format!("{}@{id}={value}", kind.property())
}

impl ZfsClient {
    /// Usage (and any quota) for one POSIX space of a dataset, by numeric id.
    pub async fn quotas(&self, dataset: &str, kind: QuotaKind) -> ZfsResult<Vec<QuotaEntry>> {
        validate_dataset_path(dataset)?;
        let out = self
            .host_exec(
                ZFS_BIN,
                &super::dataset::strings(&[
                    kind.space_command(),
                    "-Hp",
                    "-n",
                    "-o",
                    "type,name,used,quota",
                    dataset,
                ]),
            )
            .await
            .map_err(|e| map_space_error(dataset, kind, e))?;
        Ok(parse_space_output(&out))
    }

    /// Both spaces for a dataset, in one call pair.
    pub async fn all_quotas(&self, dataset: &str) -> ZfsResult<(Vec<QuotaEntry>, Vec<QuotaEntry>)> {
        let users = self.quotas(dataset, QuotaKind::User).await?;
        let groups = self.quotas(dataset, QuotaKind::Group).await?;
        Ok((users, groups))
    }

    /// Set an exact byte quota for one numeric id.
    pub async fn set_quota(
        &self,
        dataset: &str,
        kind: QuotaKind,
        id: u32,
        bytes: u64,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        validate_quota_id(id)?;
        if bytes == 0 {
            return Err(invalid!(
                "a quota must be at least 1 byte; clear it instead of setting 0"
            ));
        }
        if bytes > i64::MAX as u64 {
            return Err(invalid!("quota {bytes} is too large"));
        }
        let property = quota_property_value(kind, id, Some(bytes));
        let _guard = self.lock_dataset_mutation(dataset).await;
        self.host_exec(
            ZFS_BIN,
            &super::dataset::strings(&["set", &property, dataset]),
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            ZfsError::Other(format!(
                "setting the {} quota for id {id} on {dataset}: {}: {}",
                kind.as_str(),
                e.output.trim(),
                e.message
            ))
        })
    }

    /// Clear a quota (`zfs set <property>@<id>=none`).
    pub async fn clear_quota(&self, dataset: &str, kind: QuotaKind, id: u32) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        validate_quota_id(id)?;
        let property = quota_property_value(kind, id, None);
        let _guard = self.lock_dataset_mutation(dataset).await;
        self.host_exec(
            ZFS_BIN,
            &super::dataset::strings(&["set", &property, dataset]),
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            ZfsError::Other(format!(
                "clearing the {} quota for id {id} on {dataset}: {}: {}",
                kind.as_str(),
                e.output.trim(),
                e.message
            ))
        })
    }
}

/// A missing dataset is caller-fixable (400); everything else is a node-side
/// failure.
fn map_space_error(dataset: &str, kind: QuotaKind, err: super::runner::RunError) -> ZfsError {
    let output = err.output.to_ascii_lowercase();
    if output.contains("does not exist") || output.contains("no such dataset") {
        return ZfsError::Validation(format!("dataset {dataset} does not exist"));
    }
    ZfsError::Other(format!(
        "reading {} usage for {dataset}: {}: {}",
        kind.as_str(),
        err.output.trim(),
        err.message
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_ids_are_validated() {
        assert!(validate_quota_id(0).is_err());
        assert!(validate_quota_id(999).is_err());
        assert!(validate_quota_id(1000).is_ok());
        assert!(validate_quota_id(10001).is_ok());
    }

    #[test]
    fn property_values_are_numeric_and_discrete() {
        assert_eq!(
            quota_property_value(QuotaKind::User, 1001, Some(10 * 1024 * 1024)),
            "userquota@1001=10485760"
        );
        assert_eq!(
            quota_property_value(QuotaKind::Group, 20000, None),
            "groupquota@20000=none"
        );
    }

    #[test]
    fn parses_userspace_output_with_numeric_ids() {
        // type, name, used, quota. `-` means no quota; `-` used is tolerated.
        let out = "POSIX\t1001\t1610612736\t10737418240\n\
                   POSIX\t1002\t0\t-\n\
                   POSIX\t1003\t-\t5368709120\n";
        let entries = parse_space_output(out);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            QuotaEntry {
                id: 1001,
                used_bytes: 1_610_612_736,
                quota_bytes: Some(10_737_418_240),
            }
        );
        assert_eq!(entries[1].quota_bytes, None);
        assert_eq!(entries[2].used_bytes, 0);
        assert_eq!(entries[2].quota_bytes, Some(5_368_709_120));
    }

    #[test]
    fn parses_without_a_type_column_and_skips_garbage() {
        let out = "20000\t1024\t-\n\
                   alice\t1024\t-\n\
                   -\t1\t-\n\
                   \n";
        let entries = parse_space_output(out);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 20000);
        assert_eq!(entries[0].quota_bytes, None);
    }

    #[test]
    fn duplicate_ids_collapse_to_the_largest_usage_and_quota() {
        let out = "POSIX\t1001\t100\t1000\n\
                   SMB\t1001\t900\t-\n";
        let entries = parse_space_output(out);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].used_bytes, 900);
        assert_eq!(entries[0].quota_bytes, Some(1000));
    }

    #[test]
    fn zero_quota_reads_as_no_quota() {
        let out = "POSIX\t1001\t0\t0\n";
        let entries = parse_space_output(out);
        assert_eq!(entries[0].quota_bytes, None);
    }

    #[test]
    fn kind_parsing_is_an_allow_list() {
        assert_eq!(QuotaKind::parse("user"), Some(QuotaKind::User));
        assert_eq!(QuotaKind::parse(" group "), Some(QuotaKind::Group));
        assert_eq!(QuotaKind::parse("users"), None);
        assert_eq!(QuotaKind::parse(""), None);
    }
}
