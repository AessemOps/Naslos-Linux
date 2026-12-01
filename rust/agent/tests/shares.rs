//! Port of the Go agent's shares tests: folder confinement (incl. symlink
//! escape, PF-L5) and secret-file permissions (CR-15).

mod common;

use naslos_agent::shares::folders::{validate_folder_name, DATASETS_BASE};
use naslos_agent::shares::{Config, SharesClient};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn client(root: &tempfile::TempDir) -> SharesClient {
    SharesClient::new(root.path())
}

#[test]
fn clean_folder_path_cases() {
    let root = tempfile::tempdir().unwrap();
    let c = client(&root);

    let cases: Vec<(&str, Option<&str>)> = vec![
        ("/var/mnt/test", Some("/var/mnt/test")),
        ("/var/mnt/test/media", Some("/var/mnt/test/media")),
        ("/var/mnt/test/media/", Some("/var/mnt/test/media")),
        ("/var/mnt/test/./media", Some("/var/mnt/test/media")),
        ("  /var/mnt/test  ", Some("/var/mnt/test")),
        ("", None),
        ("var/mnt/test", None),
        ("../var/mnt", None),
        ("/var/mnt", Some("/var/mnt")),
        ("/var/mnt/test/../../etc", None),
        ("/var/mnt/test/../..", None),
        ("/etc", None),
        ("/var/lib/naslos/shares", None),
        ("relative/path", None),
        ("/var/mnt-other/test", None),
    ];

    for (input, want) in cases {
        match c.clean_folder_path(input) {
            Ok(got) => {
                let want = want
                    .unwrap_or_else(|| panic!("CleanFolderPath({input:?}) succeeded, want error"));
                assert_eq!(got, want, "CleanFolderPath({input:?})");
            }
            Err(_) => assert!(
                want.is_none(),
                "CleanFolderPath({input:?}) errored, want {want:?}"
            ),
        }
    }
}

#[test]
fn clean_folder_path_rejects_symlink_escape() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("var/mnt");
    std::fs::create_dir_all(&base).unwrap();
    let outside = root.path().join("etc");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();
    std::fs::create_dir_all(base.join("real")).unwrap();
    std::os::unix::fs::symlink(base.join("real"), base.join("alias")).unwrap();

    let c = client(&root);
    assert!(
        c.clean_folder_path("/var/mnt/escape").is_err(),
        "CleanFolderPath followed a symlink out of the datasets base"
    );
    assert_eq!(
        c.clean_folder_path("/var/mnt/alias").unwrap(),
        "/var/mnt/alias"
    );
}

#[test]
fn validate_folder_name_cases() {
    for name in [
        "media",
        "My Photos",
        "backup-2026",
        "a",
        "_hidden",
        "dossier",
    ] {
        assert!(
            validate_folder_name(name).is_ok(),
            "ValidateFolderName({name:?})"
        );
    }

    let long = "x".repeat(256);
    let invalid: Vec<&str> = vec![
        "",
        "   ",
        " leading",
        "trailing ",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a\0b",
        "two\nlines",
        ".zfs",
        &long,
    ];
    for name in invalid {
        assert!(
            validate_folder_name(name).is_err(),
            "ValidateFolderName({name:?})"
        );
    }
}

#[test]
fn folder_operations() {
    let root = tempfile::tempdir().unwrap();
    let dataset = root.path().join("var/mnt/test");
    std::fs::create_dir_all(&dataset).unwrap();
    std::fs::create_dir_all(dataset.join(".zfs")).unwrap();

    let c = client(&root);

    assert!(
        c.list_folders("/var/mnt/test").unwrap().is_empty(),
        ".zfs must be hidden"
    );

    let created = c.create_folder("/var/mnt/test", "media").unwrap();
    assert_eq!(created, "/var/mnt/test/media");
    assert!(dataset.join("media").is_dir());

    let folders = c.list_folders("/var/mnt/test").unwrap();
    assert_eq!(folders, vec!["media".to_string()]);

    assert!(
        c.create_folder("/var/mnt/test", "media").is_err(),
        "CreateFolder over an existing folder must error"
    );
    assert!(
        c.create_folder("/var/mnt/test/missing", "nested").is_err(),
        "CreateFolder under a missing parent must error"
    );

    c.delete_folder("/var/mnt/test/media").unwrap();
    assert!(!dataset.join("media").exists());

    std::fs::create_dir_all(dataset.join("keep")).unwrap();
    std::fs::write(dataset.join("keep/file.txt"), b"data").unwrap();
    assert!(
        c.delete_folder("/var/mnt/test/keep").is_err(),
        "DeleteFolder(non-empty) must error"
    );
    assert!(
        c.delete_folder(DATASETS_BASE).is_err(),
        "DeleteFolder(datasets root) must error"
    );
}

