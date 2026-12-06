//! Buddy Backup receive-store preparation.
//!
//! The API stores received (already encrypted) chunks in a ZFS dataset the
//! operator picks in the UI. That dataset must exist, be mounted in the host's
//! mount namespace (otherwise everything written lands on a plain directory of
//! the pool root — the mount-propagation trap), be unencrypted (the receiver
//! stores ciphertext it cannot read, and an encrypted target would require the
//! API to hold a ZFS key), and belong to the unprivileged API user so the
//! receiver can write into it.
//!
//! This validates all of that against the live node and makes the dataset root
//! writable by the API (uid/gid 65532) before returning the host mountpoint and
//! its path relative to `/var/mnt`. The API maps that relative path onto the
//! fixed read-write pools mount; it never accepts a client-supplied host path.

use std::ffi::CString;
use std::io;
use std::path::Path;

use super::dataset::validate_dataset_path;
use super::{ZfsClient, ZfsResult};
use crate::{invalid, zfs::types::BuddyStore};

/// The uid/gid the API pod runs as (`runAsUser`/`runAsGroup`).
pub const API_UID: u32 = 65532;
/// In-host mount root of the ZFS datasets.
pub const DATASETS_BASE: &str = "/var/mnt";

impl ZfsClient {
    /// Validate `dataset`, require it to be a mounted, unencrypted dataset
    /// under `/var/mnt`, hand its root to uid/gid [`API_UID`], and return the
    /// host mountpoint plus the path the API must mount.
    pub async fn prepare_buddy_store(&self, dataset: &str) -> ZfsResult<BuddyStore> {
        let dataset = dataset.trim();
        validate_dataset_path(dataset)?;
        let datasets = self.all_datasets().await?;
        let found = datasets
            .iter()
            .find(|candidate| candidate.name == dataset)
            .ok_or_else(|| invalid!("dataset {dataset} does not exist"))?;

        if !found.mounted {
            return Err(invalid!(
                "dataset {dataset} is not mounted on the node; mount it (zfs mount) before using it for Buddy Backup"
            ));
        }
        if !found.mountpoint.starts_with(DATASETS_BASE) {
            return Err(invalid!(
                "dataset {dataset} is mounted at {} which is outside {DATASETS_BASE}; only pool datasets can store Buddy backups",
                found.mountpoint
            ));
        }
        if !is_unencrypted(found) {
            return Err(invalid!(
                "dataset {dataset} is encrypted ({}); the receiver stores ciphertext it cannot read, so use an unencrypted dataset",
                if found.encryption.is_empty() {
                    "encrypted"
                } else {
                    found.encryption.as_str()
                }
            ));
        }
        let relative = Path::new(&found.mountpoint)
            .strip_prefix(DATASETS_BASE)
            .ok()
            .map(|path| path.to_string_lossy().trim_start_matches('/').to_string())
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                invalid!(
                    "dataset {dataset} is the pool root; create a child dataset (for example {dataset}/naslos-buddy)"
                )
            })?;

        // Hand the dataset root to the API user. The agent's /host bind is the
        // host filesystem, so this is the same inode the API sees through its
        // read-write pools mount.
        let host_path = self.host_path(&found.mountpoint);
        chown_root(&host_path)?;

        Ok(BuddyStore {
            dataset: dataset.to_string(),
            mountpoint: found.mountpoint.clone(),
            relative,
        })
    }
}

/// An unencrypted dataset reports `encryption=off` (an inherited `off` is
/// normalised the same way); anything else is encrypted.
fn is_unencrypted(dataset: &super::types::Dataset) -> bool {
    let value = dataset.encryption.trim();
    value.is_empty() || value.eq_ignore_ascii_case("off")
}

fn chown_root(path: &Path) -> ZfsResult<()> {
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| invalid!("invalid dataset mountpoint"))?;
    if unsafe { libc::chown(c.as_ptr(), API_UID, API_UID) } != 0 {
        let err = io::Error::last_os_error();
        return Err(crate::zfs::validation::ZfsError::Other(format!(
            "making the receive dataset writable by the API: {err}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zfs::types::Dataset;

    fn dataset(mountpoint: &str, encryption: &str, mounted: bool) -> Dataset {
        Dataset {
            name: "tank/naslos-buddy".into(),
            mountpoint: mountpoint.into(),
            encryption: encryption.into(),
            mounted,
            ..Default::default()
        }
    }

    #[test]
    fn an_unencrypted_dataset_is_accepted() {
        assert!(is_unencrypted(&dataset(
            "/var/mnt/tank/naslos-buddy",
            "off",
            true
        )));
        assert!(is_unencrypted(&dataset(
            "/var/mnt/tank/naslos-buddy",
            "",
            true
        )));
    }

    #[test]
    fn an_encrypted_dataset_is_refused() {
        assert!(!is_unencrypted(&dataset(
            "/var/mnt/tank/naslos-buddy",
            "aes-256-gcm",
            true
        )));
        assert!(!is_unencrypted(&dataset(
            "/var/mnt/tank/naslos-buddy",
            "on",
            true
        )));
    }
}
