//! Worker-process isolation (FR-FILE-02).
//!
//! The broker never switches identity per thread. For each identity it spawns
//! one child process (`naslos-files --files-worker`) that immediately applies
//! the A0 drop sequence before touching any user path:
//!
//! 1. `prctl(PR_SET_NO_NEW_PRIVS, 1)`;
//! 2. drop the capability bounding set (`PR_CAPBSET_DROP` for every cap) while
//!    still privileged;
//! 3. `setgroups(supplementary)`, `setresgid`, `setresuid`;
//! 4. `capset()` all zero and clear ambient capabilities;
//! 5. `umask(0007)`;
//! 6. verify `/proc/self/status` matches the identity before any path operation.
//!
//! The same worker handles JSON operations and streams download/ZIP bytes with
//! length-prefixed frames after a JSON header line. Upload chunks send the raw
//! chunk bytes after the JSON operation line.

use crate::fsops::{self, OpError, OpResult};
use crate::identity::WorkerIdentity;
use crate::ops::{self, WorkerOp};
use crate::path;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, Mutex};

const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
const PR_CAPBSET_DROP: libc::c_int = 24;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: libc::c_ulong = 4;
const CAP_VERSION_3: u32 = 0x2008_0522;
const MAX_STREAM_FRAME: usize = 256 * 1024;

