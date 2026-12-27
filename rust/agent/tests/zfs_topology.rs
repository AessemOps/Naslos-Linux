//! RAIDZ expansion, hot spares and the mirrored special vdev (FR-STO-12/13/14).
//!
//! A dispatching runner answers each `zpool` call by its subcommand, so a test
//! can assert on the whole command sequence without depending on call order.

mod common;

use async_trait::async_trait;
use common::FakeHost;
use naslos_agent::zfs::operations::{
    parse_expand, parse_pool_health, parse_pool_health_with_groups, topology_from_health,
};
use naslos_agent::zfs::runner::{RunError, Runner};
use naslos_agent::zfs::topology::{
    attach_blocker, data_tolerance, has_vdev_group, log_leaf_disks, log_vdevs, raidz_vdevs,
    spare_members, vdev_tolerance,
};
use naslos_agent::zfs::{PoolConfig, ZfsClient, ZfsError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Answers `zpool` commands by mapping the first two argv words to a canned
/// reply; every command is recorded for assertions.
struct DispatchRunner {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    replies: HashMap<String, Result<String, String>>,
}

impl DispatchRunner {
    fn new<S: AsRef<str>, T: AsRef<str>>(replies: &[(S, T)]) -> Self {
        let mut map = HashMap::new();
        for (key, value) in replies {
            let key = key.as_ref();
            let value = value.as_ref();
            map.insert(
                key.to_string(),
                match value.strip_prefix("ERR:") {
                    Some(msg) => Err(msg.to_string()),
                    None => Ok(value.to_string()),
                },
            );
        }
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            replies: map,
        }
    }

    fn calls(&self) -> Arc<Mutex<Vec<Vec<String>>>> {
        self.calls.clone()
    }

    fn key(args: &[String]) -> String {
        args.iter()
            .take(3)
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[async_trait]
impl Runner for DispatchRunner {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError> {
        assert!(bin.ends_with("zpool"), "unexpected binary {bin}");
        self.calls.lock().unwrap().push(args.to_vec());
        let key = Self::key(args);
        for (prefix, value) in &self.replies {
            if key.starts_with(prefix.as_str()) {
                return match value {
                    Ok(out) => Ok(out.clone()),
                    Err(msg) => Err(RunError {
                        output: msg.clone(),
                        message: "exit status 1".to_string(),
                    }),
                };
            }
        }
        Ok(String::new())
    }
}

fn make_client(host: &FakeHost, runner: Arc<DispatchRunner>) -> ZfsClient {
    ZfsClient::new(runner, host.root.clone())
}

/// Create the /dev nodes a test needs beyond `FakeHost`'s fixed set.
fn seed(host: &FakeHost, names: &[&str]) {
    for name in names {
        std::fs::write(host.root.join("dev").join(name), b"").unwrap();
    }
}

/// A healthy RAIDZ2 pool. `with_spare` adds an idle spare; `with_special`
/// adds an existing special mirror.
///
/// Synthetic on purpose: the captured A/B/C fixtures have no raidz2 pool or
/// disk-backed spare/special group; parser tests use the captures directly.
fn status(with_spare: bool, with_special: bool) -> String {
    let mut out = String::from(
        "  pool: tank
 state: ONLINE
  scan: scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024
config:

\tNAME          STATE     READ WRITE CKSUM
\ttank          ONLINE       0     0     0
\t  raidz2-0    ONLINE       0     0     0
\t    sdb       ONLINE       0     0     0
\t    sdc       ONLINE       0     0     0
\t    sdd       ONLINE       0     0     0
\t    sde       ONLINE       0     0     0
",
    );
    if with_spare {
        out.push_str("\tspares\n\t  sdf         AVAIL\n");
    }
    if with_special {
        out.push_str(
            "\tspecial\n\t  mirror-1    ONLINE       0     0     0\n\t    sdd       ONLINE       0     0     0\n\t    sde       ONLINE       0     0     0\n",
        );
    }
    out.push_str("\nerrors: No known data errors\n");
    out
}

/// A status while an expansion reflows.
///
/// Synthetic: the captured fixtures contain no in-progress expansion.
fn expanding_status() -> String {
    "  pool: tank
 state: ONLINE
  scan: scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024
expand: expansion of raidz2-0 in progress since Sun Nov 17 18:48:14 2024
\t1.48T / 17.9T copied at 171M/s, 8.30% done, 1 days 03:56:00 to go
config:

\tNAME          STATE     READ WRITE CKSUM
\ttank          ONLINE       0     0     0
\t  raidz2-0    ONLINE       0     0     0
\t    sdb       ONLINE       0     0     0
\t    sdc       ONLINE       0     0     0
\t    sdd       ONLINE       0     0     0
\t    sde       ONLINE       0     0     0

errors: No known data errors
"
    .to_string()
}

/// A status with a separate log (SLOG) vdev: a plain log disk when `mirrored`
/// is false, a two-disk log mirror otherwise.
///
/// Synthetic: the captures have no mirrored log group, and their only plain
/// log is a zvol stand-in.
fn status_with_logs(mirrored: bool) -> String {
    let extra = if mirrored {
        "\tlogs\n\t  mirror-1    ONLINE       0     0     0\n\t    sdg       ONLINE       0     0     0\n\t    sdh       ONLINE       0     0     0\n"
    } else {
        "\tlogs\n\t  sdf         ONLINE       0     0     0\n"
    };
    status(false, false).replace(
        "\nerrors: No known data errors\n",
        &format!("{extra}\nerrors: No known data errors\n"),
    )
}

fn replies_for(pool: &str, pool_status: &str) -> Vec<(String, String)> {
    vec![
        ("list -Hp -o".to_string(), format!("{pool}\t12.500000\n")),
        (
            "list -H -o".to_string(),
            format!("{pool}\t10T\t1T\t9T\tONLINE\n"),
        ),
        (format!("list {pool}"), String::new()),
        (format!("status -L {pool}"), pool_status.to_string()),
        (format!("status {pool}"), pool_status.to_string()),
        ("import".to_string(), String::new()),
    ]
}

fn replies(pool_status: &str) -> Vec<(String, String)> {
    replies_for("tank", pool_status)
}

fn make_runner_for(pool: &str, pool_status: &str) -> Arc<DispatchRunner> {
    let owned = replies_for(pool, pool_status);
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    Arc::new(DispatchRunner::new(&borrowed))
}

fn make_runner(pool_status: &str) -> Arc<DispatchRunner> {
    make_runner_for("tank", pool_status)
}

#[test]
fn expansion_block_is_parsed_from_an_in_progress_status() {
    let expand = parse_expand(&expanding_status()).expect("expand block");
    assert_eq!(expand.vdev, "raidz2-0");
    assert_eq!(expand.state, "in progress");
    assert!(expand.in_progress);
    assert_eq!(expand.copied, "1.48T");
    assert_eq!(expand.total, "17.9T");
    assert_eq!(expand.percent, "8.30");
    assert_eq!(expand.rate, "171M/s");
    assert_eq!(expand.remaining, "1 days 03:56:00");
}

#[test]
fn a_completed_expansion_is_parsed_without_progress_counters() {
    // Synthetic: the captures contain no completed expansion.
    let status = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n\nexpand: expanded raidz1-0 copied 10.8T in 17:02:49, on Sat Apr 26 13:27:08 2025\n\nerrors: No known data errors\n";
    let expand = parse_expand(status).expect("expand block");
    assert_eq!(expand.vdev, "raidz1-0");
    assert_eq!(expand.state, "completed");
    assert!(!expand.in_progress);
    assert_eq!(expand.copied, "10.8T");
    assert!(expand.percent.is_empty());
    assert!(expand.rate.is_empty());
}

#[test]
fn no_expand_block_leaves_the_field_unset() {
    assert!(parse_expand(&status(false, false)).is_none());
    let health = parse_pool_health("tank", &status(false, false));
    assert!(health.expand.is_none());
}

#[test]
fn parse_pool_health_carries_the_expansion_progress() {
    let health = parse_pool_health("tank", &expanding_status());
    let expand = health.expand.expect("expand in the pool model");
    assert_eq!(expand.vdev, "raidz2-0");
    assert!(expand.in_progress);
    assert_eq!(expand.percent, "8.30");
}

#[test]
fn the_spares_and_special_groups_are_exposed_beside_the_data_tree() {
    // Captured OpenZFS 2.4.4 C-status-L output: special/log/cache/spares
    // groups (their members are zvol stand-ins) beside the data mirror.
    // The pool detail response: `config` keeps the data tree only, and the
    // `special` vdev / `spares` members are exposed as their own fields.
    let page = parse_pool_health("fxaux", C_STATUS_L);
    assert!(page.special.is_some(), "special vdev exposed");
    assert_eq!(spare_members(&page), vec!["zd64"]);
    let page_groups: Vec<&str> = page.config.iter().map(|d| d.name.as_str()).collect();
    assert!(!page_groups.contains(&"spares"), "{page_groups:?}");
    assert!(!page_groups.contains(&"special"), "{page_groups:?}");

    // The raw variant keeps the group rows so disk health can attribute a
    // cache/log member to its group.
    let raw = parse_pool_health_with_groups("fxaux", C_STATUS_L);
    let raw_groups: Vec<&str> = raw.config.iter().map(|d| d.name.as_str()).collect();
    assert!(raw_groups.contains(&"spares"), "{raw_groups:?}");
    assert!(raw_groups.contains(&"special"), "{raw_groups:?}");
    assert!(raw_groups.contains(&"logs"), "{raw_groups:?}");
    assert!(raw_groups.contains(&"cache"), "{raw_groups:?}");
}

#[tokio::test]
async fn expand_raidz_selects_the_only_vdev_when_none_is_named() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    c.expand_raidz_vdev("tank", "", "/dev/sdf", false)
        .await
        .expect("auto-selected the only raidz vdev");

    let recorded = calls.lock().unwrap().clone();
    let attach = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("attach"))
        .expect("a zpool attach ran");
    assert_eq!(attach[2], "raidz2-0", "auto-selected vdev: {attach:?}");
}

