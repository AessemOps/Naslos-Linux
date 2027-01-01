//! Port of the Go agent's zfs validation tests (NAS-003): caller input must
//! never reach `zpool`/`zfs`/`wipefs` argv unchecked, and every refusal must
//! assert that no command ran.

mod common;

use common::{ran_command, FakeHost, FakeRunner};
use naslos_agent::zfs::dataset::{
    is_busy_error, validate_dataset_name, validate_dataset_options, validate_dataset_path,
    validate_schedule_id,
};
use naslos_agent::zfs::devices::{is_whole_disk, normalize_vdev_topology, validate_pool_name};
use naslos_agent::zfs::operations::parse_pool_health;
use naslos_agent::zfs::PoolConfig;
use naslos_agent::zfs::{ZfsClient, ZfsError};
use std::collections::HashMap;
use std::sync::Arc;

fn client(host: &FakeHost, runner: Arc<FakeRunner>) -> ZfsClient {
    ZfsClient::new(runner, host.root.clone())
}

#[test]
fn validators_classify_as_validation_errors() {
    let cases: Vec<(&str, Result<(), ZfsError>)> = vec![
        ("pool name", validate_pool_name("-f")),
        ("dataset name", validate_dataset_name("../etc")),
        ("dataset path", validate_dataset_path("data")),
        (
            "snapshot name",
            naslos_agent::zfs::backup::validate_snapshot_name("a/b"),
        ),
        (
            "dataset options",
            validate_dataset_options(&HashMap::from([(
                "mountpoint".to_string(),
                "/".to_string(),
            )])),
        ),
        ("topology", normalize_vdev_topology("raidz9").map(|_| ())),
    ];

    for (name, result) in cases {
        let err = result.expect_err(&format!("{name} accepted invalid input"));
        assert!(
            err.is_validation(),
            "{name}: error {err:?} is not a Validation error, so the HTTP layer would answer 500"
        );
    }
}

#[tokio::test]
async fn create_pool_refusals_before_any_host_call() {
    let cases: Vec<(&str, PoolConfig, &str)> = vec![
        (
            "flag-shaped pool name",
            PoolConfig {
                name: "-f".into(),
                disks: vec!["/dev/sdb".into()],
                ..Default::default()
            },
            "pool name",
        ),
        (
            "path-shaped pool name",
            PoolConfig {
                name: "../etc".into(),
                disks: vec!["/dev/sdb".into()],
                ..Default::default()
            },
            "pool name",
        ),
        (
            "unknown topology",
            PoolConfig {
                name: "tank".into(),
                topology: "raidz9".into(),
                disks: vec!["/dev/sdb".into()],
                ..Default::default()
            },
            "topology",
        ),
        (
            "no disks",
            PoolConfig {
                name: "tank".into(),
                ..Default::default()
            },
            "at least one disk",
        ),
        (
            "mirror with one disk",
            PoolConfig {
                name: "tank".into(),
                topology: "mirror".into(),
                disks: vec!["/dev/sdb".into()],
                ..Default::default()
            },
            "needs at least 2",
        ),
        (
            "unsupported option",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdb".into()],
                options: HashMap::from([("mountpoint".to_string(), "/".to_string())]),
                ..Default::default()
            },
            "unsupported dataset option",
        ),
        (
            "bad compression",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdb".into()],
                options: HashMap::from([("compression".to_string(), "magic".to_string())]),
                ..Default::default()
            },
            "unsupported compression",
        ),
    ];

    for (name, cfg, want) in cases {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        let err = c
            .create_pool(&cfg)
            .await
            .expect_err(&format!("{name}: expected an error"));
        assert!(
            err.to_string().contains(want),
            "{name}: error {err:?} should mention {want:?}"
        );
        assert!(
            !ran_command(&calls, "create") && !ran_command(&calls, "wipefs"),
            "{name}: a refused request still ran a command"
        );
    }
}