#[repr(C)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// A worker operation response (one JSON line).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WorkerResponse {
    fn ok_data(data: Value) -> Self {
        Self {
            ok: true,
            accessible: None,
            data: Some(data),
            status: None,
            error: None,
        }
    }
    fn err(e: OpError) -> Self {
        Self {
            ok: false,
            accessible: None,
            data: None,
            status: Some(e.status),
            error: Some(e.error),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerInit {
    uid: u32,
    gid: u32,
    #[serde(default)]
    groups: Vec<u32>,
    #[serde(default)]
    datasets_root: String,
}

/// Probe abstraction so visibility can be unit-tested without spawning a
/// privileged worker.
#[async_trait]
pub trait RootProbe: Send + Sync {
    async fn can_open(&self, identity: &WorkerIdentity, dataset: &str) -> Result<bool, String>;
}

/// Apply the exact A0 drop sequence and verify the resulting credentials.
///
/// Must only be called from a fresh process before any user-path operation.
pub fn drop_privileges(uid: u32, gid: u32, groups: &[u32]) -> Result<(), String> {
    // 1. No new privileges: no setuid binaries / file caps can be gained.
    if unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(format!(
            "prctl(PR_SET_NO_NEW_PRIVS): {}",
            std::io::Error::last_os_error()
        ));
    }

    // 2. Drop the capability bounding set for every capability while still
    //    privileged (PR_CAPBSET_DROP needs CAP_SETPCAP, so this must be first).
    let last_cap = capability_last_cap();
    for cap in 0..=last_cap {
        if unsafe { libc::prctl(PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(format!(
                "prctl(PR_CAPBSET_DROP, {cap}): {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    // 3. Groups and IDs.
    let gids: Vec<libc::gid_t> = groups.iter().map(|g| *g as libc::gid_t).collect();
    let setgroups_rc = unsafe {
        if gids.is_empty() {
            libc::setgroups(0, std::ptr::null())
        } else {
            libc::setgroups(gids.len(), gids.as_ptr())
        }
    };
    if setgroups_rc != 0 {
        return Err(format!("setgroups: {}", std::io::Error::last_os_error()));
    }
    if unsafe { libc::setresgid(gid as libc::gid_t, gid as libc::gid_t, gid as libc::gid_t) } != 0 {
        return Err(format!(
            "setresgid({gid}): {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::setresuid(uid as libc::uid_t, uid as libc::uid_t, uid as libc::uid_t) } != 0 {
        return Err(format!(
            "setresuid({uid}): {}",
            std::io::Error::last_os_error()
        ));
    }

    // 4. Zero every capability set and the ambient set.
    let header = CapUserHeader {
        version: CAP_VERSION_3,
        pid: 0,
    };
    let data = [
        CapUserData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
        CapUserData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
    ];
    let rc = unsafe {
        libc::syscall(
            libc::SYS_capset,
            &header as *const CapUserHeader,
            data.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(format!("capset(0): {}", std::io::Error::last_os_error()));
    }
    if unsafe { libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) } != 0 {
        return Err(format!(
            "prctl(PR_CAP_AMBIENT_CLEAR_ALL): {}",
            std::io::Error::last_os_error()
        ));
    }

    // 5. umask matching Samba.
    unsafe {
        libc::umask(0o007);
    }

    // 6. Verify before the caller may touch any user path.
    verify_self(uid, gid, groups)
}

fn capability_last_cap() -> u32 {
    std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(40)
}

/// Verify `/proc/self/status` matches the expected identity exactly.
pub fn verify_self(uid: u32, gid: u32, groups: &[u32]) -> Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("reading /proc/self/status: {e}"))?;
    verify_status(&status, uid, gid, groups)
}

/// Pure parser/spec check of a `/proc/self/status` snapshot.
pub fn verify_status(
    status: &str,
    expected_uid: u32,
    expected_gid: u32,
    expected_groups: &[u32],
) -> Result<(), String> {
    let mut uid_line = None;
    let mut gid_line = None;
    let mut groups_line = None;
    let mut caps: HashMap<String, String> = HashMap::new();
    let mut no_new_privs = None;
    for line in status.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "Uid" => uid_line = Some(value.to_string()),
            "Gid" => gid_line = Some(value.to_string()),
            "Groups" => groups_line = Some(value.to_string()),
            "CapInh" | "CapPrm" | "CapEff" | "CapBnd" | "CapAmb" => {
                caps.insert(key.to_string(), value.to_string());
            }
            "NoNewPrivs" => no_new_privs = Some(value.to_string()),
            _ => {}
        }
    }
    let uid_line = uid_line.ok_or_else(|| "missing Uid line".to_string())?;
    for field in uid_line.split_whitespace() {
        let got: u32 = field
            .parse()
            .map_err(|_| format!("invalid Uid field {field:?}"))?;
        if got != expected_uid {
            return Err(format!("uid mismatch: got {got}, expected {expected_uid}"));
        }
    }
    let gid_line = gid_line.ok_or_else(|| "missing Gid line".to_string())?;
    for field in gid_line.split_whitespace() {
        let got: u32 = field
            .parse()
            .map_err(|_| format!("invalid Gid field {field:?}"))?;
        if got != expected_gid {
            return Err(format!("gid mismatch: got {got}, expected {expected_gid}"));
        }
    }
    let groups_line = groups_line.ok_or_else(|| "missing Groups line".to_string())?;
    let mut got_groups: Vec<u32> = groups_line
        .split_whitespace()
        .map(|f| {
            f.parse::<u32>()
                .map_err(|_| format!("invalid group id {f:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    got_groups.sort_unstable();
    got_groups.dedup();
    let mut want_groups = expected_groups.to_vec();
    want_groups.sort_unstable();
    want_groups.dedup();
    if got_groups != want_groups {
        return Err(format!(
            "groups mismatch: got {got_groups:?}, expected {want_groups:?}"
        ));
    }
    for cap in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
        let raw = caps
            .get(cap)
            .ok_or_else(|| format!("missing {cap} line"))?
            .trim();
        let value =
            u64::from_str_radix(raw, 16).map_err(|_| format!("invalid {cap} value {raw:?}"))?;
        if value != 0 {
            return Err(format!("{cap} is not zero ({raw})"));
        }
    }
    match no_new_privs.as_deref() {
        Some("1") => Ok(()),
        Some(other) => Err(format!("NoNewPrivs is {other}, expected 1")),
        None => Err("missing NoNewPrivs line".into()),
    }
}

struct FrameWriter<W: Write> {
    out: W,
}

impl<W: Write> Write for FrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut rest = buf;
        while !rest.is_empty() {
            let chunk = &rest[..rest.len().min(64 * 1024)];
            let len = chunk.len() as u32;
            self.out.write_all(&len.to_be_bytes())?;
            self.out.write_all(chunk)?;
            rest = &rest[chunk.len()..];
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

fn write_response<W: Write>(out: &mut W, response: &WorkerResponse) -> bool {
    let line = match serde_json::to_string(response) {
        Ok(l) => l,
        Err(_) => return false,
    };
    writeln!(out, "{line}").is_ok() && out.flush().is_ok()
}

/// Continue the current (worker) process after the broker spawns it.
pub fn run_worker_main() -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut reader = std::io::BufReader::new(stdin.lock());

    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return 2;
    }
    let init: WorkerInit = match serde_json::from_str(&line) {
        Ok(init) => init,
        Err(e) => {
            let _ = write_response(
                &mut stdout,
                &WorkerResponse {
                    ok: false,
                    accessible: None,
                    data: None,
                    status: None,
                    error: Some(format!("invalid worker init: {e}")),
                },
            );
            return 2;
        }
    };
    if let Err(e) = drop_privileges(init.uid, init.gid, &init.groups) {
        let _ = write_response(
            &mut stdout,
            &WorkerResponse {
                ok: false,
                accessible: None,
                data: None,
                status: None,
                error: Some(format!("worker identity drop failed: {e}")),
            },
        );
        return 1;
    }
    if !write_response(
        &mut stdout,
        &WorkerResponse {
            ok: true,
            accessible: None,
            data: None,
            status: None,
            error: None,
        },
    ) {
        return 1;
    }

    let datasets_root = PathBuf::from(init.datasets_root);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(_) => return 1,
        }
        let op: WorkerOp = match serde_json::from_str(&line) {
            Ok(op) => op,
            Err(e) => {
                let _ = write_response(
                    &mut stdout,
                    &WorkerResponse {
                        ok: false,
                        accessible: None,
                        data: None,
                        status: Some(400),
                        error: Some(format!("invalid worker request: {e}")),
                    },
                );
                continue;
            }
        };
        if op.is_stream() {
            // Prepare the stream (permission check / zip preflight) before
            // promising a 200 header; an error here stays a JSON response.
            let stream_prepared: Result<PreparedStream, OpError> = match &op {
                WorkerOp::Download {
                    dataset,
                    path,
                    offset,
                    length,
                    expected_inode,
                    expected_device,
                } => fsops::open_download_expected(
                    &datasets_root,
                    dataset,
                    path,
                    *offset,
                    *length,
                    *expected_inode,
                    *expected_device,
                )
                .map(|fd| PreparedStream::File { fd, len: *length }),
                WorkerOp::Zip {
                    dataset,
                    path,
                    expected_inode,
                    expected_device,
                } => fsops::prepare_zip_expected(
                    &datasets_root,
                    dataset,
                    path,
                    *expected_inode,
                    *expected_device,
                )
                .map(|plan| PreparedStream::Zip(Some(plan))),
                _ => unreachable!(),
            };
            match stream_prepared {
                Err(e) => {
                    let _ = write_response(&mut stdout, &WorkerResponse::err(e));
                }
                Ok(PreparedStream::Zip(Some(plan))) => {
                    if !write_response(
                        &mut stdout,
                        &WorkerResponse {
                            ok: true,
                            accessible: None,
                            data: Some(serde_json::json!({ "stream": true })),
                            status: None,
                            error: None,
                        },
                    ) {
                        return 1;
                    }
                    let result = {
                        let mut locked = stdout.lock();
                        let mut framed = FrameWriter { out: &mut locked };
                        let r = plan.write(&mut framed);
                        if r.is_ok() {
                            let _ = framed.out.write_all(&0u32.to_be_bytes());
                        }
                        let _ = framed.out.flush();
                        r
                    };
                    if let Err(e) = result {
                        let _ = writeln!(std::io::stderr(), "zip stream failed: {e}");
                        return 1;
                    }
                }
                Ok(PreparedStream::File { fd, len }) => {
                    if !write_response(
                        &mut stdout,
                        &WorkerResponse {
                            ok: true,
                            accessible: None,
                            data: Some(serde_json::json!({ "stream": true })),
                            status: None,
                            error: None,
                        },
                    ) {
                        return 1;
                    }
                    let result = {
                        let mut locked = stdout.lock();
                        let mut framed = FrameWriter { out: &mut locked };
                        let r = crate::fsops::stream_fd(fd, len, &mut framed);
                        if r.is_ok() {
                            let _ = framed.out.write_all(&0u32.to_be_bytes());
                        }
                        let _ = framed.out.flush();
                        r
                    };
                    if let Err(e) = result {
                        let _ = writeln!(std::io::stderr(), "download stream failed: {e}");
                        return 1;
                    }
                }
                Ok(PreparedStream::Zip(None)) => {
                    let _ = write_response(
                        &mut stdout,
                        &WorkerResponse::err(OpError::internal("stream preparation failed")),
                    );
                }
            }
            continue;
        }
        let body = if op.requires_body() {
            let length = match &op {
                WorkerOp::UploadWrite { length, .. } => *length,
                _ => 0,
            };
            let mut buf = vec![0u8; length];
            if let Err(e) = reader.read_exact(&mut buf) {
                let _ = write_response(
                    &mut stdout,
                    &WorkerResponse::err(OpError::bad_request(format!(
                        "reading upload chunk body: {e}"
                    ))),
                );
                return 1;
            }
            buf
        } else {
            Vec::new()
        };
        let response = match ops::execute_json(&datasets_root, &op, &body) {
            Ok(data) => WorkerResponse::ok_data(data),
            Err(e) => WorkerResponse::err(e),
        };
        if !write_response(&mut stdout, &response) {
            return 1;
        }
    }
}

enum PreparedStream {
    File { fd: std::os::fd::OwnedFd, len: u64 },
    Zip(Option<fsops::PreparedZip>),
}

/// Probe whether this (already dropped) worker can open a dataset root.
pub fn probe_open_root(datasets_root: &std::path::Path, dataset: &str) -> Result<bool, String> {
    match path::open_dataset_root(datasets_root, dataset) {
        Ok(fd) => {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&fd), &mut st) };
            if rc != 0 {
                return Ok(false);
            }
            Ok(st.st_mode & libc::S_IFMT == libc::S_IFDIR)
        }
        Err(path::PathError::Invalid(e)) => Err(e),
        Err(_) => Ok(false),
    }
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

type ManagedWorker = (u32, Arc<Mutex<WorkerProcess>>);

async fn read_json_line(stdout: &mut BufReader<ChildStdout>) -> Result<WorkerResponse, String> {
    let mut response = String::new();
    let n = stdout
        .read_line(&mut response)
        .await
        .map_err(|e| format!("reading worker response: {e}"))?;
    if n == 0 {
        return Err("worker exited before answering".into());
    }
    serde_json::from_str(&response).map_err(|e| format!("decoding worker response: {e}"))
}

/// Manages one long-lived worker process per identity.
pub struct WorkerManager {
    exe: PathBuf,
    datasets_root: PathBuf,
    workers: Mutex<HashMap<String, ManagedWorker>>,
    /// Serializes worker probing/spawning with `end_all` so a quiesce cannot
    /// race a new worker spawn.
    lifecycle: Mutex<()>,
    /// Datasets quiesced for maintenance; probes and worker lookups refuse
    /// them until `resume_dataset`.
    quiesced: Mutex<HashSet<String>>,
}

impl WorkerManager {
    pub fn new(exe: PathBuf, datasets_root: PathBuf) -> Self {
        Self {
            exe,
            datasets_root,
            workers: Mutex::new(HashMap::new()),
            lifecycle: Mutex::new(()),
            quiesced: Mutex::new(HashSet::new()),
        }
    }

    fn key(identity: &WorkerIdentity) -> String {
        format!(
            "{}:{}:{}:{}",
            identity.uid,
            identity.uid_number,
            identity.gid_number,
            identity
                .supplementary_gids
                .iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    async fn spawn_worker(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<(u32, WorkerProcess), String> {
        let mut child = Command::new(&self.exe)
            .arg("--files-worker")
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawning file worker: {e}"))?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "worker stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "worker stdout unavailable".to_string())?;
        let mut process = WorkerProcess {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        };
        let init = WorkerInit {
            uid: identity.uid_number,
            gid: identity.gid_number,
            groups: identity.supplementary_gids.clone(),
            datasets_root: self.datasets_root.to_string_lossy().into_owned(),
        };
        let line = serde_json::to_string(&init).map_err(|e| e.to_string())?;
        process
            .stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("writing worker init: {e}"))?;
        process
            .stdin
            .flush()
            .await
            .map_err(|e| format!("flushing worker init: {e}"))?;
        let response = read_json_line(&mut process.stdout).await?;
        if !response.ok {
            let err = response
                .error
                .unwrap_or_else(|| "worker identity drop failed".into());
            let _ = process.child.kill().await;
            let _ = process.child.wait().await;
            return Err(err);
        }
        Ok((pid, process))
    }

    async fn worker_for(&self, identity: &WorkerIdentity) -> Result<ManagedWorker, String> {
        let key = Self::key(identity);
        {
            let workers = self.workers.lock().await;
            if let Some((pid, existing)) = workers.get(&key) {
                return Ok((*pid, existing.clone()));
            }
        }
        let (pid, process) = self.spawn_worker(identity).await?;
        let process = Arc::new(Mutex::new(process));
        let mut workers = self.workers.lock().await;
        if let Some((existing_pid, existing)) = workers.get(&key) {
            let result = (*existing_pid, existing.clone());
            let _ = process.lock().await.child.kill().await;
            return Ok(result);
        }
        workers.insert(key, (pid, process.clone()));
        Ok((pid, process))
    }

    fn dataset_is_quiesced(set: &HashSet<String>, dataset: &str) -> bool {
        set.iter().any(|q| {
            dataset == q
                || dataset
                    .strip_prefix(q.as_str())
                    .is_some_and(|r| r.starts_with('/'))
                || q.strip_prefix(dataset).is_some_and(|r| r.starts_with('/'))
        })
    }

    async fn check_quiesced_for(&self, op: &WorkerOp) -> OpResult<()> {
        let quiesced = self.quiesced.lock().await;
        for dataset in op.datasets() {
            if Self::dataset_is_quiesced(&quiesced, dataset) {
                return Err(OpError::conflict(format!(
                    "dataset {dataset} is quiesced for maintenance"
                )));
            }
        }
        Ok(())
    }

    async fn evict_key(&self, key: &str, pid: u32) {
        let mut workers = self.workers.lock().await;
        if workers
            .get(key)
            .map(|(current, _)| *current == pid)
            .unwrap_or(false)
        {
            workers.remove(key);
        }
    }

    fn kill_pid(pid: u32) {
        if pid != 0 {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }

    /// Kill the worker process serving one identity (used by job cancellation
    /// and quiesce). Returns whether a worker was running.
    pub async fn kill_identity(&self, identity: &WorkerIdentity) -> bool {
        let key = Self::key(identity);
        let removed = self.workers.lock().await.remove(&key);
        if let Some((pid, _)) = removed {
            Self::kill_pid(pid);
            true
        } else {
            false
        }
    }

    async fn run_json_op(
        &self,
        identity: &WorkerIdentity,
        op: &WorkerOp,
        body: Option<Vec<u8>>,
    ) -> OpResult<Value> {
        let key = Self::key(identity);
        let (pid, process) = {
            // Hold the lifecycle gate across the quiesce check and worker
            // acquisition so a quiesce cannot slip in and spawn a new worker.
            let _lifecycle = self.lifecycle.lock().await;
            self.check_quiesced_for(op).await?;
            self.worker_for(identity).await.map_err(OpError::internal)?
        };
        let mut guard = process.lock().await;
        let line = serde_json::to_string(op).map_err(|e| OpError::internal(e.to_string()))?;
        let write_result = async {
            guard
                .stdin
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| format!("writing to worker: {e}"))?;
            if let Some(bytes) = &body {
                guard
                    .stdin
                    .write_all(bytes)
                    .await
                    .map_err(|e| format!("writing upload chunk to worker: {e}"))?;
            }
            guard
                .stdin
                .flush()
                .await
                .map_err(|e| format!("flushing worker request: {e}"))
        }
        .await;
        if let Err(e) = write_result {
            drop(guard);
            self.evict_key(&key, pid).await;
            if self.check_quiesced_for(op).await.is_err() {
                return Err(OpError::conflict(format!(
                    "dataset {} is quiesced for maintenance",
                    op.datasets().first().copied().unwrap_or("")
                )));
            }
            return Err(OpError::internal(e));
        }
        let response = match read_json_line(&mut guard.stdout).await {
            Ok(response) => response,
            Err(e) => {
                drop(guard);
                self.evict_key(&key, pid).await;
                if self.check_quiesced_for(op).await.is_err() {
                    return Err(OpError::conflict(format!(
                        "dataset {} is quiesced for maintenance",
                        op.datasets().first().copied().unwrap_or("")
                    )));
                }
                return Err(OpError::internal(e));
            }
        };
        if response.ok {
            Ok(response.data.unwrap_or(Value::Null))
        } else {
            Err(OpError::new(
                response.status.unwrap_or(500),
                response
                    .error
                    .unwrap_or_else(|| "worker operation failed".into()),
            ))
        }
    }

    /// Run one JSON operation in the identity's worker process.
    pub async fn run_op(
        self: &Arc<Self>,
        identity: &WorkerIdentity,
        op: &WorkerOp,
    ) -> OpResult<Value> {
        self.run_json_op(identity, op, None).await
    }

    /// Run an UploadWrite operation, sending the raw chunk after the JSON
    /// request line.
    pub async fn upload_write(
        self: &Arc<Self>,
        identity: &WorkerIdentity,
        op: &WorkerOp,
        body: Vec<u8>,
    ) -> OpResult<Value> {
        self.run_json_op(identity, op, Some(body)).await
    }

    /// Start a streaming operation (download or zip). The returned receiver
    /// yields payload chunks in order; dropping it early kills the worker so
    /// it cannot remain wedged on a full pipe.
    pub async fn open_stream(
        self: &Arc<Self>,
        identity: &WorkerIdentity,
        op: &WorkerOp,
    ) -> OpResult<mpsc::Receiver<Result<Vec<u8>, String>>> {
        let key = Self::key(identity);
        let (pid, process) = {
            // Hold the lifecycle gate across the quiesce check and worker
            // acquisition so a quiesce cannot drain workers and then observe a
            // new worker spawned for the quiesced dataset.
            let _lifecycle = self.lifecycle.lock().await;
            self.check_quiesced_for(op).await?;
            self.worker_for(identity).await.map_err(OpError::internal)?
        };
        let mut guard = process.clone().lock_owned().await;
        let mut cancel_guard = StreamCancelGuard {
            manager: self.clone(),
            key: key.clone(),
            pid,
            armed: true,
        };
        let line = serde_json::to_string(op).map_err(|e| OpError::internal(e.to_string()))?;
        if let Err(e) = guard.stdin.write_all(format!("{line}\n").as_bytes()).await {
            let _ = guard.child.kill().await;
            drop(guard);
            cancel_guard.armed = false;
            self.evict_key(&key, pid).await;
            if self.check_quiesced_for(op).await.is_err() {
                return Err(OpError::conflict(format!(
                    "dataset {} is quiesced for maintenance",
                    op.datasets().first().copied().unwrap_or("")
                )));
            }
            return Err(OpError::internal(format!("writing to worker: {e}")));
        }
        if let Err(e) = guard.stdin.flush().await {
            let _ = guard.child.kill().await;
            drop(guard);
            cancel_guard.armed = false;
            self.evict_key(&key, pid).await;
            if self.check_quiesced_for(op).await.is_err() {
                return Err(OpError::conflict(format!(
                    "dataset {} is quiesced for maintenance",
                    op.datasets().first().copied().unwrap_or("")
                )));
            }
            return Err(OpError::internal(format!("flushing worker request: {e}")));
        }
        // From here on, dropping this future while awaiting the header kills
        // and evicts the worker via StreamCancelGuard so it cannot write a
        // stale response into the next operation.
        let response = match read_json_line(&mut guard.stdout).await {
            Ok(response) => response,
            Err(e) => {
                let _ = guard.child.kill().await;
                drop(guard);
                cancel_guard.armed = false;
                self.evict_key(&key, pid).await;
                if self.check_quiesced_for(op).await.is_err() {
                    return Err(OpError::conflict(format!(
                        "dataset {} is quiesced for maintenance",
                        op.datasets().first().copied().unwrap_or("")
                    )));
                }
                return Err(OpError::internal(e));
            }
        };
        if !response.ok {
            cancel_guard.armed = false;
            drop(guard);
            return Err(OpError::new(
                response.status.unwrap_or(500),
                response
                    .error
                    .unwrap_or_else(|| "stream preparation failed".into()),
            ));
        }
        cancel_guard.armed = false;
        let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>(4);
        let manager = self.clone();
        tokio::spawn(async move {
            let mut healthy = true;
            let mut failure: Option<String> = None;
            loop {
                let mut lenbuf = [0u8; 4];
                match guard.stdout.read_exact(&mut lenbuf).await {
                    Ok(_) => {}
                    Err(e) => {
                        healthy = false;
                        failure = Some(format!("worker stream ended unexpectedly: {e}"));
                        break;
                    }
                }
                let len = u32::from_be_bytes(lenbuf) as usize;
                if len == 0 {
                    break;
                }
                if len > MAX_STREAM_FRAME {
                    healthy = false;
                    failure = Some(format!(
                        "worker sent an oversized stream frame ({len} bytes)"
                    ));
                    break;
                }
                let mut buf = vec![0u8; len];
                if let Err(e) = guard.stdout.read_exact(&mut buf).await {
                    healthy = false;
                    failure = Some(format!("worker stream frame was truncated: {e}"));
                    break;
                }
                if tx.send(Ok(buf)).await.is_err() {
                    // Client went away; kill the worker so it is not wedged on
                    // the pipe and cannot leak into the next request.
                    healthy = false;
                    failure = None;
                    break;
                }
            }
            if let Some(msg) = failure {
                let _ = tx.send(Err(msg)).await;
            }
            if healthy {
                let _ = guard.stdin.flush().await;
                drop(guard);
            } else {
                Self::kill_pid(pid);
                let _ = guard.child.kill().await;
                drop(guard);
                manager.evict_key(&key, pid).await;
            }
        });
        Ok(rx)
    }

    /// Probe one dataset root as the given identity using its worker process.
    pub async fn probe_root(
        &self,
        identity: &WorkerIdentity,
        dataset: &str,
    ) -> Result<bool, String> {
        let op = WorkerOp::ProbeRoot {
            dataset: dataset.to_string(),
        };
        match self.run_json_op(identity, &op, None).await {
            Ok(value) => Ok(value
                .get("accessible")
                .and_then(Value::as_bool)
                .unwrap_or(false)),
            Err(e) => Err(e.error),
        }
    }

    /// Quiesce one dataset: mark it blocked, then end every worker process
    /// (closing all files it held). Returns the number of workers ended.
    pub async fn quiesce_dataset(&self, dataset: &str) -> usize {
        let _lifecycle = self.lifecycle.lock().await;
        self.quiesced.lock().await.insert(dataset.to_string());
        self.end_all_locked().await
    }

    /// Clear the quiesce marker after unlock/resume.
    pub async fn resume_dataset(&self, dataset: &str) {
        let _lifecycle = self.lifecycle.lock().await;
        self.quiesced.lock().await.remove(dataset);
    }

    /// End every worker process (closing all files it held). Returns the count.
    pub async fn end_all(&self) -> usize {
        let _lifecycle = self.lifecycle.lock().await;
        self.end_all_locked().await
    }

    async fn end_all_locked(&self) -> usize {
        let processes: Vec<ManagedWorker> = {
            let mut workers = self.workers.lock().await;
            workers.drain().map(|(_, v)| v).collect()
        };
        let count = processes.len();
        for (pid, process) in processes {
            Self::kill_pid(pid);
            if let Ok(mut guard) =
                tokio::time::timeout(Duration::from_secs(5), process.lock_owned()).await
            {
                let _ = guard.child.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), guard.child.wait()).await;
            }
        }
        count
    }
}

/// Drop guard for `open_stream`: if the request future is cancelled while the
/// worker header is pending, kill the worker and evict it so its late response
/// cannot desynchronize the next operation.
struct StreamCancelGuard {
    manager: Arc<WorkerManager>,
    key: String,
    pid: u32,
    armed: bool,
}

impl Drop for StreamCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            WorkerManager::kill_pid(self.pid);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let manager = self.manager.clone();
                let key = self.key.clone();
                let pid = self.pid;
                handle.spawn(async move {
                    manager.evict_key(&key, pid).await;
                });
            }
        }
    }
}