#[test]
fn apply_restricts_secret_mirrors() {
    let root = tempfile::tempdir().unwrap();
    let c = client(&root);
    let cfg = Config {
        samba_conf: "[global]\n   workgroup = NASLOS\n".into(),
        ganesha_conf: "EXPORT {\n    Path = /var/mnt/test;\n}\n".into(),
        samba_users:
            "alice:0:NO_PASSWORD:8846F7EAEE8FB117AD06BDD830B7586C:[U          ]:LCT-00000000:\n"
                .into(),
        nss_passwd: "alice:x:10001:10000::/home/alice:/bin/bash\n".into(),
        nss_group: "users:x:10000:\n".into(),
        nss_shadow: "alice:$6$hash:19000:0:99999:7:::\n".into(),
        revision: "7".into(),
        share_count: 0,
    };
    c.apply(&cfg).expect("Apply");

    let checks = [
        ("/var/lib/naslos/shares/smbusers", 0o600u32),
        ("/var/lib/naslos/shares/extrausers/shadow", 0o600),
        ("/var/lib/naslos/shares/extrausers/passwd", 0o644),
        ("/var/lib/naslos/shares/extrausers/group", 0o644),
    ];
    for (in_host, mode) in checks {
        let path: PathBuf = root.path().join(in_host.trim_start_matches('/'));
        let meta = std::fs::metadata(&path).unwrap_or_else(|e| panic!("stat {in_host}: {e}"));
        assert_eq!(meta.permissions().mode() & 0o777, mode, "{in_host} mode");
    }

    // A content-identical Apply must still fix a changed mode (0644 -> 0600).
    let shadow = root.path().join("var/lib/naslos/shares/extrausers/shadow");
    std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o644)).unwrap();
    c.apply(&cfg).expect("second Apply");
    let meta = std::fs::metadata(&shadow).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

/// The live ACL read must report `aclSupported: true` on an OpenZFS 2.4
/// dataset, whose `zfs get` reports `acltype=posix` (the `posixacl` input
/// alias is never a reported value). Regression for FR-ACL-03.
#[tokio::test]
async fn read_acl_accepts_the_reported_posix_acltype() {
    use naslos_agent::shares::acl::AclType;
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    // The real ACL-tool runner is in the agent image, so the fake only needs to
    // return the getfacl text.
    let acl_runner = Arc::new(common::FakeRunner::new(&[
        "# file: /var/mnt/tank/media\n# owner: 10001\n# group: 10000\nuser::rwx\ngroup::rwx\nmask::rwx\nother::---\n",
    ]));
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\n",   // zfs list
        "acltype\tposix\nxattr\tsa\n", // zfs get (real OpenZFS 2.4 output)
    ]));
    let c = SharesClient::new(root.path())
        .with_runner(zfs_runner.clone())
        .with_acl_runner(acl_runner.clone());

    let view = c.read_acl("/var/mnt/tank/media").await.expect("ACL read");
    assert_eq!(view.acltype, "posix");
    assert_eq!(view.xattr, "sa");
    assert!(
        view.acl_supported,
        "posix must be supported: {}",
        view.acl_support_error
    );
    assert!(
        view.acl_support_error.is_empty(),
        "{}",
        view.acl_support_error
    );
    assert_eq!(AclType::parse(&view.acltype).unwrap(), AclType::Posix);

    // Each command still ran exactly once, through the right runner.
    assert_eq!(acl_runner.calls().lock().unwrap().len(), 1);
    let zfs_calls = zfs_runner.calls().lock().unwrap().clone();
    assert_eq!(zfs_calls.len(), 2, "{zfs_calls:?}");
    assert!(zfs_calls[0].contains("zfs list"), "{zfs_calls:?}");
    assert!(
        zfs_calls[1].contains("zfs get -H -o property,value acltype,xattr tank"),
        "{zfs_calls:?}"
    );
}