#[tokio::test]
async fn create_pool_refuses_bad_disks() {
    let cases: Vec<(&str, PoolConfig, &str)> = vec![
        (
            "relative disk",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["sdb".into()],
                ..Default::default()
            },
            "absolute path",
        ),
        (
            "traversal in path",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/../etc/passwd".into()],
                ..Default::default()
            },
            "invalid disk path",
        ),
        (
            "absent device",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdz".into()],
                ..Default::default()
            },
            "not found",
        ),
        (
            "duplicate disk",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdb".into(), "/dev/sdb".into()],
                ..Default::default()
            },
            "more than once",
        ),
        (
            "bad cache device",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdb".into()],
                cache: "/dev/sdz".into(),
                ..Default::default()
            },
            "not found",
        ),
        (
            "cache is also a data disk",
            PoolConfig {
                name: "tank".into(),
                disks: vec!["/dev/sdb".into()],
                cache: "/dev/sdb".into(),
                ..Default::default()
            },
            "both a data disk and the cache",
        ),
    ];

    for (name, cfg, want) in cases {
        let host = FakeHost::new();
        // 1: the pool does not exist yet; 2: no pools, so no disk is a member.
        let runner = Arc::new(FakeRunner::new(&[
            "ERR:cannot open 'tank': no such pool\n",
            "",
        ]));
        let calls = runner.calls();
        let c = client(&host, runner);

        let err = c
            .create_pool(&cfg)
            .await
            .expect_err(&format!("{name}: expected an error"));
        assert!(
            err.to_string().contains(want),
            "{name}: error {err:?} should mention {want:?}"
        );
        assert!(
            !ran_command(&calls, " create "),
            "{name}: a refused request still ran zpool create"
        );
    }
}

#[tokio::test]
async fn create_pool_refuses_disk_in_another_pool() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "other\t10G\t1G\t9G\tONLINE\n",
        "config:\n\n        NAME   STATE  READ WRITE CKSUM\n        other  ONLINE 0 0 0\n          /dev/sdb ONLINE 0 0 0\n\n",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sdb".into()],
            ..Default::default()
        })
        .await
        .expect_err("expected an error");
    assert!(
        err.to_string().contains("already belongs to pool"),
        "error {err:?} should name the owning pool"
    );
    assert!(
        !ran_command(&calls, " create "),
        "a refused request still ran zpool create"
    );
}

#[tokio::test]
async fn create_pool_command_line() {
    let host = FakeHost::new();
    // Seed wipefs so both the data disks and the cache disk are wiped.
    std::fs::create_dir_all(host.root.join("usr/bin")).unwrap();
    std::fs::write(host.root.join("usr/bin/wipefs"), b"").unwrap();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "",
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let c = client(&host, runner);

    c.create_pool(&PoolConfig {
        name: "tank".into(),
        topology: "mirror".into(),
        disks: vec!["/dev/sdb".into(), "/dev/sdc".into()],
        cache: "/dev/sdd".into(),
        options: HashMap::from([("compression".to_string(), "lz4".to_string())]),
    })
    .await
    .expect("CreatePool should succeed");

    assert!(
        ran_command(
            &calls,
            "/usr/local/sbin/zpool create -f -o ashift=12 tank mirror /dev/sdb /dev/sdc"
        ),
        "want the mirror create line; calls: {:?}",
        calls.lock().unwrap()
    );
    assert!(
        ran_command(&calls, "/usr/local/sbin/zpool add -f tank cache /dev/sdd"),
        "want the cache device added; calls: {:?}",
        calls.lock().unwrap()
    );
    assert!(
        ran_command(&calls, "/usr/bin/wipefs --all /dev/sdd"),
        "the cache disk must be wiped alongside the data disks; calls: {:?}",
        calls.lock().unwrap()
    );

    // Exact argv: each disk must be its own argument. A joined string
    // assertion would still pass if `tank mirror` were one argument.
    let recorded = argv.lock().unwrap().clone();
    assert!(
        recorded.iter().any(|a| a
            == &vec![
                "create".to_string(),
                "-f".to_string(),
                "-o".to_string(),
                "ashift=12".to_string(),
                "tank".to_string(),
                "mirror".to_string(),
                "/dev/sdb".to_string(),
                "/dev/sdc".to_string(),
            ]),
        "create argv did not keep every element separate: {recorded:?}"
    );
}

#[tokio::test]
async fn create_pool_enables_spare_autoreplace_by_default() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.create_pool(&PoolConfig {
        name: "tank".into(),
        disks: vec!["/dev/sdb".into()],
        ..Default::default()
    })
    .await
    .expect("create should succeed");

    assert!(
        ran_command(&calls, "zfs set naslos:spare-autoreplace=on tank"),
        "a new pool must default auto-replace ON; calls: {:?}",
        calls.lock().unwrap()
    );
}

