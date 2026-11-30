//! Host command execution.
//!
//! Everything destructive goes through `chroot /host <bin>`, exactly as the Go
//! agent does (Talos ships `zpool`/`zfs` inside the host root; the agent pod
//! preserves the same argv). The `Runner` trait exists so tests can pin the
//! exact command lines without a host.

use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;

/// A failed host command. `output` carries the combined stdout+stderr the Go
/// `CombinedOutput` returned (used in error messages); `message` is the exit
/// status text.
#[derive(Debug, Clone)]
pub struct RunError {
    pub output: String,
    pub message: String,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunError {}

pub type BoxedRead = Pin<Box<dyn AsyncRead + Send + Unpin>>;
pub type BoxedWrite = Pin<Box<dyn AsyncWrite + Send + Unpin>>;

/// A future that reports whether the spawned `zfs send`/`receive` succeeded,
/// yielding the command's stderr on failure.
pub type Waiter = Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// The slice of host execution the client uses. Buffered `run` is the only
/// method tests need; the streaming spawns are implemented by `RealRunner`.
#[async_trait]
pub trait Runner: Send + Sync + 'static {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError>;

    /// Run a command with `stdin` fed on a pipe (never argv, never a file).
    ///
    /// Used for `zfs create`/`load-key`/`change-key` with
    /// `keylocation=prompt`: with a non-TTY stdin ZFS reads one line of key
    /// material from this pipe (FR-ENC-05/10).
    async fn run_with_stdin(
        &self,
        bin: &str,
        args: &[String],
        stdin: &[u8],
    ) -> Result<String, RunError> {
        let _ = (bin, args, stdin);
        Err(RunError {
            output: String::new(),
            message: "stdin transport is not supported by this runner".to_string(),
        })
    }

    async fn spawn_out(&self, bin: &str, args: &[String]) -> std::io::Result<(BoxedRead, Waiter)> {
        let _ = (bin, args);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "streaming not supported by this runner",
        ))
    }

    async fn spawn_in(&self, bin: &str, args: &[String]) -> std::io::Result<(BoxedWrite, Waiter)> {
        let _ = (bin, args);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "streaming not supported by this runner",
        ))
    }
}

/// Runs a binary from the agent's own image directly (no `chroot`).
///
/// Used for tools bundled in the agent image whose subject is the host's
/// `/var`, which the pod already has bind-mounted at `/var` with
/// `HostToContainer` propagation (the bundled `getfacl`/`setfacl` and the ACL
/// paths share the in-host `/var/...` namespace).
///
/// The deadline is per-instance: a read is bounded tightly (a `getfacl` cannot
/// take minutes), while a recursive `setfacl` on a large tree may legitimately
/// run for a long time. `kill_on_drop` SIGKILLs on timeout, which would leave a
/// half-applied ACL, so a write must use a deadline long enough not to fire
/// mid-write (see [`DEFAULT_DIRECT_TIMEOUT`] and
/// [`RECURSIVE_ACL_TIMEOUT`]).
pub struct DirectRunner {
    timeout: std::time::Duration,
}

/// Default deadline for a direct (non-`zfs`) tool: 300 s.
pub const DEFAULT_DIRECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// Deadline for a recursive ACL apply. A generous cap keeps a runaway process
/// from hanging forever while never cutting a real tree off mid-write in
/// practice; the HTTP route already has no total deadline.
pub const RECURSIVE_ACL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

impl DirectRunner {
    /// A runner with the given per-command deadline.
    pub fn with_timeout(timeout: std::time::Duration) -> Self {
        Self { timeout }
    }
}

impl Default for DirectRunner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_DIRECT_TIMEOUT,
        }
    }
}

#[async_trait]
impl Runner for DirectRunner {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError> {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(args);
        run_buffered(cmd, bin, self.timeout).await
    }

    async fn run_with_stdin(
        &self,
        bin: &str,
        args: &[String],
        stdin: &[u8],
    ) -> Result<String, RunError> {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(args);
        run_buffered_with_stdin(cmd, bin, self.timeout, stdin).await
    }
}

/// The shared buffered-exec path: a bounded wait, combined output, and an
/// error that keeps the command's stderr for the caller's message.
async fn run_buffered(
    mut cmd: tokio::process::Command,
    bin: &str,
    timeout: std::time::Duration,
) -> Result<String, RunError> {
    cmd.kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| RunError {
            output: String::new(),
            message: format!("{bin} timed out after {}s", timeout.as_secs()),
        })?
        .map_err(|e| RunError {
            output: String::new(),
            message: e.to_string(),
        })?;

    combined_output(output)
}

/// As [`run_buffered`], but feeds `stdin` on a pipe.
///
/// The bytes are written to the child's stdin and never appear in argv, the
/// environment, a temporary file or an error message. A zeroising buffer is
/// used so the caller's key material is not left on the heap longer than
/// necessary.
async fn run_buffered_with_stdin(
    mut cmd: tokio::process::Command,
    bin: &str,
    timeout: std::time::Duration,
    stdin: &[u8],
) -> Result<String, RunError> {
    use tokio::io::AsyncWriteExt;

    cmd.kill_on_drop(true);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| RunError {
        output: String::new(),
        message: e.to_string(),
    })?;
    let mut pipe = child.stdin.take().expect("stdin is piped");
    // Write in a task so a child that stops reading cannot deadlock the wait.
    let mut input = stdin.to_vec();
    let writer = tokio::spawn(async move {
        let _ = pipe.write_all(&input).await;
        let _ = pipe.shutdown().await;
        input.fill(0);
    });

    let wait = async {
        let output = child.wait_with_output().await.map_err(|e| RunError {
            output: String::new(),
            message: e.to_string(),
        })?;
        let _ = writer.await;
        Ok::<_, RunError>(output)
    };
    let output = match tokio::time::timeout(timeout, wait).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(RunError {
                output: String::new(),
                message: format!("{bin} timed out after {}s", timeout.as_secs()),
            })
        }
    };

    combined_output(output)
}

