//! FR-ENC: create/unlock/lock command construction and key hygiene. The key
//! must never reach argv, and the transient keyfile must be gone afterwards.

mod common;

use common::{FakeHost, FakeRunner};
use naslos_agent::zfs::encryption::KeyMaterial;
use naslos_agent::zfs::ZfsClient;
use std::collections::HashMap;
use std::sync::Arc;

const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

fn client(host: &FakeHost, runner: Arc<FakeRunner>) -> ZfsClient {
    ZfsClient::new(runner, host.root.clone())
}

fn raw_options() -> HashMap<String, String> {
    HashMap::from([
        ("encryption".to_string(), "aes-256-gcm".to_string()),
        ("keyformat".to_string(), "raw".to_string()),
    ])
}

const PASSPHRASE: &[u8] = b"correct horse battery staple";

fn encrypted_status(keystatus: &str, mounted: &str) -> String {
    encrypted_status_with_format(keystatus, mounted, "raw")
}

fn encrypted_status_with_format(keystatus: &str, mounted: &str, format: &str) -> String {
    format!(
        "encryption\taes-256-gcm\nkeystatus\t{keystatus}\nencryptionroot\ttank/media\nkeyformat\t{format}\nmounted\t{mounted}\n"
    )
}

#[tokio::test]
async fn create_encrypted_dataset_never_puts_the_key_in_argv() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank/media': dataset does not exist\n",
        "",
        &encrypted_status("available", "yes"),
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let c = client(&host, runner);

    c.create_dataset_with_secret("tank/media", &raw_options(), Some(KeyMaterial::Raw(KEY)))
        .await
        .expect("create encrypted dataset");

    let all = calls.lock().unwrap();
    assert_eq!(all.len(), 3, "expected list, create, get; got {all:?}");
    assert_eq!(all[0], "/usr/local/sbin/zfs list -H -o name tank/media");
    assert!(all[1].contains("-o encryption=aes-256-gcm"));
    assert!(all[1].contains("-o keyformat=raw"));
    assert!(
        all[1].contains("-o keylocation=file:///run/naslos-keys/tank/media.key"),
        "{}",
        all[1]
    );
    assert!(all[1].ends_with("tank/media"), "{}", all[1]);
    assert_eq!(all[2], "/usr/local/sbin/zfs get -H -o property,value encryption,keystatus,encryptionroot,keyformat,mounted tank/media");

    let key_text = String::from_utf8_lossy(KEY);
    for args in argv.lock().unwrap().iter() {
        for arg in args {
            assert!(
                !arg.contains(key_text.as_ref()),
                "the key reached argv: {arg}"
            );
        }
    }
    assert!(
        !host.root.join("run/naslos-keys/tank/media.key").exists(),
        "the transient keyfile must be removed after create"
    );
}

#[tokio::test]
async fn encrypted_create_requires_a_32_byte_key_and_never_runs_zfs() {
    for key in [&KEY[..31], &[0u8; 33][..]] {
        let host = FakeHost::new();
        let runner = Arc::new(FakeRunner::new(&[]));
        let calls = runner.calls();
        let c = client(&host, runner);
        let err = c
            .create_dataset_with_secret("tank/media", &raw_options(), Some(KeyMaterial::Raw(key)))
            .await
            .expect_err("short/long key");
        assert!(err.to_string().contains("32 bytes"), "{err}");
        assert!(calls.lock().unwrap().is_empty(), "a command ran");
    }

    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    let err = c
        .create_dataset_with_secret("tank/media", &raw_options(), None)
        .await
        .expect_err("missing key");
    assert!(err.to_string().contains("needs its key material"), "{err}");
    assert!(calls.lock().unwrap().is_empty(), "a command ran");
}

fn passphrase_options() -> HashMap<String, String> {
    HashMap::from([
        ("encryption".to_string(), "aes-256-gcm".to_string()),
        ("keyformat".to_string(), "passphrase".to_string()),
    ])
}