#[tokio::test]
async fn spare_autoreplace_property_reads_absent_and_set() {
    let host = FakeHost::new();

    // Absent: `zfs get -H -o value` prints `-`; it maps to None (reads as OFF).
    let runner = Arc::new(FakeRunner::new(&["-\n"]));
    let c = client(&host, runner.clone());
    let value = c.spare_autoreplace_property("tank").await.expect("read");
    assert_eq!(value, None);
    assert!(ran_command(
        &runner.calls(),
        "zfs get -H -o value naslos:spare-autoreplace tank"
    ));

    let runner = Arc::new(FakeRunner::new(&["on\n"]));
    let c = client(&host, runner.clone());
    let value = c.spare_autoreplace_property("tank").await.expect("read");
    assert_eq!(value.as_deref(), Some("on"));

    let runner = Arc::new(FakeRunner::new(&[""]));
    let c = client(&host, runner.clone());
    c.set_spare_autoreplace_property("tank", false)
        .await
        .expect("set off");
    assert!(ran_command(
        &runner.calls(),
        "zfs set naslos:spare-autoreplace=off tank"
    ));
}

#[test]
fn spare_autoreplace_parse_treats_absent_as_off() {
    use naslos_agent::zfs::operations::parse_spare_autoreplace;
    assert!(parse_spare_autoreplace(Some("on")));
    assert!(parse_spare_autoreplace(Some("true")));
    assert!(!parse_spare_autoreplace(None));
    assert!(!parse_spare_autoreplace(Some("")));
    assert!(!parse_spare_autoreplace(Some("garbage")));
}

#[tokio::test]
async fn pool_sinks_refuse_invalid_names() {
    let bad = ["", "  ", "-f", "tank/name", "../etc", "tank pool"];
    for name in bad {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        assert!(
            c.destroy_pool(name, false).await.is_err(),
            "DestroyPool({name:?})"
        );
        assert!(c.pool_status(name).await.is_err(), "PoolStatus({name:?})");
        assert!(c.pool_health(name).await.is_err(), "PoolHealth({name:?})");
        assert!(c.export_pool(name).await.is_err(), "ExportPool({name:?})");
        assert!(c.datasets(name).await.is_err(), "Datasets({name:?})");

        assert!(
            calls.lock().unwrap().is_empty(),
            "refused name {name:?} still ran a command"
        );
    }
}

#[tokio::test]
async fn import_pool_validates_a_named_pool() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    assert!(c.import_pool("-f", false).await.is_err());
    assert!(c.import_pool("tank/name", false).await.is_err());
    assert!(calls.lock().unwrap().is_empty());

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    c.import_pool("", false)
        .await
        .expect("import-all is accepted");
    assert!(ran_command(&calls, "/usr/local/sbin/zpool import -N"));
}

#[tokio::test]
async fn snapshot_refuses_invalid_arguments() {
    let cases: Vec<(&str, &str, &str, &str)> = vec![
        (
            "flag-shaped snapshot",
            "tank/data",
            "-r",
            "must not start with '-'",
        ),
        (
            "snapshot with a slash",
            "tank/data",
            "a/b",
            "must not contain",
        ),
        (
            "snapshot with a space",
            "tank/data",
            "a b",
            "must not contain",
        ),
        (
            "dataset without a pool",
            "data",
            "snap1",
            "must be <pool>/<name>",
        ),
        (
            "absolute dataset",
            "/tank/data",
            "snap1",
            "not an absolute path",
        ),
        (
            "dataset with a snapshot",
            "tank/data@old",
            "snap1",
            "must not contain '@'",
        ),
    ];
    for (name, dataset, snap, want) in cases {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        let err = c
            .snapshot(dataset, snap)
            .await
            .expect_err(&format!("{name}: expected an error"));
        assert!(
            err.to_string().contains(want),
            "{name}: error {err:?} should mention {want:?}"
        );
        assert!(calls.lock().unwrap().is_empty(), "{name}: a command ran");
    }

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    c.snapshot("tank/data", "buddy-20260101T000000Z-abcd")
        .await
        .expect("valid snapshot");
    assert!(ran_command(
        &calls,
        "/usr/local/sbin/zfs snapshot tank/data@buddy-20260101T000000Z-abcd"
    ));
}