/// A write must be refused on an NFSv4 dataset with a message the operator can
/// act on, and must never run `setfacl`.
#[tokio::test]
async fn write_acl_refuses_an_nfsv4_dataset_before_running_setfacl() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    let acl_runner = Arc::new(common::FakeRunner::new(&[]));
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\n",   // zfs list
        "acltype\tnfsv4\nxattr\tsa\n", // zfs get
    ]));
    let c = SharesClient::new(root.path())
        .with_runner(zfs_runner)
        .with_acl_runner(acl_runner.clone());

    let err = c
        .write_acl("/var/mnt/tank/media", &[], None, false)
        .await
        .expect_err("nfsv4 is refused");
    assert!(err.contains("acltype is \"nfsv4\""), "{err}");
    assert!(err.contains("set acltype=posix"), "{err}");
    assert!(
        acl_runner.calls().lock().unwrap().is_empty(),
        "setfacl must not run"
    );
}

/// `getfacl` appends a `#effective:` comment to an entry whose own bits are
/// wider than the mask, and `-E` suppresses it. Both shapes must parse to the
/// same entry set, and the read must ask for `-E` so a masked tree (the normal
/// state under a read-only default ACL) is readable at all. Regression for the
/// FR-ACL-03 masked-file defect.
#[tokio::test]
async fn read_acl_tolerates_the_effective_comment_and_requests_no_effective() {
    use std::sync::Arc;

    // The exact shape a file created under a read-only default ACL prints: the
    // group entries are wider than the mask.
    let with_comments = "\
# file: /var/mnt/tank/media/note.txt
# owner: 10001
# group: 10000
user::rw-
group::r-x\t#effective:r--
group:23585:r-x\t#effective:r--
mask::r--
other::---
";
    // The same file with `-E`: no comments, identical permissions.
    let without_comments = "\
# file: /var/mnt/tank/media/note.txt
# owner: 10001
# group: 10000
user::rw-
group::r-x
group:23585:r-x
mask::r--
other::---
";

    for (label, text) in [
        ("with #effective", with_comments),
        ("with -E", without_comments),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
        std::fs::write(root.path().join("var/mnt/tank/media/note.txt"), b"x").unwrap();
        let acl_runner = Arc::new(common::FakeRunner::new(&[text]));
        let zfs_runner = Arc::new(common::FakeRunner::new(&[
            "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n",
            "acltype\tposix\nxattr\tsa\n",
        ]));
        let c = SharesClient::new(root.path())
            .with_runner(zfs_runner)
            .with_acl_runner(acl_runner.clone());

        let view = c
            .read_acl("/var/mnt/tank/media/note.txt")
            .await
            .unwrap_or_else(|e| panic!("{label}: masked file must parse: {e}"));
        assert!(view.acl_supported, "{label}: {}", view.acl_support_error);
        assert_eq!(view.access.len(), 5, "{label}");
        // The mask stays the effective truth; the wider group bits are kept.
        let mask = view
            .access
            .iter()
            .find(|e| e.tag == "mask")
            .unwrap_or_else(|| panic!("{label}: mask entry"));
        assert!(mask.read && !mask.write && !mask.execute, "{label}");
        let group = view
            .access
            .iter()
            .find(|e| e.tag == "group" && e.id == Some(23585))
            .unwrap_or_else(|| panic!("{label}: named group"));
        assert!(group.read && !group.write && group.execute, "{label}");

        let calls = acl_runner.calls().lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "{label}: {calls:?}");
        assert!(
            calls[0].contains("getfacl -p -n -E --absolute-names"),
            "{label}: the read must suppress effective comments: {calls:?}"
        );
    }
}