#[tokio::test]
async fn passphrase_create_feeds_stdin_and_never_argv() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank/media': dataset does not exist\n",
        "",
        &encrypted_status_with_format("available", "yes", "passphrase"),
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let stdin = runner.stdin();
    let c = client(&host, runner);

    c.create_dataset_with_secret(
        "tank/media",
        &passphrase_options(),
        Some(KeyMaterial::Passphrase(PASSPHRASE)),
    )
    .await
    .expect("create passphrase dataset");

    let all = calls.lock().unwrap();
    assert_eq!(all.len(), 3, "expected list, create, get; got {all:?}");
    assert!(all[1].contains("-o keyformat=passphrase"), "{}", all[1]);
    assert!(
        all[1].contains("-o keylocation=prompt"),
        "a passphrase create must prompt on stdin: {}",
        all[1]
    );
    // A passphrase is never written to a keyfile.
    assert!(
        !host.root.join("run/naslos-keys/tank/media.key").exists(),
        "a passphrase must not be written to a keyfile"
    );
    let pass = String::from_utf8_lossy(PASSPHRASE);
    for args in argv.lock().unwrap().iter() {
        for arg in args {
            assert!(
                !arg.contains(pass.as_ref()),
                "the passphrase reached argv: {arg}"
            );
        }
    }
    let stdin_calls = stdin.lock().unwrap();
    assert_eq!(stdin_calls.len(), 1, "exactly the create reads stdin");
    let mut expected = PASSPHRASE.to_vec();
    expected.push(b'\n');
    assert_eq!(stdin_calls[0], expected);
}

#[tokio::test]
async fn passphrase_unlock_feeds_stdin_and_never_argv() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status_with_format("unavailable", "no", "passphrase"),
        "",
        &encrypted_status_with_format("available", "yes", "passphrase"),
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let stdin = runner.stdin();
    let c = client(&host, runner);

    let status = c
        .unlock_dataset("tank/media", KeyMaterial::Passphrase(PASSPHRASE))
        .await
        .expect("unlock");
    assert_eq!(status.keystatus, "available");

    let all = calls.lock().unwrap();
    assert_eq!(all[1], "/usr/local/sbin/zfs load-key -L prompt tank/media");
    let pass = String::from_utf8_lossy(PASSPHRASE);
    for args in argv.lock().unwrap().iter() {
        for arg in args {
            assert!(!arg.contains(pass.as_ref()), "the passphrase reached argv");
        }
    }
    assert_eq!(stdin.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_raw_key_cannot_unlock_a_passphrase_dataset() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status_with_format(
        "unavailable",
        "no",
        "passphrase",
    )]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .unlock_dataset("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect_err("format mismatch");
    assert!(err.to_string().contains("keyformat"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1, "no load-key must run");
}

#[tokio::test]
async fn a_short_passphrase_is_refused_before_any_zfs_call() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);
    let err = c
        .create_dataset_with_secret(
            "tank/media",
            &passphrase_options(),
            Some(KeyMaterial::Passphrase(b"short")),
        )
        .await
        .expect_err("too short");
    assert!(err.to_string().contains("at least"), "{err}");
    assert!(calls.lock().unwrap().is_empty(), "a command ran");
}

#[tokio::test]
async fn create_rolls_back_a_dataset_that_did_not_verify() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank/media': dataset does not exist\n",
        "",
        "encryption\toff\nkeystatus\tnone\nencryptionroot\t-\nmounted\tno\n",
        "tank/media\n", // rollback existence check
        "",             // zfs destroy
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .create_dataset_with_secret("tank/media", &raw_options(), Some(KeyMaterial::Raw(KEY)))
        .await
        .expect_err("verification must fail");
    assert!(err.to_string().contains("did not verify"), "{err}");

    let all = calls.lock().unwrap();
    assert_eq!(all[3], "/usr/local/sbin/zfs list -H -o name tank/media");
    assert_eq!(all[4], "/usr/local/sbin/zfs destroy tank/media");
    assert!(
        !host.root.join("run/naslos-keys/tank/media.key").exists(),
        "the keyfile must be removed on rollback"
    );
}

#[tokio::test]
async fn unlock_loads_the_key_from_the_private_file_and_removes_it() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status("unavailable", "no"),
        "",
        &encrypted_status("available", "yes"),
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let c = client(&host, runner);

    let status = c
        .unlock_dataset("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect("unlock");
    assert_eq!(status.keystatus, "available");

    let all = calls.lock().unwrap();
    assert_eq!(all.len(), 3, "expected get, load-key, get; got {all:?}");
    assert_eq!(
        all[1],
        "/usr/local/sbin/zfs load-key -L file:///run/naslos-keys/tank/media.key tank/media"
    );
    let key_text = String::from_utf8_lossy(KEY);
    for args in argv.lock().unwrap().iter() {
        for arg in args {
            assert!(!arg.contains(key_text.as_ref()), "the key reached argv");
        }
    }
    assert!(!host.root.join("run/naslos-keys/tank/media.key").exists());
}

#[tokio::test]
async fn unlock_is_idempotent() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status("available", "yes")]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let status = c
        .unlock_dataset("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect("already unlocked");
    assert_eq!(status.keystatus, "available");
    assert_eq!(calls.lock().unwrap().len(), 1, "no load-key must run");
}