#[async_trait]
impl RootProbe for WorkerManager {
    async fn can_open(&self, identity: &WorkerIdentity, dataset: &str) -> Result<bool, String> {
        self.probe_root(identity, dataset).await
    }
}

/// Tracks in-flight jobs by dataset for the quiesce hook.
pub struct JobTracker {
    next: AtomicU64,
    jobs: Mutex<HashMap<u64, String>>,
}

impl Default for JobTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl JobTracker {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub async fn begin(&self, dataset: &str) -> u64 {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.jobs.lock().await.insert(id, dataset.to_string());
        id
    }

    pub async fn finish(&self, id: u64) {
        self.jobs.lock().await.remove(&id);
    }

    /// Stop (forget) all jobs for a dataset; returns how many were stopped.
    pub async fn stop_dataset(&self, dataset: &str) -> usize {
        let mut jobs = self.jobs.lock().await;
        let before = jobs.len();
        jobs.retain(|_, ds| ds != dataset && !ds.starts_with(&format!("{dataset}/")));
        before - jobs.len()
    }

    pub async fn len(&self) -> usize {
        self.jobs.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A0_STATUS: &str = "\
Name:\tworker
Uid:\t10001\t10001\t10001\t10001
Gid:\t10000\t10000\t10000\t10000
Groups:\t10000
CapInh:\t0000000000000000
CapPrm:\t0000000000000000
CapEff:\t0000000000000000
CapBnd:\t0000000000000000
CapAmb:\t0000000000000000
NoNewPrivs:\t1
";

    #[test]
    fn accepts_the_a0_dropped_identity_status() {
        verify_status(A0_STATUS, 10001, 10000, &[10000]).unwrap();
        verify_status(
            &A0_STATUS.replace("Groups:\t10000", "Groups:\t10000\t20001"),
            10001,
            10000,
            &[20001, 10000],
        )
        .unwrap();
    }

    #[test]
    fn rejects_any_residual_capability_or_wrong_identity() {
        let cases = [
            ("CapEff:\t0000000000000000", "CapEff:\t0000000000000010"),
            ("CapBnd:\t0000000000000000", "CapBnd:\t000001ffffffffff"),
            ("CapAmb:\t0000000000000000", "CapAmb:\t0000000000000001"),
            ("NoNewPrivs:\t1", "NoNewPrivs:\t0"),
            ("Uid:\t10001\t10001\t10001\t10001", "Uid:\t0\t0\t0\t0"),
            ("Gid:\t10000\t10000\t10000\t10000", "Gid:\t0\t0\t0\t0"),
            ("Groups:\t10000", "Groups:\t10001"),
        ];
        for (from, to) in cases {
            let bad = A0_STATUS.replace(from, to);
            assert!(
                verify_status(&bad, 10001, 10000, &[10000]).is_err(),
                "{to:?} must be rejected"
            );
        }
    }

    #[test]
    fn identity_drop_sequence_mentions_every_required_call_in_order() {
        let whole = include_str!("worker.rs");
        let start = whole
            .find("pub fn drop_privileges")
            .expect("drop_privileges body");
        let end = whole[start..]
            .find("fn capability_last_cap")
            .map(|i| start + i)
            .unwrap_or(whole.len());
        let src = &whole[start..end];
        let needles = [
            "PR_SET_NO_NEW_PRIVS",
            "PR_CAPBSET_DROP",
            "setgroups",
            "setresgid",
            "setresuid",
            "SYS_capset",
            "PR_CAP_AMBIENT_CLEAR_ALL",
            "umask(0o007)",
            "verify_self",
        ];
        let mut last = 0;
        for needle in needles {
            let pos = src
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"));
            assert!(pos >= last, "{needle} is out of order");
            last = pos;
        }
    }

    #[test]
    fn worker_key_includes_the_resolved_uid_number() {
        let base = WorkerIdentity {
            uid: "alice".into(),
            uid_number: 10001,
            gid_number: 10000,
            primary_group: "naslos_users".into(),
            groups: vec!["naslos_users".into()],
            supplementary_gids: vec![10000],
            is_admin: false,
        };
        let mut changed = base.clone();
        changed.uid_number = 20002;
        assert_ne!(WorkerManager::key(&base), WorkerManager::key(&changed));
    }

    #[test]
    fn probe_open_root_rejects_invalid_dataset_names() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!probe_open_root(dir.path(), "tank/missing").unwrap());
        assert!(probe_open_root(dir.path(), "../tank").is_err());
    }

    #[tokio::test]
    async fn quiesced_dataset_refuses_probe_before_spawning_a_worker() {
        let mgr = WorkerManager::new(
            PathBuf::from("/nonexistent/naslos-files"),
            PathBuf::from("/var/mnt"),
        );
        let identity = WorkerIdentity {
            uid: "alice".into(),
            uid_number: 10001,
            gid_number: 10000,
            primary_group: "naslos_users".into(),
            groups: vec!["naslos_users".into()],
            supplementary_gids: vec![10000],
            is_admin: false,
        };
        assert_eq!(mgr.quiesce_dataset("tank/data").await, 0);
        let err = mgr.probe_root(&identity, "tank/data").await.unwrap_err();
        assert!(err.contains("quiesced"), "{err}");
        mgr.resume_dataset("tank/data").await;
        let err = mgr.probe_root(&identity, "tank/data").await.unwrap_err();
        assert!(!err.contains("quiesced"), "{err}");
    }

    #[tokio::test]
    async fn job_tracker_stops_dataset_jobs() {
        let tracker = JobTracker::new();
        let a = tracker.begin("tank/data").await;
        let b = tracker.begin("tank/other").await;
        assert_eq!(tracker.stop_dataset("tank/data").await, 1);
        assert_eq!(tracker.len().await, 1);
        tracker.finish(b).await;
        assert!(tracker.is_empty().await);
        let _ = a;
    }
}