#[tokio::test]
async fn remove_spare_refuses_an_in_use_spare_by_dev_path() {
    let host = FakeHost::new();
    let mut out = status(true, false);
    out = out.replace("sdf         AVAIL", "sdf         INUSE");
    let runner = make_runner(&out);
    let calls = runner.calls();
    let c = make_client(&host, runner);

    // The caller passes `/dev/sdf`; `zpool status` printed the bare node.
    let err = c
        .remove_spare("tank", "/dev/sdf")
        .await
        .expect_err("an INUSE spare must not be removed");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("remove")));
}

#[test]
fn raidz_vdevs_and_tolerance_come_from_the_status() {
    let health = parse_pool_health("fxraidz", B_STATUS_L);
    assert_eq!(raidz_vdevs(&health), vec!["raidz1-0"]);
    assert_eq!(data_tolerance(&health.config), 1);
    assert_eq!(vdev_tolerance("raidz1-0", 3), 1);
}

#[test]
fn attach_blocker_waits_for_an_expansion_then_a_scan() {
    let reason = attach_blocker(&parse_pool_health("tank", &expanding_status()))
        .expect("expansion blocks an attach");
    assert!(reason.contains("raidz2-0"), "{reason}");
    assert!(reason.contains("8.30%"), "{reason}");

    let scrub = "  pool: tank\n state: ONLINE\n  scan: scrub in progress since Sun Jan  4 01:00:00 2026\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n\nerrors: No known data errors\n";
    // Synthetic: the captures contain no in-progress scrub.
    let reason = attach_blocker(&parse_pool_health("tank", scrub)).expect("scrub blocks");
    assert!(reason.contains("scrub or resilver"), "{reason}");

    assert!(attach_blocker(&parse_pool_health("tank", &status(false, false))).is_none());
}

#[tokio::test]
async fn expand_raidz_attaches_to_the_named_vdev_argv_only() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    c.expand_raidz_vdev("tank", "raidz2-0", "/dev/sdf", false)
        .await
        .expect("expand");

    let recorded = calls.lock().unwrap().clone();
    let attach = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("attach"))
        .expect("a zpool attach ran");
    assert_eq!(
        attach,
        &vec![
            "attach".to_string(),
            "tank".to_string(),
            "raidz2-0".to_string(),
            "/dev/sdf".to_string()
        ],
        "the disk and vdev must be separate argv entries, not one string"
    );
}

#[tokio::test]
async fn expand_raidz_refuses_an_unknown_vdev_without_running_attach() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    let err = c
        .expand_raidz_vdev("tank", "raidz3-9", "/dev/sdf", false)
        .await
        .expect_err("only an existing top-level raidz vdev may be expanded");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("attach")),
        "a bad vdev must not reach zpool attach"
    );
}

#[tokio::test]
async fn expand_raidz_refuses_while_an_expansion_is_in_progress() {
    let host = FakeHost::new();
    let runner = make_runner(&expanding_status());
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    let err = c
        .expand_raidz_vdev("tank", "raidz2-0", "/dev/sdf", false)
        .await
        .expect_err("a second expansion must wait");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("attach")));
}