/// A default (inheritable) block can carry the same `#effective:` comments;
/// they must be tolerated there too and not leak into the parsed label.
#[test]
fn parse_getfacl_tolerates_effective_comments_on_default_entries() {
    use naslos_agent::shares::acl::parse_getfacl;

    let output = "\
# file: /var/mnt/tank/media
# owner: 10001
# group: 10000
user::rwx
group::r-x\t#effective:r--
mask::r--
other::---
default:user::rwx
default:group::r-x\t#effective:r--
default:group:23585:r-x\t#effective:r--
default:mask::r--
default:other::---
";
    let view = parse_getfacl(output).expect("default block with effective comments");
    let default = view.default.as_ref().expect("default entries");
    assert_eq!(default.len(), 5);
    assert_eq!(default[1].label(), "group::r-x");
    assert_eq!(default[2].label(), "group:23585:r-x");
    assert!(default.iter().all(|e| !e.label().contains('#')));
}

/// The `setfacl` argv is unchanged by this fix: the write still uses the short
/// `--set` form with the exact entries, and never grows a `-E` (a getfacl
/// option) or a shell string.
#[test]
fn setfacl_argv_is_unchanged_by_the_effective_fix() {
    use naslos_agent::shares::acl::{access_setfacl_args, default_setfacl_args, AclEntry};

    let access = vec![
        AclEntry {
            tag: "user".into(),
            id: None,
            read: true,
            write: true,
            execute: true,
        },
        AclEntry {
            tag: "group".into(),
            id: Some(23585),
            read: true,
            write: true,
            execute: true,
        },
    ];
    assert_eq!(
        access_setfacl_args(&access, "/var/mnt/tank/media", false),
        vec!["--set", "u::rwx,g:23585:rwx", "--", "/var/mnt/tank/media"]
    );
    assert_eq!(
        access_setfacl_args(&access, "/var/mnt/tank/media", true),
        vec![
            "-R",
            "-P",
            "--set",
            "u::rwx,g:23585:rwx",
            "--",
            "/var/mnt/tank/media"
        ]
    );
    assert_eq!(
        default_setfacl_args(&access, "/var/mnt/tank/media", true),
        vec![
            "-R",
            "-P",
            "--default",
            "--set",
            "u::rwx,g:23585:rwx",
            "--",
            "/var/mnt/tank/media"
        ]
    );
    for argv in [
        access_setfacl_args(&access, "/var/mnt/tank/media", false),
        default_setfacl_args(&access, "/var/mnt/tank/media", false),
    ] {
        assert!(!argv.iter().any(|a| a == "-E"), "{argv:?}");
    }
}

/// The per-dataset ACL type read is read-only and reports every descendant a
/// recursive migration would touch (FR-ACL-08).
#[tokio::test]
async fn read_dataset_acltype_reports_the_type_and_descendants() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media/photos")).unwrap();
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n", // zfs list (mountpoints)
        "acltype\tposix\nxattr\tsa\n",                                    // zfs get
        "tank/media\ntank/media/photos\ntank/media/photos/2026\n",        // zfs list -r
    ]));
    let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

    let view = c
        .read_dataset_acltype("/var/mnt/tank/media")
        .await
        .expect("ACL type read");
    assert_eq!(view.dataset, "tank/media");
    assert_eq!(view.acltype, "posix");
    assert_eq!(view.xattr, "sa");
    assert_eq!(
        view.descendants,
        vec!["tank/media/photos", "tank/media/photos/2026"]
    );
    assert_eq!(
        view.supported_targets,
        vec!["posix".to_string(), "off".to_string()],
        "nfsv4 must not be offered while FR-ACL-07 is open"
    );

    // A read must never mutate the property.
    let calls = zfs_runner.calls().lock().unwrap().clone();
    assert!(
        !calls.iter().any(|call| call.contains(" set ")),
        "read must not set a property: {calls:?}"
    );
}