#[tokio::test]
async fn snapshots_refuses_invalid_dataset() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    assert!(c.snapshots("tank/data@old").await.is_err());
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn recursive_snapshot_command_line() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.snapshot_with("tank/data", "naslos-auto-ab-20260105T101500Z", true)
        .await
        .expect("valid recursive snapshot");
    assert!(ran_command(
        &calls,
        "/usr/local/sbin/zfs snapshot -r tank/data@naslos-auto-ab-20260105T101500Z"
    ));
}

#[tokio::test]
async fn destroy_snapshot_refuses_invalid_arguments() {
    let cases: Vec<(&str, &str, &str, &str)> = vec![
        (
            "flag-shaped snapshot",
            "tank/data",
            "-r",
            "must not start with '-'",
        ),
        (
            "snapshot with a slash",
            "tank/data",
            "a/b",
            "must not contain",
        ),
        (
            "dataset without a pool",
            "data",
            "snap1",
            "must be <pool>/<name>",
        ),
        (
            "dataset with a snapshot",
            "tank/data@old",
            "snap1",
            "must not contain '@'",
        ),
    ];
    for (name, dataset, snap, want) in cases {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        let err = c
            .destroy_snapshot(dataset, snap)
            .await
            .expect_err(&format!("{name}: expected an error"));
        assert!(
            err.to_string().contains(want),
            "{name}: error {err:?} should mention {want:?}"
        );
        assert!(calls.lock().unwrap().is_empty(), "{name}: a command ran");
    }

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    c.destroy_snapshot("tank/data", "naslos-auto-ab-20260105T101500Z")
        .await
        .expect("valid snapshot");
    assert!(ran_command(
        &calls,
        "/usr/local/sbin/zfs destroy tank/data@naslos-auto-ab-20260105T101500Z"
    ));
}

#[tokio::test]
async fn snapshot_paths_lists_creation_ordered_paths() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "tank/data@old\ntank/data@new\ntank/data/child@old\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let paths = c.snapshot_paths("tank/data").await.expect("paths");
    assert_eq!(
        paths,
        vec![
            "tank/data@old".to_string(),
            "tank/data@new".to_string(),
            "tank/data/child@old".to_string()
        ]
    );
    assert!(ran_command(
        &calls,
        "/usr/local/sbin/zfs list -H -t snapshot -o name -s creation -r tank/data"
    ));
}

#[tokio::test]
async fn snapshot_schedules_list_the_owner_property() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "tank/data@naslos-2026-01-05_10-15-00\tabc123\n\
         tank/data@manual-keep\t-\n\
         tank/data/child@naslos-2026-01-05_10-15-00\tabc123\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let snapshots = c
        .snapshot_schedules("tank/data")
        .await
        .expect("snapshot properties");
    assert_eq!(
        snapshots,
        vec![
            naslos_agent::zfs::SnapshotSchedule {
                path: "tank/data@naslos-2026-01-05_10-15-00".into(),
                schedule: "abc123".into(),
            },
            naslos_agent::zfs::SnapshotSchedule {
                path: "tank/data@manual-keep".into(),
                schedule: String::new(),
            },
            naslos_agent::zfs::SnapshotSchedule {
                path: "tank/data/child@naslos-2026-01-05_10-15-00".into(),
                schedule: "abc123".into(),
            },
        ]
    );
    assert!(ran_command(
        &calls,
        "/usr/local/sbin/zfs list -H -t snapshot -o name,user:naslos:schedule -s creation -r tank/data"
    ));
}

#[tokio::test]
async fn snapshot_schedule_refusals_never_reach_the_host() {
    for schedule in ["", "-f", "a b", "a@b", "a\nb"] {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        let err = c
            .set_snapshot_schedule("tank/data", "naslos-2026-01-05_10-15-00", schedule, false)
            .await
            .expect_err("invalid schedule id was accepted");
        assert!(err.is_validation(), "{schedule:?}: {err:?}");
        assert!(
            calls.lock().unwrap().is_empty(),
            "{schedule:?} reached a command"
        );
    }

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    assert!(c
        .set_snapshot_schedule("tank/data", "-r", "abc123", false)
        .await
        .is_err());
    assert!(c
        .set_snapshot_schedule("data", "naslos-2026-01-05_10-15-00", "abc123", false)
        .await
        .is_err());
    assert!(calls.lock().unwrap().is_empty());
    assert!(validate_schedule_id(&"a".repeat(129)).is_err());
    assert!(validate_schedule_id("0123456789abcdef").is_ok());
}

