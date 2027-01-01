//! Per-request LDAP identity resolution for file workers (FR-FILE-03).
//!
//! Resolution uses the shared `naslos-identity` client (`get_posix_ids`,
//! `get_person().groups`, `group_gid`) and the same primary-group helper as
//! the Samba `render_group` output, so the web/worker view and SMB cannot
//! drift. The cache is bounded to at most 60 seconds; an LDAP failure fails
//! closed and never serves an expired identity.

use async_trait::async_trait;
use naslos_identity::{
    effective_primary_gid, primary_group_name, resolved_group_gid, Client as LdapClient, Person,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Maximum identity cache lifetime allowed by FR-FILE-03.
pub const MAX_CACHE_TTL: Duration = Duration::from_secs(60);
/// Default cache lifetime kept below the maximum.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30);
/// Lowest allowed POSIX uid (system/service ids and root are refused).
pub const MIN_UID: u32 = 10001;
/// Lowest allowed POSIX gid (system/service groups are refused, matching the
/// shared `naslos_users` primary gid floor).
pub const MIN_GID: u32 = naslos_identity::MIN_GID;

/// A resolved POSIX identity for one worker process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerIdentity {
    pub uid: String,
    pub uid_number: u32,
    pub gid_number: u32,
    pub primary_group: String,
    pub groups: Vec<String>,
    pub supplementary_gids: Vec<u32>,
    pub is_admin: bool,
}

impl WorkerIdentity {
    /// Whether the resolved groups include the admin group.
    pub fn admin(&self) -> bool {
        self.is_admin
    }
}

/// Why an identity could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// The account is disabled or outside the allowed POSIX id range.
    Refused(String),
    /// LDAP could not be reached or failed the lookup.
    Unavailable(String),
}