#[tokio::test]
async fn add_spare_uses_the_spare_subcommand() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    c.add_spare("tank", "/dev/sdf", false)
        .await
        .expect("add spare");

    let recorded = calls.lock().unwrap().clone();
    let add = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("add"))
        .expect("a zpool add ran");
    assert_eq!(
        add,
        &vec![
            "add".to_string(),
            "tank".to_string(),
            "spare".to_string(),
            "/dev/sdf".to_string()
        ]
    );
}

#[tokio::test]
async fn remove_spare_only_removes_a_real_idle_spare() {
    let host = FakeHost::new();
    let runner = make_runner(&status(true, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.remove_spare("tank", "/dev/sdf").await.expect("remove");
    let recorded = calls.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|a| a == &vec!["remove".to_string(), "tank".to_string(), "sdf".to_string()]),
        "{recorded:?}"
    );

    // A disk that is not in the spares group is refused.
    let host = FakeHost::new();
    let other = make_runner(&status(true, false));
    let calls = other.calls();
    let c = make_client(&host, other);
    let err = c
        .remove_spare("tank", "/dev/sdg")
        .await
        .expect_err("not a spare");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("remove")));
}

#[tokio::test]
async fn remove_spare_matches_the_alias_zpool_status_printed() {
    // An imported pool records `/dev/disk/by-id/...` in the spare's label; the
    // caller passes the bare node. The basename match must still find it.
    let host = FakeHost::new();
    seed(&host, &["sdf"]);
    // The label resolves to the real node, as it does on a live node.
    std::fs::create_dir_all(host.root.join("dev/disk/by-id")).unwrap();
    std::os::unix::fs::symlink("../../sdf", host.root.join("dev/disk/by-id/ata-WDC_XYZ")).unwrap();
    let out = status(true, false).replace(
        "\t  sdf         AVAIL",
        "\t  /dev/disk/by-id/ata-WDC_XYZ  AVAIL",
    );
    let runner = make_runner(&out);
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.remove_spare("tank", "sdf")
        .await
        .expect("remove by basename");
    let recorded = calls.lock().unwrap().clone();
    assert!(
        recorded.iter().any(|a| a
            == &vec![
                "remove".to_string(),
                "tank".to_string(),
                "/dev/disk/by-id/ata-WDC_XYZ".to_string()
            ]),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn remove_spare_matches_a_bare_node_when_the_caller_uses_an_alias() {
    // The reverse of the imported-pool case: `zpool status` prints `sdf` and
    // the caller passes the by-id label. Resolving both to the real node must
    // still find the member, and `zpool remove` gets the printed name.
    let host = FakeHost::new();
    seed(&host, &["sdf"]);
    std::fs::create_dir_all(host.root.join("dev/disk/by-id")).unwrap();
    std::os::unix::fs::symlink("../../sdf", host.root.join("dev/disk/by-id/ata-WDC_XYZ")).unwrap();
    let runner = make_runner(&status(true, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.remove_spare("tank", "/dev/disk/by-id/ata-WDC_XYZ")
        .await
        .expect("remove by alias");
    let recorded = calls.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|a| a == &vec!["remove".to_string(), "tank".to_string(), "sdf".to_string()]),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn add_special_requires_a_two_disk_mirror() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let err = c
        .add_special_vdev("tank", &["/dev/sdf".to_string()], "")
        .await
        .expect_err("one disk is not a mirror");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains(&"special".to_string())));
}

#[tokio::test]
async fn add_special_needs_the_pool_name_when_the_data_tolerates_two_failures() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdg", "sdh"]);
    let disks = ["/dev/sdg".to_string(), "/dev/sdh".to_string()];
    let err = c
        .add_special_vdev("tank", &disks, "")
        .await
        .expect_err("RAIDZ2 data needs a typed confirm");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(
        err.to_string().contains("tolerate 2 disk failures"),
        "{err}"
    );
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains(&"special".to_string())));
}

#[tokio::test]
async fn add_special_refuses_when_one_already_exists() {
    let host = FakeHost::new();
    let runner = make_runner_for("fxaux", C_STATUS_L);
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdg", "sdh"]);
    let disks = ["/dev/sdg".to_string(), "/dev/sdh".to_string()];
    let err = c
        .add_special_vdev("fxaux", &disks, "fxaux")
        .await
        .expect_err("a pool has at most one special vdev");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains(&"special".to_string())));
}

#[tokio::test]
async fn add_special_builds_the_special_mirror_argv() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdg", "sdh"]);
    let disks = ["/dev/sdg".to_string(), "/dev/sdh".to_string()];
    c.add_special_vdev("tank", &disks, "tank")
        .await
        .expect("special mirror");

    let recorded = calls.lock().unwrap().clone();
    let add = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("add"))
        .expect("a zpool add ran");
    assert_eq!(
        add,
        &vec![
            "add".to_string(),
            "tank".to_string(),
            "special".to_string(),
            "mirror".to_string(),
            "/dev/sdg".to_string(),
            "/dev/sdh".to_string()
        ]
    );
}

#[test]
fn the_logs_group_is_exposed_beside_the_data_tree() {
    // Captured C-status-L output has a plain log member (`zd0` is the zvol
    // stand-in for the log device): it is its own `logs` field and never a
    // top-level `config` entry; `has_vdev_group` sees it so a second logs
    // group is refused.
    let page = parse_pool_health("fxaux", C_STATUS_L);
    assert_eq!(log_vdevs(&page), vec!["zd0"]);
    assert_eq!(log_leaf_disks(&page), vec!["zd0"]);
    assert!(has_vdev_group(&page, "logs"));
    let names: Vec<&str> = page.config.iter().map(|d| d.name.as_str()).collect();
    assert!(!names.contains(&"logs"), "{names:?}");

    // A log mirror's leaves are the disks, but the top-level member names the
    // whole `mirror-N` group that `zpool remove` would need. Synthetic: the
    // captures have no mirrored log group.
    let mirror = parse_pool_health("tank", &status_with_logs(true));
    assert_eq!(log_vdevs(&mirror), vec!["mirror-1"]);
    assert_eq!(log_leaf_disks(&mirror), vec!["sdg", "sdh"]);
    assert!(has_vdev_group(&mirror, "log"));

    // Captured B-status-L output has no logs group at all.
    let plain = parse_pool_health("fxraidz", B_STATUS_L);
    assert!(log_vdevs(&plain).is_empty());
    assert!(!has_vdev_group(&plain, "logs"));
}

#[tokio::test]
async fn add_log_builds_the_log_argv() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    c.add_log_vdev("tank", "/dev/sdf", false)
        .await
        .expect("add log vdev");

    let recorded = calls.lock().unwrap().clone();
    let add = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("add"))
        .expect("a zpool add ran");
    assert_eq!(
        add,
        &vec![
            "add".to_string(),
            "tank".to_string(),
            "log".to_string(),
            "/dev/sdf".to_string()
        ],
        "the disk and the `log` keyword must be separate argv entries"
    );
}

