//! Permission parity fixtures for the web file broker (FR-FILE-03/10).
//!
//! New files/directories are created with the Samba-compatible mode (0660 /
//! 0770) and the worker umask 0007, so the kernel applies setgid, default
//! POSIX ACLs and quota accounting exactly as SMB/NFS does. These tests run in
//! their own process so mutating the process umask cannot race other tests.

use naslos_files::fsops;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn have_setfacl() -> bool {
    Command::new("setfacl")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn new_file_and_directory_inherit_owner_group_mode_and_default_acl() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tank");
    let dsroot = root.as_path();
    let dataset = "data";
    let ds = root.join(dataset);
    std::fs::create_dir_all(&ds).unwrap();

    // The production worker applies umask 0007 after dropping privileges; the
    // explicit mode requests Samba's 0660/0770.
    unsafe {
        libc::umask(0o007);
    }

    let acl = have_setfacl();
    if acl {
        let shared = ds.join("shared");
        std::fs::create_dir(&shared).unwrap();
        let status = Command::new("setfacl")
            .arg("-d")
            .arg("-m")
            .arg("u::rw-,u:12345:r--,g::rw-,m::rw-,o::---")
            .arg(&shared)
            .status()
            .unwrap();
        assert!(status.success(), "setfacl default ACL failed");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o2770)).unwrap();
    }

    // New directory.
    fsops::mkdir(dsroot, dataset, "", "newdir").unwrap();
    let md = std::fs::metadata(ds.join("newdir")).unwrap();
    assert_eq!(md.mode() & 0o7777, 0o770, "directory mode 0770");
    assert_eq!(md.uid(), unsafe { libc::geteuid() });
    assert_eq!(md.gid(), unsafe { libc::getegid() });

    // New file through the upload part path (the actual browser write path).
    let part = ".naslos-upload-permtest.part";
    fsops::upload_create(dsroot, dataset, "", part).unwrap();
    let part_path = ds.join(part);
    let md = std::fs::metadata(&part_path).unwrap();
    assert_eq!(md.mode() & 0o777, 0o660, "new file mode 0660");
    assert_eq!(md.uid(), unsafe { libc::geteuid() });
    assert_eq!(md.gid(), unsafe { libc::getegid() });
    assert!(part_path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with('.'));
    fsops::upload_write(dsroot, dataset, "", part, 0, b"x").unwrap();
    fsops::upload_commit(dsroot, dataset, "", "perm.txt", part, false).unwrap();

    if acl {
        let shared = ds.join("shared");
        // Setgid + default ACL on an existing directory: a new file under it
        // must inherit the default ACL entries and keep the group.
        fsops::upload_create(dsroot, dataset, "shared", part).unwrap();
        let inherited = shared.join(part);
        let out = Command::new("getfacl")
            .arg("-n")
            .arg("--absolute-names")
            .arg(&inherited)
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("user:12345:r--"),
            "default ACL entry not inherited: {text}"
        );
        assert!(text.contains("mask::rw-"), "ACL mask: {text}");
        assert!(text.contains("group::rw-"), "group entry: {text}");
        let md = std::fs::metadata(&inherited).unwrap();
        assert_eq!(md.mode() & 0o777, 0o660, "ACL mask preserves 0660: {text}");
    }
}

#[test]
fn permission_denied_blocks_write_and_read_without_bypassing_posix() {
    if unsafe { libc::geteuid() } == 0 {
        // root ignores DAC bits; the production worker is never uid 0.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tank");
    let ds = root.join("data");
    std::fs::create_dir_all(&ds).unwrap();
    let dsroot = root.as_path();

    let locked = ds.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

    // Cannot create in an unwritable directory.
    let err = fsops::mkdir(dsroot, "data", "locked", "child").unwrap_err();
    assert_eq!(err.status, 403, "{err:?}");

    // Cannot read a file with mode 000, but it is still listed.
    let secret = ds.join("secret.txt");
    std::fs::write(&secret, b"hidden").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    let err = fsops::open_download(dsroot, "data", "secret.txt", 0, 3).unwrap_err();
    assert_eq!(err.status, 403, "{err:?}");
    let listing = fsops::list(dsroot, "data", "", 0, 100).unwrap();
    assert!(listing.entries.iter().any(|e| e.name == "secret.txt"));

    // Restore write permission for cleanup.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
}
