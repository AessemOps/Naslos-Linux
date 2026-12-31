//! Worker-process entry point tests (FR-FILE-02).
//!
//! The broker spawns itself with `--files-worker` and sends an identity init
//! line over stdin. As a non-root process the capability-bounding-set drop
//! must fail closed (no user path is touched); as root it must drop and report
//! ready only after `/proc/self/status` matches.

use std::io::Write;
use std::process::{Command, Stdio};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_naslos-files")
}

#[test]
fn worker_entry_never_requires_the_broker_token() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(binary())
        .arg("--files-worker")
        .env_remove("FILES_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    // The drop sequence runs before any path operation; in a non-root test
    // environment PR_CAPBSET_DROP fails closed, while a root container drops
    // successfully.
    let init = format!(
        "{{\"uid\":{uid},\"gid\":{gid},\"groups\":[{gid}],\"datasets_root\":{}}}\n",
        serde_json::to_string(dir.path().to_str().unwrap()).unwrap()
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(init.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap_or("{}"))
        .unwrap_or_else(|_| panic!("worker must answer with JSON, got {stdout:?}"));
    if uid == 0 {
        assert!(
            first["ok"].as_bool().unwrap_or(false),
            "a root worker must complete the identity drop: {first}"
        );
    } else {
        assert!(
            !first["ok"].as_bool().unwrap_or(true),
            "a non-root worker must fail closed on CAP_SETPCAP: {first}"
        );
    }
    let all = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        !all.contains("FILES_TOKEN"),
        "worker mode must not read broker auth config: {all}"
    );
}