#[tokio::test]
async fn set_snapshot_schedule_writes_only_the_fixed_property() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[""]));
    let argv = runner.argv();
    let c = client(&host, runner);

    c.set_snapshot_schedule("tank/data", "naslos-2026-01-05_10-15-00", "abc123", false)
        .await
        .expect("valid property set");
    let argv = argv.lock().unwrap();
    assert_eq!(argv.len(), 1);
    assert_eq!(
        argv[0],
        vec![
            "set".to_string(),
            "user:naslos:schedule=abc123".to_string(),
            "tank/data@naslos-2026-01-05_10-15-00".to_string(),
        ]
    );
}

#[tokio::test]
async fn recursive_snapshot_schedule_tags_every_child_snapshot() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "tank/data@naslos-2026-01-05_10-15-00\n\
         tank/data/child@naslos-2026-01-05_10-15-00\n\
         tank/data/child@manual-keep\n\
         tank/data/other@naslos-2025-01-01_00-00-00\n",
        "",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.set_snapshot_schedule("tank/data", "naslos-2026-01-05_10-15-00", "abc123", true)
        .await
        .expect("recursive property set");
    let all = calls.lock().unwrap();
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(
        all[0],
        "/usr/local/sbin/zfs list -H -t snapshot -o name -r tank/data"
    );
    assert_eq!(
        all[1],
        "/usr/local/sbin/zfs set user:naslos:schedule=abc123 tank/data@naslos-2026-01-05_10-15-00"
    );
    assert_eq!(
        all[2],
        "/usr/local/sbin/zfs set user:naslos:schedule=abc123 tank/data/child@naslos-2026-01-05_10-15-00"
    );
}

#[tokio::test]
async fn scrub_refuses_invalid_pool_names() {
    for name in ["-f", "tank/name", "../tank", ""] {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);

        assert!(c.scrub_pool(name).await.is_err(), "{name:?} was accepted");
        assert!(
            calls.lock().unwrap().is_empty(),
            "{name:?} reached a command"
        );
    }

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    c.scrub_pool("tank").await.expect("valid pool");
    assert!(ran_command(&calls, "/usr/local/sbin/zpool scrub tank"));
}

// ---- devices -------------------------------------------------------------

#[tokio::test]
async fn add_vdev_command_line() {
    let cases: Vec<(&str, &str, Vec<&str>, bool, &str)> = vec![
        (
            "single disk",
            "single",
            vec!["/dev/sdb"],
            false,
            "/usr/local/sbin/zpool add tank /dev/sdb",
        ),
        (
            "empty topology means stripe",
            "",
            vec!["/dev/sdb"],
            false,
            "/usr/local/sbin/zpool add tank /dev/sdb",
        ),
        (
            "stripe spelling",
            "stripe",
            vec!["/dev/sdb", "/dev/sdc"],
            false,
            "/usr/local/sbin/zpool add tank /dev/sdb /dev/sdc",
        ),
        (
            "mirror",
            "mirror",
            vec!["/dev/sdb", "/dev/sdc"],
            false,
            "/usr/local/sbin/zpool add tank mirror /dev/sdb /dev/sdc",
        ),
        (
            "raidz2",
            "raidz2",
            vec!["/dev/sdb", "/dev/sdc", "/dev/sdd"],
            false,
            "/usr/local/sbin/zpool add tank raidz2 /dev/sdb /dev/sdc /dev/sdd",
        ),
        (
            "force is opt-in and comes before the pool",
            "mirror",
            vec!["/dev/sdb", "/dev/sdc"],
            true,
            "/usr/local/sbin/zpool add -f tank mirror /dev/sdb /dev/sdc",
        ),
    ];
    for (name, topology, disks, force, want) in cases {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&["tank\n", "tank\t1G\n", ""]));
        let calls = runner.calls();
        let c = client(&host, runner);
        let disks: Vec<String> = disks.iter().map(|s| s.to_string()).collect();

        c.add_vdev("tank", topology, &disks, force)
            .await
            .unwrap_or_else(|e| panic!("{name}: AddVDev failed: {e}"));
        let all = calls.lock().unwrap();
        let last = all.last().expect("no command ran");
        assert_eq!(last, want, "{name}: last command mismatch; all: {all:?}");
    }
}