fn combined_output(output: std::process::Output) -> Result<String, RunError> {
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    if output.status.success() {
        Ok(combined)
    } else {
        let message = match output.status.code() {
            Some(code) => format!("exit status {code}"),
            None => "process terminated by signal".to_string(),
        };
        Err(RunError {
            output: combined,
            message,
        })
    }
}

/// Runs commands against a Talos host root mounted at `host_root`.
pub struct RealRunner {
    host_root: PathBuf,
}

impl RealRunner {
    pub fn new(host_root: impl Into<PathBuf>) -> Self {
        Self {
            host_root: host_root.into(),
        }
    }

    fn command(&self, bin: &str, args: &[String]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("chroot");
        cmd.arg(self.host_root.as_os_str());
        cmd.arg(bin);
        cmd.args(args);
        cmd.kill_on_drop(true);
        cmd
    }
}

#[async_trait]
impl Runner for RealRunner {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError> {
        run_buffered(self.command(bin, args), bin, DEFAULT_DIRECT_TIMEOUT).await
    }

    async fn run_with_stdin(
        &self,
        bin: &str,
        args: &[String],
        stdin: &[u8],
    ) -> Result<String, RunError> {
        run_buffered_with_stdin(self.command(bin, args), bin, DEFAULT_DIRECT_TIMEOUT, stdin).await
    }

    async fn spawn_out(&self, bin: &str, args: &[String]) -> std::io::Result<(BoxedRead, Waiter)> {
        let mut cmd = self.command(bin, args);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;

        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_writer = stderr_buf.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut stderr = stderr;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            if let Ok(mut guard) = stderr_writer.lock() {
                guard.push_str(&String::from_utf8_lossy(&buf));
            }
        });

        let abort = Arc::new(Notify::new());
        let waiter_abort = abort.clone();
        let waiter: Waiter = Box::pin(async move {
            let aborted = waiter_abort.notified();
            tokio::pin!(aborted);
            tokio::select! {
                status = child.wait() => {
                    let status = status.map_err(|e| format!("zfs: {e}"))?;
                    if status.success() {
                        Ok(())
                    } else {
                        // Give the stderr reader a moment to drain; the pipe
                        // closes when the child exits.
                        tokio::task::yield_now().await;
                        let msg = stderr_buf
                            .lock()
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        if msg.is_empty() {
                            Err("zfs: command failed".to_string())
                        } else {
                            Err(format!("zfs: {msg}"))
                        }
                    }
                }
                _ = &mut aborted => {
                    // The HTTP stream was dropped: kill the process so it does
                    // not block forever on a full pipe (SEC-2026-B7).
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    Err("zfs: stream closed before the command finished".to_string())
                }
            }
        });

        Ok((
            Box::pin(GuardedRead {
                inner: stdout,
                abort,
                finished: false,
            }),
            waiter,
        ))
    }

    async fn spawn_in(&self, bin: &str, args: &[String]) -> std::io::Result<(BoxedWrite, Waiter)> {
        let mut cmd = self.command(bin, args);
        cmd.stdin(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;

        let stdin = child.stdin.take().expect("stdin is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_writer = stderr_buf.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut stderr = stderr;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            if let Ok(mut guard) = stderr_writer.lock() {
                guard.push_str(&String::from_utf8_lossy(&buf));
            }
        });

        let abort = Arc::new(Notify::new());
        let waiter_abort = abort.clone();
        let waiter: Waiter = Box::pin(async move {
            let aborted = waiter_abort.notified();
            tokio::pin!(aborted);
            let status = tokio::select! {
                status = child.wait() => status.map_err(|e| format!("zfs: {e}"))?,
                _ = &mut aborted => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err("zfs: stream closed before the command finished".to_string());
                }
            };
            if status.success() {
                Ok(())
            } else {
                tokio::task::yield_now().await;
                let msg = stderr_buf
                    .lock()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if msg.is_empty() {
                    Err("zfs: command failed".to_string())
                } else {
                    Err(format!("zfs: {msg}"))
                }
            }
        });

        Ok((
            Box::pin(GuardedWrite {
                inner: stdin,
                abort,
                finished: false,
            }),
            waiter,
        ))
    }
}

/// Kills the child when the caller drops the read stream (the send was
/// cancelled), instead of leaving it blocked on a full stdout pipe.
struct GuardedRead<R> {
    inner: R,
    abort: Arc<Notify>,
    finished: bool,
}

impl<R: AsyncRead + Unpin> AsyncRead for GuardedRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == before {
            self.finished = true;
        }
        result
    }
}

impl<R> Drop for GuardedRead<R> {
    fn drop(&mut self) {
        if !self.finished {
            self.abort.notify_one();
        }
    }
}

/// Same guard for `zfs receive`: dropping the writer aborts the child.
struct GuardedWrite<W> {
    inner: W,
    abort: Arc<Notify>,
    finished: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GuardedWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_shutdown(cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.finished = true;
        }
        result
    }
}

impl<W> Drop for GuardedWrite<W> {
    fn drop(&mut self) {
        if !self.finished {
            self.abort.notify_one();
        }
    }
}

/// `host_root + absolute-in-host path`, without letting an absolute path
/// replace the root (`Path::join` would).
pub fn join_host(host_root: &Path, in_host: &str) -> PathBuf {
    host_root.join(in_host.trim_start_matches('/'))
}