/// A migration takes the rollback snapshot first, then sets `acltype` with
/// argv-only `zfs set`, and reports how to roll back (FR-ACL-08).
#[tokio::test]
async fn migrate_dataset_acltype_snapshots_then_sets_the_property() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n", // zfs list (dataset_for_path)
        "acltype\tposix\nxattr\tsa\n",                                    // zfs get (before)
        "",                                                               // zfs snapshot
        "",                                                               // zfs set
        "acltype\toff\nxattr\tsa\n",                                      // zfs get (after)
    ]));
    let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

    let result = c
        .migrate_dataset_acltype("/var/mnt/tank/media", "off", false, "pre-acltype")
        .await
        .expect("migration");
    assert_eq!(result.previous_acltype, "posix");
    assert_eq!(result.acltype, "off");
    assert_eq!(result.snapshot, "tank/media@pre-acltype");
    assert!(result.rollback.contains("zfs set acltype=posix tank/media"));

    let calls = zfs_runner.calls().lock().unwrap().clone();
    let snapshot = calls
        .iter()
        .find(|c| c.contains("zfs snapshot"))
        .expect("snapshot taken");
    // Non-recursive migrations must not widen the snapshot scope.
    assert!(
        snapshot.contains("zfs snapshot tank/media@pre-acltype"),
        "a non-recursive migration must snapshot only the dataset: {snapshot}"
    );
    assert!(!snapshot.contains("-r"), "{snapshot}");
    let snapshot_at = calls
        .iter()
        .position(|c| c.contains("zfs snapshot"))
        .expect("snapshot taken");
    let set_at = calls
        .iter()
        .position(|c| c.contains("zfs set acltype=off tank/media"))
        .expect("set applied");
    assert!(
        snapshot_at < set_at,
        "the rollback snapshot must be taken before the change: {calls:?}"
    );
    // `zfs rollback -r` destroys newer snapshots on the named dataset; it is the
    // correct recovery command and does not imply tree recursion.
    assert!(
        result
            .rollback
            .contains("zfs rollback -r tank/media@pre-acltype"),
        "a non-recursive rollback restores the one dataset: {}",
        result.rollback
    );
}

/// A recursive migration snapshots and sets the whole tree (`-r`), and its
/// rollback matches that scope.
#[tokio::test]
async fn migrate_dataset_acltype_recursive_uses_the_recursive_scope() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n",
        "acltype\tposix\nxattr\tsa\n", // zfs get (before)
        "",                            // zfs snapshot -r
        // zfs list -t snapshot -r: the captured set is read back from here.
        "tank/media@pre-acltype\ntank/media/photos@pre-acltype\ntank/media/photos/2026@pre-acltype\ntank/media/other@later\n",
        "",                            // zfs set -r
        "acltype\toff\nxattr\tsa\n",   // zfs get (after)
    ]));
    let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

    let result = c
        .migrate_dataset_acltype("/var/mnt/tank/media", "off", true, "pre-acltype")
        .await
        .expect("migration");
    assert!(result.recursive);

    let calls = zfs_runner.calls().lock().unwrap().clone();
    let snapshot = calls
        .iter()
        .find(|c| c.contains("zfs snapshot"))
        .expect("snapshot taken");
    assert!(
        snapshot.contains("zfs snapshot -r tank/media@pre-acltype"),
        "a recursive migration must snapshot the tree: {snapshot}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains("zfs set -r acltype=off tank/media")),
        "{calls:?}"
    );
    // A recursive rollback restores each snapshotted dataset individually, and
    // the response names them (rollback does not recurse by itself). The set is
    // derived from the snapshot listing, so `tank/media/other` — which carries a
    // different snapshot — is not included.
    assert_eq!(
        result.descendants,
        vec!["tank/media/photos", "tank/media/photos/2026"]
    );
    assert!(
        result
            .rollback
            .contains("zfs rollback -r tank/media@pre-acltype"),
        "{}",
        result.rollback
    );
    assert!(
        result
            .rollback
            .contains("zfs rollback -r tank/media/photos@pre-acltype"),
        "{}",
        result.rollback
    );
    assert!(
        result
            .rollback
            .contains("zfs rollback -r tank/media/photos/2026@pre-acltype"),
        "{}",
        result.rollback
    );
}