#[tokio::test]
async fn add_vdev_refusals() {
    let cases: Vec<(&str, &str, &str, Vec<&str>, &str)> = vec![
        ("no disks", "tank", "mirror", vec![], "at least one disk"),
        (
            "mirror needs two",
            "tank",
            "mirror",
            vec!["/dev/sdb"],
            "at least 2 disks",
        ),
        (
            "raidz2 needs three",
            "tank",
            "raidz2",
            vec!["/dev/sdb", "/dev/sdc"],
            "at least 3 disks",
        ),
        (
            "raidz3 needs four",
            "tank",
            "raidz3",
            vec!["/dev/sdb", "/dev/sdc", "/dev/sdd"],
            "at least 4 disks",
        ),
        (
            "unknown topology",
            "tank",
            "raidz9",
            vec!["/dev/sdb"],
            "unsupported topology",
        ),
        (
            "bad pool name",
            "tank/../etc",
            "single",
            vec!["/dev/sdb"],
            "invalid pool name",
        ),
        (
            "relative disk",
            "tank",
            "single",
            vec!["sdb"],
            "absolute path under /dev",
        ),
        (
            "device does not exist",
            "tank",
            "single",
            vec!["/dev/sdq"],
            "not found on the node",
        ),
        (
            "duplicate disk",
            "tank",
            "single",
            vec!["/dev/sdb", "/dev/sdb"],
            "more than once",
        ),
    ];
    for (name, pool, topology, disks, want) in cases {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&["tank\n", "tank\t1G\n", ""]));
        let calls = runner.calls();
        let c = client(&host, runner);
        let disks: Vec<String> = disks.iter().map(|s| s.to_string()).collect();

        let err = c
            .add_vdev(pool, topology, &disks, false)
            .await
            .expect_err(&format!("{name}: expected an error"));
        assert!(
            err.to_string().contains(want),
            "{name}: error {err:?} should contain {want:?}"
        );
        assert!(
            !ran_command(&calls, " add "),
            "{name}: a refused request still ran zpool add"
        );
    }
}

#[tokio::test]
async fn add_vdev_refuses_disk_in_another_pool() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "tank\n",
        "other\t10G\t1G\t9G\tONLINE\n",
        "config:\n\n        NAME   STATE  READ WRITE CKSUM\n        other  ONLINE 0 0 0\n          /dev/sdb ONLINE 0 0 0\n\n",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .add_vdev("tank", "single", &["/dev/sdb".to_string()], true)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("already belongs to pool"));
    assert!(!ran_command(&calls, " add "));
}

#[tokio::test]
async fn add_vdev_missing_pool_is_reported() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'nosuch': no such pool\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .add_vdev("nosuch", "single", &["/dev/sdb".to_string()], false)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("not found"));
    assert!(!ran_command(&calls, " add "));
}

#[test]
fn is_whole_disk_cases() {
    for name in ["sda", "vdb", "hdc", "nvme0n1"] {
        assert!(is_whole_disk(name), "isWholeDisk({name}) should be true");
    }
    for name in [
        "sda1",
        "vdb12",
        "nvme0n1p1",
        "loop0",
        "sr0",
        "zram0",
        "dm-0",
    ] {
        assert!(!is_whole_disk(name), "isWholeDisk({name}) should be false");
    }
}

#[test]
fn validate_pool_name_cases() {
    for ok in ["tank", "pool1", "my-pool", "a.b_c:d"] {
        assert!(validate_pool_name(ok).is_ok(), "ValidatePoolName({ok:?})");
    }
    for bad in [
        "",
        "  ",
        "-tank",
        "tank/name",
        "tank pool",
        "../etc",
        "tank@snap",
    ] {
        assert!(
            validate_pool_name(bad).is_err(),
            "ValidatePoolName({bad:?})"
        );
    }
}