#[tokio::test]
async fn add_log_refuses_a_second_logs_group_without_running_add() {
    let host = FakeHost::new();
    let runner = make_runner(&status_with_logs(false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdg"]);
    let err = c
        .add_log_vdev("tank", "/dev/sdg", false)
        .await
        .expect_err("a pool has at most one logs group");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("add")));
}

#[tokio::test]
async fn add_log_refuses_while_an_expansion_is_in_progress() {
    let host = FakeHost::new();
    let runner = make_runner(&expanding_status());
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sdf"]);
    let err = c
        .add_log_vdev("tank", "/dev/sdf", false)
        .await
        .expect_err("a reflow blocks a log add");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("add")));
}

#[tokio::test]
async fn add_log_refuses_a_disk_in_use() {
    let host = FakeHost::new();
    // The fake host's mount table names sdg as mounted, so it is in use; it is
    // not a member of the fixture pool.
    std::fs::write(
        host.root.join("proc/mounts"),
        "/dev/sdg /var/mnt/old zfs rw 0 0\n",
    )
    .unwrap();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdg"]);

    let err = c
        .add_log_vdev("tank", "/dev/sdg", false)
        .await
        .expect_err("a mounted disk must not become a log device");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("add")));
}

#[tokio::test]
async fn add_log_refuses_a_disk_of_an_exported_pool() {
    let host = FakeHost::new();
    let mut owned = replies(&status(false, false));
    owned.push(("import".to_string(), B_IMPORT.to_string()));
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let runner = Arc::new(DispatchRunner::new(&borrowed));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    seed(&host, &["sda"]);
    let err = c
        .add_log_vdev("tank", "/dev/sda", false)
        .await
        .expect_err("an exported pool's disk must be refused");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(err.to_string().contains("exported pool"), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("add")));
}

#[tokio::test]
async fn remove_log_removes_a_plain_log_member_only() {
    let host = FakeHost::new();
    let runner = make_runner(&status_with_logs(false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    // The caller passes `/dev/sdf`; `zpool status` printed the bare node, and
    // `zpool remove` gets the printed name.
    c.remove_log_vdev("tank", "/dev/sdf").await.expect("remove");
    let recorded = calls.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|a| a == &vec!["remove".to_string(), "tank".to_string(), "sdf".to_string()]),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn remove_log_refuses_a_non_log_disk() {
    let host = FakeHost::new();
    let runner = make_runner(&status_with_logs(false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let err = c
        .remove_log_vdev("tank", "/dev/sdg")
        .await
        .expect_err("sdg is not a log member");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("remove")));
}

#[tokio::test]
async fn remove_log_refuses_a_mirrored_log_group() {
    let host = FakeHost::new();
    let runner = make_runner(&status_with_logs(true));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    // Naming the whole mirror group is refused: a log mirror is replaced, not
    // removed.
    let err = c
        .remove_log_vdev("tank", "mirror-1")
        .await
        .expect_err("a mirrored log is not removed wholesale");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("remove")));
}

#[tokio::test]
async fn remove_log_refuses_when_the_pool_has_no_logs() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let err = c
        .remove_log_vdev("tank", "/dev/sdf")
        .await
        .expect_err("there is no log to remove");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("remove")));
}

const A_IMPORT: &str = include_str!("fixtures/A-import.txt");
const A_LIST_H: &str = include_str!("fixtures/A-list-H.txt");
const A_STATUS_L: &str = include_str!("fixtures/A-status-L.txt");
const B_IMPORT: &str = include_str!("fixtures/B-import.txt");
const B_IMPORT_DEGRADED: &str = include_str!("fixtures/B-import-degraded.txt");
const B_STATUS_L: &str = include_str!("fixtures/B-status-L.txt");
const C_IMPORT: &str = include_str!("fixtures/C-import.txt");
const C_STATUS_L: &str = include_str!("fixtures/C-status-L.txt");

fn seed_by_id(host: &FakeHost, alias: &str, target: &str) {
    let dir = host.root.join("dev/disk/by-id");
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(format!("../../{target}"), dir.join(alias)).unwrap();
}

/// Split a multi-pool `zpool status -L` capture into one pool's output, the
/// shape the agent reads per pool (`zpool status -L <pool>`).
fn pool_block(full: &str, pool: &str) -> String {
    let marker = format!("  pool: {pool}");
    let start = full.find(&marker).expect("pool in fixture");
    let rest = &full[start + marker.len()..];
    let end = rest
        .find("  pool:")
        .map(|offset| start + marker.len() + offset)
        .unwrap_or(full.len());
    full[start..end].to_string()
}

#[tokio::test]
async fn importable_listing_reads_real_openzfs_import_output() {
    // OpenZFS 2.4.4 `zpool import` (no NAME/header row, two-column rows):
    // one by-id mirror and one kernel-named single-disk pool.
    let host = FakeHost::new();
    seed(&host, &["sda", "sdc"]);
    seed_by_id(&host, "scsi-0QEMU_QEMU_HARDDISK_SCRATCH-HDD1", "sda");
    seed_by_id(&host, "scsi-0QEMU_QEMU_HARDDISK_SCRATCH-HDD2", "sdc");
    let runner = Arc::new(DispatchRunner::new(&[("import", A_IMPORT)]));
    let c = make_client(&host, runner);
    let pools = c.list_importable().await.expect("list importable");
    assert_eq!(pools.len(), 2, "{pools:?}");
    let by_name = |name: &str| pools.iter().find(|p| p.name == name).unwrap();

    let single = by_name("fxsingle");
    assert_eq!(single.topology, "single");
    assert_eq!(single.state, "ONLINE");
    assert_eq!(single.disks.as_deref(), Some(&["/dev/sdb".to_string()][..]));

    let mirror = by_name("fxmirror");
    assert_eq!(mirror.topology, "mirror");
    assert_eq!(mirror.state, "ONLINE");
    assert_eq!(
        mirror.disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdc".to_string()][..]),
        "by-id aliases resolve to their kernel whole disks"
    );
}

#[tokio::test]
async fn importable_listing_fails_closed_on_an_unresolved_alias() {
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[("import", A_IMPORT)]));
    let c = make_client(&host, runner);
    let err = c
        .list_importable()
        .await
        .expect_err("an alias that does not resolve must fail closed");
    assert!(
        err.to_string().contains("cannot resolve pool member"),
        "{err:?}"
    );
}