/// The migration refuses `nfsv4` and an unchanged type, and never calls
/// `zfs set` for a refused request (FR-ACL-07/08).
#[tokio::test]
async fn migrate_dataset_acltype_refuses_nfsv4_and_a_no_op() {
    use std::sync::Arc;

    for (target, want) in [
        ("nfsv4", "not offered"),
        ("posix", "already uses acltype=posix"),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
        let zfs_runner = Arc::new(common::FakeRunner::new(&[
            "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n",
            "acltype\tposix\nxattr\tsa\n",
        ]));
        let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

        let err = c
            .migrate_dataset_acltype("/var/mnt/tank/media", target, false, "")
            .await
            .expect_err(target);
        assert!(err.contains(want), "{target}: {err}");
        assert!(
            !zfs_runner
                .calls()
                .lock()
                .unwrap()
                .iter()
                .any(|call| call.contains("zfs set")),
            "{target}: a refused migration must not set a property"
        );
    }
}

/// A recursive migration aborts before `zfs set -r` when the snapshotted set
/// cannot be enumerated, rather than emitting a base-only rollback (FR-ACL-08).
#[tokio::test]
async fn migrate_dataset_acltype_aborts_when_the_snapshot_set_is_unknown() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n",
        "acltype\tposix\nxattr\tsa\n", // zfs get (before)
        "",                            // zfs snapshot -r
        "ERR:list failed",             // zfs list -t snapshot -r
        "",                            // zfs destroy (cleanup)
    ]));
    let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

    let err = c
        .migrate_dataset_acltype("/var/mnt/tank/media", "off", true, "pre-acltype")
        .await
        .expect_err("must abort");
    assert!(err.contains("rollback set"), "{err}");
    let calls = zfs_runner.calls().lock().unwrap().clone();
    assert!(
        !calls.iter().any(|call| call.contains("zfs set -r acltype")),
        "the migration must not re-type the tree without a known rollback set"
    );
    // The tree-wide snapshot is removed because no type was applied.
    assert!(
        calls
            .iter()
            .any(|call| call.contains("zfs destroy -r tank/media@pre-acltype")),
        "the leftover snapshot must be destroyed: {calls:?}"
    );
    assert!(err.contains("was removed"), "{err}");
}

/// A failed `zfs set` keeps the rollback snapshot (a partial change may have
/// landed) and names it, rather than orphaning or destroying it (FR-ACL-08).
#[tokio::test]
async fn migrate_dataset_acltype_keeps_the_snapshot_on_a_set_failure() {
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("var/mnt/tank/media")).unwrap();
    let zfs_runner = Arc::new(common::FakeRunner::new(&[
        "tank\t/var/mnt/tank\ton\ntank/media\t/var/mnt/tank/media\ton\n",
        "acltype\tposix\nxattr\tsa\n", // zfs get (before)
        "",                            // zfs snapshot
        "ERR:set failed",              // zfs set
    ]));
    let c = SharesClient::new(root.path()).with_runner(zfs_runner.clone());

    let err = c
        .migrate_dataset_acltype("/var/mnt/tank/media", "off", false, "pre-acltype")
        .await
        .expect_err("must fail");
    assert!(err.contains("setting acltype on tank/media"), "{err}");
    assert!(err.contains("was kept for recovery"), "{err}");
    assert!(
        err.contains("tank/media@pre-acltype"),
        "the kept snapshot must be named: {err}"
    );
    let calls = zfs_runner.calls().lock().unwrap().clone();
    assert!(
        !calls.iter().any(|c| c.contains("zfs destroy")),
        "a partial set must not destroy the rollback snapshot: {calls:?}"
    );
}