#[test]
fn is_busy_error_matches_the_stale_mount_signature() {
    assert!(is_busy_error("cannot destroy 'tank/x': dataset is busy"));
    assert!(is_busy_error("cannot destroy 'tank/x': dataset is busy\n"));
    assert!(!is_busy_error("dataset is in use"));
}

/// A disk whose pool is only *importable* must not be wiped: `wipefs --all`
/// destroys the label before `zpool import` could recover it.
#[tokio::test]
async fn create_pool_refuses_disk_in_an_exported_pool() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "",
        "   pool: backup\n     id: 1\n  state: ONLINE\n action: import it\n config:\n\n        NAME        STATE     READ WRITE CKSUM\n        backup      ONLINE       0     0     0\n          /dev/sdb  ONLINE       0     0     0\n\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sdb".into()],
            ..Default::default()
        })
        .await
        .expect_err("an exported pool's disk must be refused");
    assert!(err.to_string().contains("exported pool"), "{err:?}");
    assert!(!ran_command(&calls, "wipefs"), "the disk was wiped");
    assert!(!ran_command(&calls, " create "));
}

/// If a pool's status cannot be read, ownership is unknown: fail closed.
#[tokio::test]
async fn create_pool_fails_closed_when_a_pool_status_errors() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "other\t10G\t1G\t9G\tONLINE\n",
        "ERR:status: pool I/O is currently suspended\n",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev/sdc".into()],
            ..Default::default()
        })
        .await
        .expect_err("an unreadable pool status must abort the create");
    assert!(!err.to_string().is_empty());
    assert!(!ran_command(&calls, "wipefs"), "the disk was wiped");
    assert!(!ran_command(&calls, " create "));
}

/// `/dev//sdb` resolves to the same device as `/dev/sdb`, so it must not slip
/// past the ownership check.
#[tokio::test]
async fn create_pool_refuses_a_disk_alias() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank': no such pool\n",
        "other\t10G\t1G\t9G\tONLINE\n",
        "config:\n\n        NAME   STATE  READ WRITE CKSUM\n        other  ONLINE 0 0 0\n          /dev/sdb ONLINE 0 0 0\n\n",
        "",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .create_pool(&PoolConfig {
            name: "tank".into(),
            disks: vec!["/dev//sdb".into()],
            ..Default::default()
        })
        .await
        .expect_err("an alias of a pool member must be refused");
    assert!(err.to_string().contains("already belongs"), "{err:?}");
    assert!(!ran_command(&calls, "wipefs"));
}

/// `zpool destroy` must not force by default, and the force flag is opt-in.
#[tokio::test]
async fn destroy_pool_only_forces_when_requested() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&["", ""]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.destroy_pool("tank", false).await.expect("destroy");
    c.destroy_pool("tank", true).await.expect("destroy -f");

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[0].contains("destroy") && recorded[0].contains("tank"));
    assert!(!recorded[0].contains("-f"), "{}", recorded[0]);
    assert!(recorded[1].contains("-f"), "{}", recorded[1]);
}