impl std::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdentityError::Refused(m) => write!(f, "{m}"),
            IdentityError::Unavailable(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for IdentityError {}

/// The two LDAP reads the resolver needs, abstracted for tests.
#[async_trait]
pub trait IdentityBackend: Send + Sync {
    async fn posix_ids(&self, uid: &str) -> Result<(i32, i32), String>;
    async fn person(&self, uid: &str) -> Result<Person, String>;
}

/// Production backend over `naslos_identity::Client`.
pub struct LdapBackend {
    client: Arc<LdapClient>,
}

impl LdapBackend {
    pub fn new(client: Arc<LdapClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl IdentityBackend for LdapBackend {
    async fn posix_ids(&self, uid: &str) -> Result<(i32, i32), String> {
        self.client.get_posix_ids(uid).await
    }

    async fn person(&self, uid: &str) -> Result<Person, String> {
        self.client.get_person(uid).await
    }
}

#[derive(Clone)]
struct CacheEntry {
    resolved_at: Instant,
    identity: WorkerIdentity,
}

/// Bounded, fail-closed identity resolver.
pub struct IdentityResolver {
    backend: Arc<dyn IdentityBackend>,
    cache: RwLock<HashMap<String, CacheEntry>>,
    ttl: Duration,
}

impl IdentityResolver {
    pub fn new(backend: Arc<dyn IdentityBackend>, ttl: Duration) -> Self {
        Self {
            backend,
            cache: RwLock::new(HashMap::new()),
            ttl: ttl.min(MAX_CACHE_TTL),
        }
    }

    /// Build the LDAP-backed resolver from the same variables as the API.
    pub fn from_env() -> Result<Self, String> {
        let client = Arc::new(LdapClient::from_env()?);
        Ok(Self::new(
            Arc::new(LdapBackend::new(client)),
            DEFAULT_CACHE_TTL,
        ))
    }

    /// The effective cache lifetime (never above 60 s).
    pub fn cache_ttl(&self) -> Duration {
        self.ttl
    }

    /// Resolve one uid, using a fresh cache entry when available.
    pub async fn resolve(&self, raw_uid: &str) -> Result<WorkerIdentity, IdentityError> {
        let uid = naslos_identity::normalize_uid(raw_uid);
        naslos_identity::validate_identity_name("username", &uid)
            .map_err(IdentityError::Refused)?;

        {
            let cache = self.cache.read().await;
            if let Some(entry) = cache.get(&uid) {
                if entry.resolved_at.elapsed() < self.ttl {
                    return Ok(entry.identity.clone());
                }
            }
        }

        let identity = self.resolve_uncached(&uid).await?;
        {
            let mut cache = self.cache.write().await;
            cache.insert(
                uid,
                CacheEntry {
                    resolved_at: Instant::now(),
                    identity: identity.clone(),
                },
            );
        }
        Ok(identity)
    }

    async fn resolve_uncached(&self, uid: &str) -> Result<WorkerIdentity, IdentityError> {
        // `get_posix_ids` alone ignores `shadowExpire` and disabled accounts;
        // the person read supplies `enabled` and `groups`.
        let (uid_num, gid_num) = self
            .backend
            .posix_ids(uid)
            .await
            .map_err(IdentityError::Unavailable)?;
        let person = self
            .backend
            .person(uid)
            .await
            .map_err(IdentityError::Unavailable)?;
        if !person.enabled {
            return Err(IdentityError::Refused(format!(
                "account {uid:?} is disabled"
            )));
        }
        if uid_num <= 0 || uid_num < MIN_UID as i32 {
            return Err(IdentityError::Refused(format!(
                "account {uid:?} has refused POSIX uid {uid_num} (must be >= {MIN_UID})"
            )));
        }
        if gid_num <= 0 {
            return Err(IdentityError::Refused(format!(
                "account {uid:?} has refused POSIX gid {gid_num}"
            )));
        }
        let uid_number = uid_num as u32;
        let gid_number = gid_num as u32;
        let primary_gid = effective_primary_gid(gid_num).max(0) as u32;
        if primary_gid == 0 {
            return Err(IdentityError::Refused(format!(
                "account {uid:?} resolves to gid 0"
            )));
        }
        if primary_gid < MIN_GID {
            return Err(IdentityError::Refused(format!(
                "account {uid:?} resolves to refused POSIX gid {primary_gid} (must be >= {MIN_GID})"
            )));
        }
        let primary_group = primary_group_name(primary_gid as i32);

        let mut groups: Vec<String> = person
            .groups
            .iter()
            .map(|g| naslos_identity::normalize_uid(g))
            .filter(|g| !g.is_empty())
            .collect();
        groups.sort();
        groups.dedup();

        let mut supplementary_gids = vec![primary_gid];
        for group in &groups {
            let gid = resolved_group_gid(group, primary_gid as i32);
            if gid > 0 {
                let gid = gid as u32;
                if gid < MIN_GID {
                    continue;
                }
                if !supplementary_gids.contains(&gid) {
                    supplementary_gids.push(gid);
                }
            }
        }
        supplementary_gids.sort_unstable();

        let is_admin = groups.iter().any(|g| g == "naslos_admins");
        Ok(WorkerIdentity {
            uid: uid.to_string(),
            uid_number,
            gid_number,
            primary_group,
            groups,
            supplementary_gids,
            is_admin,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeBackend {
        person: Result<Person, String>,
        ids: Result<(i32, i32), String>,
        posix_calls: AtomicUsize,
    }

    #[async_trait]
    impl IdentityBackend for FakeBackend {
        async fn posix_ids(&self, _uid: &str) -> Result<(i32, i32), String> {
            self.posix_calls.fetch_add(1, Ordering::SeqCst);
            self.ids.clone()
        }

        async fn person(&self, _uid: &str) -> Result<Person, String> {
            self.person.clone()
        }
    }

    fn person(uid: &str, gid_groups: &[&str]) -> Person {
        Person {
            dn: format!("uid={uid},ou=people,dc=naslos,dc=local"),
            uid: uid.to_string(),
            display_name: uid.to_string(),
            enabled: true,
            groups: gid_groups.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn resolver(
        ids: Result<(i32, i32), String>,
        person: Result<Person, String>,
        ttl: Duration,
    ) -> (IdentityResolver, Arc<FakeBackend>) {
        let backend = Arc::new(FakeBackend {
            person,
            ids,
            posix_calls: AtomicUsize::new(0),
        });
        (IdentityResolver::new(backend.clone(), ttl), backend)
    }

    #[test]
    fn cache_ttl_is_capped_at_sixty_seconds() {
        let backend = Arc::new(FakeBackend {
            person: Ok(person("alice", &[])),
            ids: Ok((10001, 10000)),
            posix_calls: AtomicUsize::new(0),
        });
        let r = IdentityResolver::new(backend, Duration::from_secs(3600));
        assert!(r.cache_ttl() <= MAX_CACHE_TTL);
    }

    #[tokio::test]
    async fn resolves_primary_group_like_the_samba_render() {
        let (r, _) = resolver(
            Ok((10042, 10000)),
            Ok(person("alice", &["naslos_users", "naslos_admins"])),
            Duration::from_secs(60),
        );
        let id = r.resolve("Alice").await.unwrap();
        assert_eq!(id.uid, "alice");
        assert_eq!(id.uid_number, 10042);
        assert_eq!(id.gid_number, 10000);
        assert_eq!(id.primary_group, "naslos_users");
        assert_eq!(
            id.primary_group,
            primary_group_name(effective_primary_gid(10000))
        );
        assert!(id.is_admin);
        assert!(id.supplementary_gids.contains(&10000));
        assert!(id
            .supplementary_gids
            .contains(&(naslos_identity::group_gid("naslos_admins") as u32)));
        assert!(
            !id.supplementary_gids
                .contains(&(naslos_identity::group_gid("naslos_users") as u32)),
            "naslos_users must resolve to the primary gid 10000, not its hashed gid"
        );
        assert_eq!(id.supplementary_gids, {
            let mut expected = vec![10000, naslos_identity::group_gid("naslos_admins") as u32];
            expected.sort_unstable();
            expected
        });
    }

    #[tokio::test]
    async fn custom_primary_gid_keeps_canonical_naslos_users_gid() {
        let (r, _) = resolver(
            Ok((10042, 10042)),
            Ok(person("carol", &["naslos_users", "group10042"])),
            Duration::from_secs(60),
        );
        let id = r.resolve("carol").await.unwrap();
        assert_eq!(id.primary_group, "group10042");
        assert!(id.supplementary_gids.contains(&10042));
        assert!(id.supplementary_gids.contains(&10000), "{id:?}");
        assert_eq!(id.supplementary_gids, vec![10000, 10042]);
    }

    #[tokio::test]
    async fn caches_within_ttl_and_refreshes_after_expiry() {
        let (r, backend) = resolver(
            Ok((10001, 10000)),
            Ok(person("alice", &[])),
            Duration::from_millis(20),
        );
        r.resolve("alice").await.unwrap();
        r.resolve("alice").await.unwrap();
        assert_eq!(backend.posix_calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        r.resolve("alice").await.unwrap();
        assert_eq!(backend.posix_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn refuses_disabled_accounts_and_bad_ids() {
        let mut disabled = person("alice", &[]);
        disabled.enabled = false;
        let (r, _) = resolver(Ok((10001, 10000)), Ok(disabled), Duration::from_secs(60));
        assert!(matches!(
            r.resolve("alice").await,
            Err(IdentityError::Refused(_))
        ));

        for (uid_num, gid_num) in [
            (0, 10000),
            (10000, 10000),
            (10001, 0),
            (10001, 9999),
            (-1, 10000),
        ] {
            let (r, _) = resolver(
                Ok((uid_num, gid_num)),
                Ok(person("alice", &[])),
                Duration::from_secs(60),
            );
            assert!(
                matches!(r.resolve("alice").await, Err(IdentityError::Refused(_))),
                "uid={uid_num} gid={gid_num} must be refused"
            );
        }
    }

    #[tokio::test]
    async fn supplementary_system_gids_below_the_floor_are_dropped() {
        let (r, _) = resolver(
            Ok((10042, 10000)),
            Ok(person("alice", &["naslos_users", "group100"])),
            Duration::from_secs(60),
        );
        let id = r.resolve("alice").await.unwrap();
        assert_eq!(id.supplementary_gids, vec![10000]);
    }

    #[tokio::test]
    async fn ldap_failure_fails_closed_even_with_a_stale_cache_entry() {
        let (r, _) = resolver(
            Ok((10001, 10000)),
            Ok(person("alice", &[])),
            Duration::from_millis(10),
        );
        r.resolve("alice").await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (unavailable, _) = resolver(
            Err("ldap down".to_string()),
            Err("ldap down".to_string()),
            Duration::from_secs(60),
        );
        assert!(matches!(
            unavailable.resolve("alice").await,
            Err(IdentityError::Unavailable(_))
        ));
    }
}
