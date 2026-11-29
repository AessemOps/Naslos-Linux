//! POSIX-id lookups for quota management (FR-QUO).
//!
//! The node and the agent have no NSS/LDAP name resolution, so a quota is set
//! and read by numeric id. The API resolves an operator's name to `uidNumber`
//! (people) or to the node's stable group gid (groups) before calling the
//! agent, and maps ids back to names for display.

use super::*;

/// Reduce a `ou=people` search to `(uid, uidNumber)` pairs.
///
/// `uidNumber` is a POSIX uid, so it is parsed as `u32`: a negative or
/// out-of-range value is refused rather than sign-extended. An entry missing
/// either attribute, or with an unusable id, is skipped rather than failing the
/// whole listing (a half-migrated directory must not break the page), and an id
/// in the node's system range is dropped because a quota can never target it.
pub fn posix_people_from_entries(entries: &[SearchEntry]) -> Vec<(String, u32)> {
    let mut people = Vec::with_capacity(entries.len());
    for entry in entries {
        let uid = attr(entry, "uid");
        let value = attr(entry, "uidNumber");
        if uid.is_empty() || value.is_empty() {
            continue;
        }
        let Ok(id) = value.trim().parse::<u32>() else {
            continue;
        };
        if id < crate::server::quotas::MIN_QUOTA_ID {
            continue;
        }
        people.push((uid, id));
    }
    people
}

impl Client {
    /// Every directory person with their POSIX uid, for id → name display.
    ///
    /// Only `ou=people` is searched, so the service accounts under
    /// `ou=services` can never be resolved (and therefore never get a quota).
    pub async fn list_posix_people(&self) -> Result<Vec<(String, u32)>, String> {
        let entries = self
            .run(Op::Search {
                base: self.people_base(),
                filter: "(uidNumber=*)".into(),
                attrs: vec!["uid".into(), "uidNumber".into()],
            })
            .await
            .map_err(|e| format!("listing POSIX users: {e}"))?
            .entries()?;
        Ok(posix_people_from_entries(&entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(dn: &str, pairs: &[(&str, &str)]) -> SearchEntry {
        SearchEntry {
            dn: dn.to_string(),
            attrs: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
                .collect(),
            bin_attrs: Default::default(),
        }
    }

    #[test]
    fn parses_uid_and_uid_number_pairs() {
        let entries = vec![
            entry(
                "uid=alice,ou=people,dc=naslos,dc=local",
                &[("uid", "alice"), ("uidNumber", "1001")],
            ),
            entry(
                "uid=bob,ou=people,dc=naslos,dc=local",
                &[("uid", "bob"), ("uidNumber", "1002")],
            ),
        ];
        assert_eq!(
            posix_people_from_entries(&entries),
            vec![("alice".to_string(), 1001), ("bob".to_string(), 1002)]
        );
    }

    #[test]
    fn skips_entries_missing_a_number_or_with_junk() {
        let entries = vec![
            entry(
                "uid=alice,ou=people,dc=naslos,dc=local",
                &[("uid", "alice")],
            ),
            entry(
                "uid=bob,ou=people,dc=naslos,dc=local",
                &[("uid", "bob"), ("uidNumber", "not-a-number")],
            ),
            entry(
                "uid=carol,ou=people,dc=naslos,dc=local",
                &[("uidNumber", "1003")],
            ),
            // A negative uid must not sign-extend to 4294967295.
            entry(
                "uid=erin,ou=people,dc=naslos,dc=local",
                &[("uid", "erin"), ("uidNumber", "-1")],
            ),
            // A system id can never be quota-targeted.
            entry(
                "uid=root,ou=people,dc=naslos,dc=local",
                &[("uid", "root"), ("uidNumber", "0")],
            ),
            entry(
                "uid=dave,ou=people,dc=naslos,dc=local",
                &[("uid", "dave"), ("uidNumber", "1004")],
            ),
        ];
        assert_eq!(
            posix_people_from_entries(&entries),
            vec![("dave".to_string(), 1004)]
        );
    }
}