#[tokio::test]
async fn disk_health_flattens_vdevs_to_whole_disks() {
    let host = FakeHost::new();
    let status = "  pool: tank\n state: DEGRADED\nconfig:\n\n\tNAME        STATE     READ WRITE CKSUM\n\ttank        DEGRADED     0     0     0\n\t  mirror-0  DEGRADED     0     0     0\n\t    sdb     ONLINE       0     0     0\n\t    sdc     FAULTED      1     2     3\n\nerrors: No known data errors\n";
    let runner = Arc::new(FakeRunner::new(&["tank\t10G\t1G\t9G\tDEGRADED\n", status]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let health = c.disk_health().await;
    assert_eq!(health.len(), 2);
    let sdb = health.get("/dev/sdb").expect("sdb");
    assert_eq!(sdb.pool, "tank");
    assert_eq!(sdb.vdev, "mirror-0");
    assert_eq!(sdb.state, "ONLINE");
    let sdc = health.get("/dev/sdc").expect("sdc");
    assert_eq!(sdc.state, "FAULTED");
    assert_eq!(sdc.read_errors, 1);
    assert_eq!(sdc.write_errors, 2);
    assert_eq!(sdc.cksum_errors, 3);
    assert!(
        ran_command(&calls, "zpool status -L tank"),
        "disk membership must resolve kernel device names, got {:?}",
        calls.lock().unwrap()
    );
}

/// A GUID-imported pool reports partitions (`sdc2`, `sdb1`) with `-L`; the
/// health map must still attribute them to the whole disks the page lists.
#[tokio::test]
async fn disk_health_maps_partition_members_to_whole_disks() {
    let host = FakeHost::new();
    let status = "  pool: Data\n state: ONLINE\nconfig:\n\n\tNAME        STATE     READ WRITE CKSUM\n\tData        ONLINE       0     0     0\n\t  sdc2      ONLINE       0     0     0\n\tcache\n\t  sdb1      ONLINE       0     0     0\n\nerrors: No known data errors\n";
    let runner = Arc::new(FakeRunner::new(&["Data\t11T\t1T\t10T\tONLINE\n", status]));
    let c = client(&host, runner);

    let health = c.disk_health().await;
    assert_eq!(health.len(), 2, "partition members must not be dropped");
    let sdc = health.get("/dev/sdc").expect("sdc2 belongs to sdc");
    assert_eq!(sdc.pool, "Data");
    assert_eq!(sdc.vdev, "sdc2");
    assert_eq!(sdc.state, "ONLINE");
    let sdb = health.get("/dev/sdb").expect("sdb1 belongs to sdb");
    assert_eq!(sdb.pool, "Data");
    assert_eq!(sdb.vdev, "cache");
}

/// One physical disk can carry more than one ZFS member (for example a data
/// partition plus a log partition). The per-disk map must keep the worse
/// state and all counters instead of letting the last member overwrite.
#[tokio::test]
async fn disk_health_merges_members_on_one_disk() {
    let host = FakeHost::new();
    let status = "  pool: tank\n state: DEGRADED\nconfig:\n\n\tNAME        STATE     READ WRITE CKSUM\n\ttank        DEGRADED     0     0     0\n\t  sdb1      FAULTED      1     2     3\n\tlogs\n\t  sdb2      ONLINE       4     5     6\n\nerrors: No known data errors\n";
    let runner = Arc::new(FakeRunner::new(&["tank\t10G\t1G\t9G\tDEGRADED\n", status]));
    let c = client(&host, runner);

    let health = c.disk_health().await;
    let sdb = health.get("/dev/sdb").expect("merged sdb");
    assert_eq!(sdb.state, "FAULTED", "the worse member must win");
    assert_eq!(sdb.pool, "tank");
    assert_eq!(sdb.vdev, "sdb1, logs", "both vdev labels must survive");
    assert_eq!(sdb.read_errors, 5);
    assert_eq!(sdb.write_errors, 7);
    assert_eq!(sdb.cksum_errors, 9);
}

/// Group rows are only needed for disk membership; the pool page's config
/// must keep its previous shape (no `cache` pseudo-device, no extra entry).
/// Cache (L2ARC) and dedup vdevs are cache/not-data, so they are classified
/// into their own fields and MUST NOT be folded into the data vdevs
/// (FR-STO-16): a replace or mirror attach must never target a cache disk as
/// if it were data.
#[test]
fn pool_health_config_omits_group_rows() {
    let status = "  pool: Data\n state: ONLINE\nconfig:\n\n\tNAME        STATE     READ WRITE CKSUM\n\tData        ONLINE       0     0     0\n\t  sdc2      ONLINE       0     0     0\n\tcache\n\t  sdb1      ONLINE       0     0     0\n\tdedup\n\t  sdd1      ONLINE       0     0     0\n\nerrors: No known data errors\n";
    let health = parse_pool_health("Data", status);
    assert_eq!(
        health.config.len(),
        1,
        "cache must not be a top-level entry"
    );
    assert_eq!(health.config[0].name, "Data");
    let children: Vec<&str> = health.config[0]
        .devices
        .as_ref()
        .expect("pool children")
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        children,
        vec!["sdc2"],
        "cache/dedup must not fold into data"
    );
    let caches: Vec<&str> = health.caches.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(caches, vec!["sdb1"], "cache is classified separately");
    let dedup: Vec<&str> = health.dedup.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(dedup, vec!["sdd1"], "dedup is classified separately");
}