#[tokio::test]
async fn importable_listing_reads_real_raidz_and_degraded_output() {
    let host = FakeHost::new();
    for (fixture, state) in [(B_IMPORT, "ONLINE"), (B_IMPORT_DEGRADED, "DEGRADED")] {
        let runner = Arc::new(DispatchRunner::new(&[("import", fixture)]));
        let c = make_client(&host, runner);
        let pools = c.list_importable().await.expect("list importable");
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].name, "fxraidz");
        assert_eq!(pools[0].topology, "raidz1", "state {state}");
        assert_eq!(pools[0].state, state);
        assert_eq!(
            pools[0].disks.as_deref(),
            Some(
                &[
                    "/dev/sda".to_string(),
                    "/dev/sdb".to_string(),
                    "/dev/sdc".to_string()
                ][..]
            )
        );
    }
}

#[tokio::test]
async fn importable_listing_ignores_aux_groups_in_real_output() {
    // OpenZFS 2.4.4 output for a mirror with special/log/cache/spare groups.
    // The C fixture's aux members are zvols standing in for aux devices, so
    // only the mirror's whole disks are selectable member disks.
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[("import", C_IMPORT)]));
    let c = make_client(&host, runner);
    let pools = c.list_importable().await.expect("list importable");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].name, "fxaux");
    assert_eq!(pools[0].topology, "mirror");
    assert_eq!(
        pools[0].disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdb".to_string()][..]),
        "aux zvol members are not whole disks; summary {:?}",
        pools[0].disks
    );
}

#[tokio::test]
async fn active_pool_status_l_reports_topology_and_members_from_real_output() {
    // A-status-L: active by-id mirror + kernel-named single-disk pool.
    let mirror_block = pool_block(A_STATUS_L, "fxmirror");
    let single_block = pool_block(A_STATUS_L, "fxsingle");
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", A_LIST_H),
        ("status -L fxmirror", &mirror_block),
        ("status -L fxsingle", &single_block),
    ]));
    let c = make_client(&host, runner);
    let pools = c.pools().await.expect("active pools");
    assert_eq!(pools.len(), 2, "{pools:?}");
    let by_name = |name: &str| pools.iter().find(|p| p.name == name).unwrap();
    let mirror = by_name("fxmirror");
    assert_eq!(mirror.topology, "mirror");
    assert_eq!(
        mirror.disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdc".to_string()][..])
    );
    let single = by_name("fxsingle");
    assert_eq!(single.topology, "single");
    assert_eq!(single.disks.as_deref(), Some(&["/dev/sdb".to_string()][..]));

    // B-status-L: raidz1.
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[("status -L", B_STATUS_L)]));
    let c = make_client(&host, runner);
    assert_eq!(
        c.pool_disks("fxraidz").await.expect("raidz disks"),
        vec!["/dev/sda", "/dev/sdb", "/dev/sdc"]
    );
    assert_eq!(
        topology_from_health(&parse_pool_health_with_groups("fxraidz", B_STATUS_L)),
        "raidz1"
    );

    // C-status-L: mirror with special/log/cache/spare groups (zvol stand-ins)
    // and trailing `block size:` text / two-field spare rows.
    let runner = Arc::new(DispatchRunner::new(&[("status -L", C_STATUS_L)]));
    let c = make_client(&host, runner);
    assert_eq!(
        c.pool_disks("fxaux").await.expect("aux disks"),
        vec!["/dev/sda", "/dev/sdb"]
    );
    assert_eq!(
        topology_from_health(&parse_pool_health_with_groups("fxaux", C_STATUS_L)),
        "mirror"
    );
}

#[tokio::test]
async fn exported_pool_aliases_block_create_and_add() {
    let host = FakeHost::new();
    seed(&host, &["sda", "sdc"]);
    seed_by_id(&host, "scsi-0QEMU_QEMU_HARDDISK_SCRATCH-HDD1", "sda");
    seed_by_id(&host, "scsi-0QEMU_QEMU_HARDDISK_SCRATCH-HDD2", "sdc");

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", "ERR:no such pool"),
        ("import", A_IMPORT),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sda".into()],
            ..Default::default()
        })
        .await
        .expect_err("an exported pool's alias disk must be refused");
    assert!(
        err.to_string().contains("belongs to exported pool")
            && err.to_string().contains("fxmirror"),
        "{err:?}"
    );

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", ""),
        ("import", A_IMPORT),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .add_vdev("tank", "single", &["/dev/sda".into()], false)
        .await
        .expect_err("adding an exported pool's alias disk must be refused");
    assert!(
        err.to_string().contains("belongs to exported pool")
            && err.to_string().contains("fxmirror"),
        "{err:?}"
    );
}

#[tokio::test]
async fn draid_distributed_spare_label_does_not_fail_strict_or_import_lists() {
    // Synthetic: the captured fixtures contain no dRAID pool; only the dRAID
    // state is synthetic, the unrelated fxsingle block comes from A-import.
    let draid_status = "  pool: fxdraid
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\tfxdraid       ONLINE       0     0     0
\t  draid1-0    ONLINE       0     0     0
\t    sda       ONLINE       0     0     0
\t    sdc       ONLINE       0     0     0
\t    spare-0   ONLINE       0     0     0
\t      draid1-0-0 ONLINE   0     0     0
\tspares
\t  draid1-0-0  AVAIL

errors: No known data errors
";
    let single_block = pool_block(A_STATUS_L, "fxsingle");
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        (
            "list -H -o",
            "fxdraid\t19.5G\t332K\t19.5G\tONLINE\nfxsingle\t19.5G\t332K\t19.5G\tONLINE\n",
        ),
        ("status -L fxdraid", draid_status),
        ("status -L fxsingle", &single_block),
    ]));
    let c = make_client(&host, runner);
    let strict = c
        .pools_strict()
        .await
        .expect("a dRAID spare label must not fail the strict listing");
    assert_eq!(strict.len(), 2, "{strict:?}");
    let by_name = |name: &str| strict.iter().find(|p| p.name == name).unwrap();
    let draid = by_name("fxdraid");
    assert_eq!(draid.topology, "", "dRAID topology stays fail-closed");
    assert_eq!(
        draid.disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdc".to_string()][..])
    );
    let unrelated = by_name("fxsingle");
    assert_eq!(unrelated.topology, "single");
    assert_eq!(
        unrelated.disks.as_deref(),
        Some(&["/dev/sdb".to_string()][..])
    );

    let draid_import = "  pool: fxdraid
    id: 9001
 state: ONLINE
action: The pool can be imported using its name or numeric identifier.
config:

\tfxdraid          ONLINE
\t  draid1-0       ONLINE
\t    sda          ONLINE
\t    sdc          ONLINE
\t    spare-0      ONLINE
\t      draid1-0-0 ONLINE
\tspares\t
\t  draid1-0-0     AVAIL
";
    let combined = format!("{draid_import}\n{}", pool_block(A_IMPORT, "fxsingle"));
    let runner = Arc::new(DispatchRunner::new(&[("import", combined.as_str())]));
    let c = make_client(&host, runner);
    let pools = c
        .list_importable()
        .await
        .expect("a dRAID spare label must not fail the import listing");
    assert_eq!(pools.len(), 2, "{pools:?}");
    let by_name = |name: &str| pools.iter().find(|p| p.name == name).unwrap();
    let draid = by_name("fxdraid");
    assert_eq!(draid.topology, "");
    assert_eq!(
        draid.disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdc".to_string()][..])
    );
    let unrelated = by_name("fxsingle");
    assert_eq!(unrelated.topology, "single");
    assert_eq!(
        unrelated.disks.as_deref(),
        Some(&["/dev/sdb".to_string()][..])
    );
}

#[tokio::test]
async fn whole_disk_aux_members_stay_in_importable_ownership() {
    // Synthetic: the captured C-import fixture's aux members are zvol
    // stand-ins; no capture has whole-disk log/cache/spare import members.
    let fixture = "  pool: fxdiskaux
    id: 9002
 state: ONLINE
action: The pool can be imported using its name or numeric identifier.
config:

\tfxdiskaux          ONLINE
\t  mirror-0         ONLINE
\t    sda            ONLINE
\t    sdb            ONLINE
\tlogs\t
\t  sdd              ONLINE
\tcache
\t  sde
\tspares
\t  sdf
";
    let host = FakeHost::new();
    seed(&host, &["sda", "sdb", "sdd", "sde", "sdf"]);
    let runner = Arc::new(DispatchRunner::new(&[("import", fixture)]));
    let c = make_client(&host, runner);
    let pools = c.list_importable().await.expect("list importable");
    assert_eq!(pools.len(), 1);
    assert_eq!(
        pools[0].disks.as_deref(),
        Some(
            &[
                "/dev/sda".to_string(),
                "/dev/sdb".to_string(),
                "/dev/sdd".to_string(),
                "/dev/sde".to_string(),
                "/dev/sdf".to_string(),
            ][..]
        ),
        "whole-disk log/cache/spare members belong in the ownership map"
    );

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", "ERR:no such pool"),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sdd".into()],
            ..Default::default()
        })
        .await
        .expect_err("a log disk of an exported pool must be refused by create");
    assert!(err.to_string().contains("exported pool"), "{err:?}");

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", ""),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .add_vdev("tank", "single", &["/dev/sde".into()], false)
        .await
        .expect_err("a cache disk of an exported pool must be refused by add");
    assert!(err.to_string().contains("exported pool"), "{err:?}");
}

#[tokio::test]
async fn group_named_real_aliases_stay_in_importable_ownership() {
    // Synthetic: the captures have no exported pool whose real disk aliases
    // are literally `logs`/`cache`; persistent GPT labels and mapper names
    // survive ZFS writes and print stripped by `zpool import`.
    let fixture = "  pool: fxowned
    id: 9100
 state: ONLINE
action: The pool can be imported using its name or numeric identifier.
config:

\tfxowned         ONLINE
\t  mirror-0      ONLINE
\t    logs        ONLINE
\t    cache       ONLINE
";
    let host = FakeHost::new();
    seed(&host, &["sda"]);
    std::fs::create_dir_all(host.root.join("dev/disk/by-partlabel")).unwrap();
    std::fs::create_dir_all(host.root.join("dev/mapper")).unwrap();
    std::os::unix::fs::symlink("../../sda", host.root.join("dev/disk/by-partlabel/logs")).unwrap();
    std::os::unix::fs::symlink("../sdb", host.root.join("dev/mapper/cache")).unwrap();

    let runner = Arc::new(DispatchRunner::new(&[("import", fixture)]));
    let c = make_client(&host, runner);
    let pools = c.list_importable().await.expect("list importable");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].topology, "mirror");
    assert_eq!(
        pools[0].disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdb".to_string()][..])
    );

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", "ERR:no such pool"),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sda".into()],
            ..Default::default()
        })
        .await
        .expect_err("a `logs`-labelled disk of an exported pool must be refused");
    assert!(err.to_string().contains("exported pool"), "{err:?}");

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", ""),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .add_vdev("tank", "single", &["/dev/sdb".into()], false)
        .await
        .expect_err("a `cache`-mapped disk of an exported pool must be refused");
    assert!(err.to_string().contains("exported pool"), "{err:?}");
}

#[tokio::test]
async fn numeric_and_zvol_shaped_aliases_stay_in_importable_ownership() {
    // Synthetic: the captures have no exported pool whose real disk aliases
    // are numeric or zvol-shaped (`by-label/1234`, `by-partlabel/zd0`).
    let fixture = "  pool: fxaliases
    id: 9101
 state: ONLINE
action: The pool can be imported using its name or numeric identifier.
config:

\tfxaliases       ONLINE
\t  mirror-0      ONLINE
\t    1234        ONLINE
\t    zd0         ONLINE
";
    let host = FakeHost::new();
    seed(&host, &["sda"]);
    std::fs::create_dir_all(host.root.join("dev/disk/by-label")).unwrap();
    std::fs::create_dir_all(host.root.join("dev/disk/by-partlabel")).unwrap();
    std::os::unix::fs::symlink("../../sda", host.root.join("dev/disk/by-label/1234")).unwrap();
    std::os::unix::fs::symlink("../../sdb", host.root.join("dev/disk/by-partlabel/zd0")).unwrap();

    let runner = Arc::new(DispatchRunner::new(&[("import", fixture)]));
    let c = make_client(&host, runner);
    let pools = c.list_importable().await.expect("list importable");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].topology, "mirror");
    assert_eq!(
        pools[0].disks.as_deref(),
        Some(&["/dev/sda".to_string(), "/dev/sdb".to_string()][..])
    );

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", "ERR:no such pool"),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sda".into()],
            ..Default::default()
        })
        .await
        .expect_err("a numeric-labelled disk of an exported pool must be refused");
    assert!(err.to_string().contains("exported pool"), "{err:?}");

    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", ""),
        ("list tank", ""),
        ("import", fixture),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .add_vdev("tank", "single", &["/dev/sdb".into()], false)
        .await
        .expect_err("a zd0-labelled disk of an exported pool must be refused");
    assert!(err.to_string().contains("exported pool"), "{err:?}");
}