#[tokio::test]
async fn lock_is_refused_while_mounted() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status("available", "yes")]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c.lock_dataset("tank/media").await.expect_err("mounted");
    assert!(err.to_string().contains("mounted"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1, "no unload-key must run");
}

#[tokio::test]
async fn lock_refuses_a_mounted_child() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status("available", "no"),
        "tank/media\tno\ntank/media/child\tyes\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .lock_dataset("tank/media")
        .await
        .expect_err("mounted child");
    assert!(err.to_string().contains("mounted child"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 2, "no unload-key must run");
}

#[tokio::test]
async fn lock_unloads_the_key_and_removes_the_keyfile() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status("available", "no"),
        "tank/media\tno\n",
        "",
        &encrypted_status("unavailable", "no"),
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let status = c.lock_dataset("tank/media").await.expect("lock");
    assert_eq!(status.keystatus, "unavailable");

    let all = calls.lock().unwrap();
    assert_eq!(
        all.len(),
        4,
        "expected get, get -r, unload-key, get; got {all:?}"
    );
    assert_eq!(
        all[1],
        "/usr/local/sbin/zfs get -H -o name,value -r mounted tank/media"
    );
    assert_eq!(all[2], "/usr/local/sbin/zfs unload-key tank/media");
}

#[tokio::test]
async fn lock_is_idempotent() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status("unavailable", "no")]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let status = c.lock_dataset("tank/media").await.expect("already locked");
    assert_eq!(status.keystatus, "unavailable");
    assert_eq!(calls.lock().unwrap().len(), 1, "no unload-key must run");
}

#[tokio::test]
async fn change_key_to_passphrase_feeds_stdin_and_never_argv() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status_with_format("available", "no", "raw"),
        "",
        &encrypted_status_with_format("available", "no", "passphrase"),
    ]));
    let calls = runner.calls();
    let argv = runner.argv();
    let stdin = runner.stdin();
    let c = client(&host, runner);

    let status = c
        .change_key("tank/media", KeyMaterial::Passphrase(PASSPHRASE))
        .await
        .expect("rotate to passphrase");
    assert_eq!(status.key_format, "passphrase");

    let all = calls.lock().unwrap();
    assert_eq!(
        all[1],
        "/usr/local/sbin/zfs change-key -o keyformat=passphrase -o keylocation=prompt tank/media"
    );
    let pass = String::from_utf8_lossy(PASSPHRASE);
    for args in argv.lock().unwrap().iter() {
        for arg in args {
            assert!(!arg.contains(pass.as_ref()), "the passphrase reached argv");
        }
    }
    let stdin_calls = stdin.lock().unwrap();
    assert_eq!(
        stdin_calls.len(),
        1,
        "change-key reads the passphrase on stdin"
    );
    let mut expected = PASSPHRASE.to_vec();
    expected.push(b'\n');
    assert_eq!(stdin_calls[0], expected);
}

#[tokio::test]
async fn change_key_to_raw_uses_a_tmpfs_keyfile_and_removes_it() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        &encrypted_status_with_format("available", "no", "passphrase"),
        "",
        &encrypted_status_with_format("available", "no", "raw"),
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let status = c
        .change_key("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect("rotate to raw");
    assert_eq!(status.key_format, "raw");

    let all = calls.lock().unwrap();
    assert!(all[1].contains("change-key"), "{}", all[1]);
    assert!(all[1].contains("keyformat=raw"), "{}", all[1]);
    assert!(
        all[1].contains("keylocation=file:///run/naslos-keys/tank/media.key"),
        "{}",
        all[1]
    );
    assert!(
        !host.root.join("run/naslos-keys/tank/media.key").exists(),
        "the transient keyfile must be removed"
    );
}

#[tokio::test]
async fn change_key_refuses_a_locked_dataset() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status_with_format(
        "unavailable",
        "no",
        "raw",
    )]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .change_key("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect_err("locked");
    assert!(err.to_string().contains("unlock it before"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1, "no change-key must run");
}

#[tokio::test]
async fn change_key_refuses_a_child_that_inherits_the_root_key() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[&encrypted_status_with_format(
        "available",
        "no",
        "raw",
    )
    .replace("encryptionroot\ttank/media", "encryptionroot\ttank")]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let err = c
        .change_key("tank/media", KeyMaterial::Raw(KEY))
        .await
        .expect_err("inherited");
    assert!(
        err.to_string().contains("rotate the encryption root"),
        "{err}"
    );
    assert_eq!(calls.lock().unwrap().len(), 1, "no change-key must run");
}
