//! Test double for the host runner: records command lines and replays canned
//! responses, plus a fake `/host` tree with real-looking devices.
//!
//! Shared by several test binaries; a binary that only needs the fake host
//! (not `FakeRunner`) must not trip `dead_code`.
#![allow(dead_code)]

use async_trait::async_trait;
use naslos_agent::zfs::runner::{RunError, Runner};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

enum Response {
    Ok(String),
    Err(String),
}

pub struct FakeRunner {
    calls: Arc<Mutex<Vec<String>>>,
    raw_argv: Arc<Mutex<Vec<Vec<String>>>>,
    stdin: Arc<Mutex<Vec<Vec<u8>>>>,
    responses: Mutex<Vec<Response>>,
    idx: AtomicUsize,
}

impl FakeRunner {
    pub fn new(responses: &[&str]) -> Self {
        let responses = responses
            .iter()
            .map(|r| match r.strip_prefix("ERR:") {
                Some(msg) => Response::Err(msg.to_string()),
                None => Response::Ok(r.to_string()),
            })
            .collect();
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            raw_argv: Arc::new(Mutex::new(Vec::new())),
            stdin: Arc::new(Mutex::new(Vec::new())),
            responses: Mutex::new(responses),
            idx: AtomicUsize::new(0),
        }
    }

    /// A shared handle to the recorded command lines.
    #[allow(dead_code)]
    pub fn calls(&self) -> Arc<Mutex<Vec<String>>> {
        self.calls.clone()
    }

    /// The recorded argv, one `Vec` per invocation. Asserting on this (rather
    /// than a joined string) is what catches a value that was concatenated
    /// into one argument instead of passed as a separate one.
    #[allow(dead_code)]
    pub fn argv(&self) -> Arc<Mutex<Vec<Vec<String>>>> {
        self.raw_argv.clone()
    }

    /// The stdin bytes fed to each `run_with_stdin` call, in order.
    #[allow(dead_code)]
    pub fn stdin(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
        self.stdin.clone()
    }

    fn respond(&self) -> Result<String, RunError> {
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        let guard = self.responses.lock().unwrap();
        match guard.get(i) {
            Some(Response::Ok(out)) => Ok(out.clone()),
            Some(Response::Err(msg)) => Err(RunError {
                output: msg.clone(),
                message: "exit status 1".to_string(),
            }),
            None => Ok(String::new()),
        }
    }
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError> {
        let mut line = bin.to_string();
        for a in args {
            line.push(' ');
            line.push_str(a);
        }
        self.calls.lock().unwrap().push(line);
        self.raw_argv.lock().unwrap().push(args.to_vec());
        self.respond()
    }

    async fn run_with_stdin(
        &self,
        bin: &str,
        args: &[String],
        stdin: &[u8],
    ) -> Result<String, RunError> {
        let mut line = bin.to_string();
        for a in args {
            line.push(' ');
            line.push_str(a);
        }
        self.calls.lock().unwrap().push(line);
        self.raw_argv.lock().unwrap().push(args.to_vec());
        self.stdin.lock().unwrap().push(stdin.to_vec());
        self.respond()
    }
}

/// A fake `/host` tree containing `/dev/{sdb,sdc,sdd,sde}` and the partition
/// nodes `sdb1`/`sdc2` that a real ZFS member uses.
pub struct FakeHost {
    _dir: tempfile::TempDir,
    pub root: std::path::PathBuf,
}

impl FakeHost {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("dev")).unwrap();
        // Empty host mount table: a test that needs a mounted disk writes its
        // own lines, and every other test is hermetic (the guard does not fall
        // back to the test runner's /proc/mounts).
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(root.join("proc/mounts"), b"").unwrap();
        for name in ["sdb", "sdc", "sdd", "sde", "sdb1", "sdb2", "sdc2"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        // sysfs block layout: partitions live under the whole disk's entry.
        for (disk, partition) in [("sdb", "sdb1"), ("sdb", "sdb2"), ("sdc", "sdc2")] {
            std::fs::create_dir_all(root.join("sys/class/block").join(disk)).unwrap();
            std::fs::create_dir_all(root.join("sys/class/block").join(disk).join(partition))
                .unwrap();
            // The kernel's class directory also lists each partition as its
            // own entry, a symlink to the nested node; holder lookups use it.
            std::os::unix::fs::symlink(
                format!("{disk}/{partition}"),
                root.join("sys/class/block").join(partition),
            )
            .unwrap();
        }
        Self { _dir: dir, root }
    }
}

/// Whether any recorded call contains `substr`.
#[allow(dead_code)]
pub fn ran_command(calls: &Arc<Mutex<Vec<String>>>, substr: &str) -> bool {
    calls.lock().unwrap().iter().any(|c| c.contains(substr))
}