#[tokio::test]
async fn pools_strict_rejects_a_pool_with_no_member_disks() {
    // Synthetic: the captures contain no pool with zero member rows.
    let empty = "  pool: tank
 state: ONLINE
config:

\tNAME STATE READ WRITE CKSUM
\ttank ONLINE 0 0 0

errors: No known data errors
";
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", ""),
        ("list -H -o", "tank\t10G\t1G\t9G\tONLINE\n"),
        ("status -L", empty),
    ]));
    let c = make_client(&host, runner);
    let err = c
        .pools_strict()
        .await
        .expect_err("a strict pool with no members must fail closed");
    assert!(
        err.to_string().contains("no readable member disks"),
        "{err:?}"
    );
    let best = c.pools().await.expect("best-effort listing still returns");
    assert_eq!(best.len(), 1);
    assert!(best[0].disks.is_none());

    let err = c
        .pool_members_strict()
        .await
        .expect_err("the strict ownership map must not skip an empty-member pool");
    assert!(
        err.to_string().contains("no readable member disks"),
        "{err:?}"
    );
}

#[tokio::test]
async fn pools_strict_fails_on_a_status_error_while_pools_is_best_effort() {
    let host = FakeHost::new();
    let runner = Arc::new(DispatchRunner::new(&[
        ("list -Hp -o", "tank\t12.500000\n"),
        ("list -H -o", "tank\t10T\t1T\t9T\tONLINE\n"),
        ("status -L", "ERR:status -L failed"),
    ]));
    let c = make_client(&host, runner);

    let err = c.pools_strict().await.expect_err("strict must fail");
    assert!(matches!(err, ZfsError::Other(_)), "{err:?}");

    let best = c.pools().await.expect("best-effort listing still returns");
    assert_eq!(best.len(), 1);
    assert!(best[0].disks.is_none());
    assert_eq!(best[0].topology, "");
}

#[tokio::test]
async fn active_pool_listing_reports_topology_for_pools_and_pools_strict() {
    let host = FakeHost::new();
    let runner = make_runner_for("fxraidz", B_STATUS_L);
    let c = make_client(&host, runner);

    let pools = c.pools().await.expect("list pools");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].name, "fxraidz");
    assert_eq!(pools[0].topology, "raidz1");

    let strict = c.pools_strict().await.expect("strict list pools");
    assert_eq!(strict.len(), 1);
    assert_eq!(strict[0].name, "fxraidz");
    assert_eq!(strict[0].topology, "raidz1");
    assert_eq!(
        strict[0].disks.as_ref().map(Vec::len),
        Some(3),
        "strict listing keeps the members"
    );
}

#[tokio::test]
async fn pools_expose_the_fragmentation_percent() {
    let host = FakeHost::new();
    let runner = make_runner_for("fxraidz", B_STATUS_L);
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let pools = c.pools().await.expect("list pools");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].fragmentation_percent, Some(12.5));
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|a| a == &vec!["list", "-Hp", "-o", "name,fragmentation"]),
        "fragmentation must come from zpool list, not be synthesized"
    );
}

#[test]
fn a_pool_named_logs_with_a_real_logs_group_surfaces_both() {
    // The collision case: a pool named `logs` AND a real `logs` group prints two
    // rows named `logs` (the pool row first, then the group). The pool row must
    // keep its data vdevs, and the real group must surface in PoolHealth.logs.
    // Synthetic: the captures have no pool named like a vdev group.
    let out = "  pool: logs
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\tlogs          ONLINE       0     0     0
\t  raidz2-0    ONLINE       0     0     0
\t    sdb       ONLINE       0     0     0
\t    sdc       ONLINE       0     0     0
\t    sdd       ONLINE       0     0     0
\t    sde       ONLINE       0     0     0
\tlogs
\t  mirror-1    ONLINE       0     0     0
\t    sdg       ONLINE       0     0     0
\t    sdh       ONLINE       0     0     0

errors: No known data errors
";
    let health = parse_pool_health("logs", out);
    assert_eq!(health.config.len(), 1, "only the pool row stays in config");
    assert_eq!(health.config[0].name, "logs");
    let children: Vec<&str> = health.config[0]
        .devices
        .as_ref()
        .expect("data vdevs stay in the tree")
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(children, vec!["raidz2-0"], "{children:?}");

    assert_eq!(
        log_vdevs(&health),
        vec!["mirror-1"],
        "the real group surfaces"
    );
    assert_eq!(log_leaf_disks(&health), vec!["sdg", "sdh"]);
    assert!(has_vdev_group(&health, "logs"));
}

#[test]
fn a_pool_named_like_group_is_not_treated_as_that_group() {
    // A pool may itself be named `logs`/`log` (a valid pool name). Its own pool
    // row/name must never be classified as the `logs` group, or its data vdevs
    // would move into `PoolHealth.logs` and `zpool remove` could target them.
    // Synthetic: the captures have no pool named like a vdev group.
    let out = "  pool: logs
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\tlogs          ONLINE       0     0     0
\t  raidz2-0    ONLINE       0     0     0
\t    sdb       ONLINE       0     0     0
\t    sdc       ONLINE       0     0     0
\t    sdd       ONLINE       0     0     0
\t    sde       ONLINE       0     0     0

errors: No known data errors
";
    for pool_name in ["logs", "log", "spares", "special"] {
        let health = parse_pool_health(
            pool_name,
            &out.replace("pool: logs", &format!("pool: {pool_name}"))
                .replace(
                    "\tlogs          ONLINE",
                    &format!("\t{pool_name}          ONLINE"),
                ),
        );
        assert_eq!(health.config.len(), 1, "the pool row must survive");
        assert_eq!(health.config[0].name, pool_name);
        assert!(log_vdevs(&health).is_empty(), "no logs group");
        assert!(!has_vdev_group(&health, "logs"));
        assert!(spare_members(&health).is_empty(), "no spares group");
        assert!(health.special.is_none(), "no special group");
        let children: Vec<&str> = health.config[0]
            .devices
            .as_ref()
            .expect("data vdevs stay in the tree")
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(children, vec!["raidz2-0"], "{children:?}");
    }
}

#[tokio::test]
async fn add_log_refuses_while_a_scrub_runs() {
    let host = FakeHost::new();
    // Synthetic: the captures contain no in-progress scrub.
    let scrub = "  pool: tank\n state: ONLINE\n  scan: scrub in progress since Sun Jan  4 01:00:00 2026\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n\nerrors: No known data errors\n";
    let runner = make_runner(scrub);
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    let err = c
        .add_log_vdev("tank", "/dev/sdf", false)
        .await
        .expect_err("a scan blocks a log add");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("add")));
}

// ---- Disk replacement and per-vdev lifecycle (FR-STO-16) ------------------

/// A two-disk mirror; `failed` makes one leg FAULTED, `offline` makes it
/// OFFLINE, and neither makes both legs ONLINE.
///
/// Synthetic: the captured fixtures have no FAULTED/OFFLINE mirror leg.
fn mirror_status(failed: bool, offline: bool) -> String {
    let leg = if failed {
        "FAULTED"
    } else if offline {
        "OFFLINE"
    } else {
        "ONLINE"
    };
    let state = if failed || offline {
        "DEGRADED"
    } else {
        "ONLINE"
    };
    format!(
        "  pool: tank
 state: {state}
  scan: scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024
config:

\tNAME          STATE     READ WRITE CKSUM
\ttank          {state}       0     0     0
\t  mirror-0    {state}       0     0     0
\t    sdb       ONLINE       0     0     0
\t    sdc       {leg}       0     0     0

errors: No known data errors
"
    )
}

#[tokio::test]
async fn replace_disk_builds_the_replace_argv_argv_only() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(true, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    c.replace_disk("tank", "/dev/sdc", "/dev/sdf", false)
        .await
        .expect("replace the faulted leg");

    let recorded = calls.lock().unwrap().clone();
    let replace = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("replace"))
        .expect("a zpool replace ran");
    assert_eq!(
        replace,
        &vec![
            "replace".to_string(),
            "tank".to_string(),
            "sdc".to_string(),
            "/dev/sdf".to_string()
        ],
        "the old member must be the name zpool status printed, and the new disk a separate argv"
    );
}

#[tokio::test]
async fn replace_disk_can_replace_in_place() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(true, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.replace_disk("tank", "sdc", "", false)
        .await
        .expect("in-place replace");

    let recorded = calls.lock().unwrap().clone();
    let replace = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("replace"))
        .expect("a zpool replace ran");
    assert_eq!(
        replace,
        &vec!["replace".to_string(), "tank".to_string(), "sdc".to_string()]
    );
}

#[tokio::test]
async fn replace_disk_refuses_a_device_that_is_not_a_member() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(true, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdg"]);

    let err = c
        .replace_disk("tank", "/dev/sdg", "/dev/sdf", false)
        .await
        .expect_err("only a real member can be replaced");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("replace")));
}

#[tokio::test]
async fn replace_disk_refuses_while_an_expansion_is_in_progress() {
    let host = FakeHost::new();
    let runner = make_runner(&expanding_status());
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    let err = c
        .replace_disk("tank", "sdb", "/dev/sdf", false)
        .await
        .expect_err("an expansion blocks a replace");
    assert!(matches!(err, ZfsError::Conflict(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("replace")));
}

#[tokio::test]
async fn offline_disk_builds_the_offline_argv() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.offline_disk("tank", "/dev/sdb", false)
        .await
        .expect("offline a healthy leg");

    let recorded = calls.lock().unwrap().clone();
    let offline = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("offline"))
        .expect("a zpool offline ran");
    assert_eq!(
        offline,
        &vec!["offline".to_string(), "tank".to_string(), "sdb".to_string()]
    );
}

#[tokio::test]
async fn offline_refuses_a_spare_and_the_only_stripe_disk() {
    let host = FakeHost::new();
    let runner = make_runner(&status(true, false));
    let c = make_client(&host, runner);

    let err = c
        .offline_disk("tank", "sdf", false)
        .await
        .expect_err("a spare is not offlined");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");

    // A single-disk stripe pool would fault if its only disk went offline.
    // Captured A-status-L output has the kernel-named single pool `fxsingle`.
    let single = pool_block(A_STATUS_L, "fxsingle");
    let host = FakeHost::new();
    let runner = make_runner_for("fxsingle", &single);
    let calls = runner.calls();
    let c = make_client(&host, runner);
    let err = c
        .offline_disk("fxsingle", "sdb", false)
        .await
        .expect_err("the only data disk must stay online");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("offline")));
}

#[tokio::test]
async fn online_disk_builds_the_online_argv() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, true));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.online_disk("tank", "sdc", false)
        .await
        .expect("bring an offline leg back");

    let recorded = calls.lock().unwrap().clone();
    let online = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("online"))
        .expect("a zpool online ran");
    assert_eq!(
        online,
        &vec!["online".to_string(), "tank".to_string(), "sdc".to_string()]
    );
}

#[tokio::test]
async fn attach_disk_builds_the_attach_argv_for_a_mirror() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    c.attach_disk("tank", "mirror-0", "/dev/sdf", false)
        .await
        .expect("attach to the mirror");

    let recorded = calls.lock().unwrap().clone();
    let attach = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("attach"))
        .expect("a zpool attach ran");
    assert_eq!(
        attach,
        &vec![
            "attach".to_string(),
            "tank".to_string(),
            "mirror-0".to_string(),
            "/dev/sdf".to_string()
        ]
    );
}

#[tokio::test]
async fn attach_disk_refuses_a_raidz_vdev() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);
    seed(&host, &["sdf"]);

    let err = c
        .attach_disk("tank", "raidz2-0", "/dev/sdf", false)
        .await
        .expect_err("RAIDZ uses the expansion route, not a mirror attach");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("attach")));
}

#[tokio::test]
async fn detach_disk_builds_the_detach_argv_for_a_mirror_member() {
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    c.detach_disk("tank", "/dev/sdb")
        .await
        .expect("detach a mirror leg");

    let recorded = calls.lock().unwrap().clone();
    let detach = recorded
        .iter()
        .find(|a| a.first().map(String::as_str) == Some("detach"))
        .expect("a zpool detach ran");
    assert_eq!(
        detach,
        &vec!["detach".to_string(), "tank".to_string(), "sdb".to_string()]
    );
}

#[tokio::test]
async fn detach_disk_refuses_a_raidz_member() {
    let host = FakeHost::new();
    let runner = make_runner(&status(false, false));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let err = c
        .detach_disk("tank", "sdb")
        .await
        .expect_err("a RAIDZ member is not detached");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("detach")));
}

#[tokio::test]
async fn offline_refuses_the_last_healthy_mirror_leg() {
    // mirror_status(false, false): sdb ONLINE, sdc ONLINE. Offlining sdb is
    // fine (sdc keeps serving). Offlining the only remaining ONLINE leg would
    // fault the mirror, so build a fixture where one leg is already OFFLINE.
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, true));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    // sdb is the only ONLINE leg; sdc is OFFLINE.
    let err = c
        .offline_disk("tank", "sdb", false)
        .await
        .expect_err("the last healthy leg must not go offline");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("offline")));
}

#[tokio::test]
async fn detach_refuses_the_last_healthy_mirror_leg() {
    // sdb ONLINE, sdc FAULTED: detaching sdb leaves no usable leg.
    let host = FakeHost::new();
    let runner = make_runner(&mirror_status(false, true));
    let calls = runner.calls();
    let c = make_client(&host, runner);

    let err = c
        .detach_disk("tank", "sdb")
        .await
        .expect_err("detaching the last usable leg must be a 400, not a 500");
    assert!(matches!(err, ZfsError::Validation(_)), "{err:?}");
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.first().map(String::as_str) == Some("detach")));
}
