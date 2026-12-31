//! Cancellable cross-dataset move/copy jobs and the broker job registry
//! (FR-FILE-12, FR-FILE-07).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JobProgress {
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileJob {
    pub id: String,
    pub kind: String,
    /// `running`, `succeeded`, `failed` or `cancelled`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<JobProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct CancelToken {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    pub async fn cancelled(&self) {
        // Register before checking so a cancel between the check and await is
        // never lost.
        let notified = self.notify.notified();
        tokio::pin!(notified);
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

struct Entry {
    job: FileJob,
    uid: u32,
    datasets: Vec<String>,
    cancel: Arc<CancelToken>,
    created: Instant,
    finished: Option<Instant>,
}

pub struct FileJobManager {
    jobs: Mutex<HashMap<String, Entry>>,
    next: std::sync::atomic::AtomicU64,
}

impl Default for FileJobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FileJobManager {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn new_id(_seq: u64) -> String {
        let mut bytes = [0u8; 12];
        crate::fsops::fill_random(&mut bytes);
        let mut out = String::from("j-");
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    /// Prune finished jobs after a retention window and cap the retained map.
    fn prune(jobs: &mut HashMap<String, Entry>) {
        const RETENTION: Duration = Duration::from_secs(3600);
        const MAX_FINISHED: usize = 500;
        jobs.retain(|_, e| {
            e.job.state == "running" || e.finished.unwrap_or(e.created).elapsed() < RETENTION
        });
        let finished = jobs.values().filter(|e| e.job.state != "running").count();
        if finished > MAX_FINISHED {
            let mut oldest: Vec<(String, Instant)> = jobs
                .iter()
                .filter(|(_, e)| e.job.state != "running")
                .map(|(id, e)| (id.clone(), e.finished.unwrap_or(e.created)))
                .collect();
            oldest.sort_by_key(|(_, created)| *created);
            for (id, _) in oldest.into_iter().take(finished - MAX_FINISHED) {
                jobs.remove(&id);
            }
        }
    }

    pub async fn create(
        &self,
        uid: u32,
        kind: &str,
        datasets: Vec<String>,
    ) -> (FileJob, Arc<CancelToken>) {
        let seq = self.next.fetch_add(1, Ordering::SeqCst);
        let id = Self::new_id(seq);
        let job = FileJob {
            id: id.clone(),
            kind: kind.to_string(),
            state: "running".to_string(),
            progress: None,
            error: None,
        };
        let cancel = Arc::new(CancelToken::new());
        let mut jobs = self.jobs.lock().await;
        Self::prune(&mut jobs);
        jobs.insert(
            id,
            Entry {
                job: job.clone(),
                uid,
                datasets,
                cancel: cancel.clone(),
                created: Instant::now(),
                finished: None,
            },
        );
        (job, cancel)
    }

    pub async fn get(&self, uid: u32, id: &str) -> Option<FileJob> {
        let jobs = self.jobs.lock().await;
        jobs.get(id)
            .filter(|entry| entry.uid == uid)
            .map(|entry| entry.job.clone())
    }

    pub async fn list(&self, uid: u32) -> Vec<FileJob> {
        let jobs = self.jobs.lock().await;
        let mut out: Vec<FileJob> = jobs
            .values()
            .filter(|entry| entry.uid == uid)
            .map(|entry| entry.job.clone())
            .collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }

    /// Cancel a running job owned by `uid`. Returns true when the job was
    /// running and has been signalled.
    pub async fn cancel(&self, uid: u32, id: &str) -> bool {
        let mut jobs = self.jobs.lock().await;
        let Some(entry) = jobs.get_mut(id) else {
            return false;
        };
        if entry.uid != uid || entry.job.state != "running" {
            return false;
        }
        entry.job.state = "cancelled".to_string();
        entry.job.error = Some("cancelled by the user".to_string());
        entry.finished = Some(Instant::now());
        entry.cancel.cancel();
        true
    }

    /// Signal every running job touching a dataset during quiesce. Returns
    /// how many jobs were signalled.
    pub async fn cancel_dataset(&self, dataset: &str) -> usize {
        let mut jobs = self.jobs.lock().await;
        let mut count = 0;
        for entry in jobs.values_mut() {
            let touches = entry.datasets.iter().any(|ds| {
                ds == dataset
                    || ds.starts_with(&format!("{dataset}/"))
                    || dataset.starts_with(&format!("{ds}/"))
            });
            if touches && entry.job.state == "running" {
                entry.job.state = "cancelled".to_string();
                entry.job.error = Some(format!(
                    "stopped because dataset {dataset} is quiesced for maintenance"
                ));
                entry.finished = Some(Instant::now());
                entry.cancel.cancel();
                count += 1;
            }
        }
        count
    }

    /// Record progress for a still-running job.
    pub async fn progress(&self, id: &str, bytes: u64, estimated_bytes: Option<u64>) {
        let mut jobs = self.jobs.lock().await;
        if let Some(entry) = jobs.get_mut(id) {
            if entry.job.state == "running" {
                entry.job.progress = Some(JobProgress {
                    bytes,
                    estimated_bytes,
                });
            }
        }
    }

    /// Finalize a job. A cancelled job keeps its cancelled state even if the
    /// worker returned a late error.
    pub async fn finish(&self, id: &str, result: Result<Option<JobProgress>, String>) {
        let mut jobs = self.jobs.lock().await;
        if let Some(entry) = jobs.get_mut(id) {
            if entry.job.state == "cancelled" {
                return;
            }
            entry.finished = Some(Instant::now());
            match result {
                Ok(progress) => {
                    entry.job.state = "succeeded".to_string();
                    if progress.is_some() {
                        entry.job.progress = progress;
                    }
                }
                Err(e) => {
                    entry.job.state = "failed".to_string();
                    entry.job.error = Some(e);
                }
            }
        }
    }

    pub async fn cancel_token(&self, id: &str) -> Option<Arc<CancelToken>> {
        self.jobs.lock().await.get(id).map(|e| e.cancel.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn jobs_are_owner_scoped_and_cancellable() {
        let mgr = FileJobManager::new();
        let (job, token) = mgr
            .create(10001, "copy", vec!["tank/a".into(), "tank/b".into()])
            .await;
        assert_eq!(job.state, "running");
        assert!(mgr.get(10002, &job.id).await.is_none());
        assert!(mgr.get(10001, &job.id).await.is_some());
        assert_eq!(mgr.list(10001).await.len(), 1);
        assert!(mgr.cancel(10001, &job.id).await);
        assert!(token.is_cancelled());
        assert_eq!(mgr.get(10001, &job.id).await.unwrap().state, "cancelled");
        assert!(
            !mgr.cancel(10001, &job.id).await,
            "second cancel is a no-op"
        );
        // A late worker error must not overwrite the cancelled state.
        mgr.finish(&job.id, Err("killed".into())).await;
        assert_eq!(mgr.get(10001, &job.id).await.unwrap().state, "cancelled");
    }

    #[tokio::test]
    async fn quiesce_cancels_jobs_touching_the_dataset() {
        let mgr = FileJobManager::new();
        let (a, ta) = mgr
            .create(1, "move", vec!["tank/a".into(), "tank/b".into()])
            .await;
        let (b, tb) = mgr
            .create(1, "copy", vec!["tank/other".into(), "tank/other2".into()])
            .await;
        assert_eq!(mgr.cancel_dataset("tank/a").await, 1);
        assert!(ta.is_cancelled());
        assert!(!tb.is_cancelled());
        assert_eq!(mgr.get(1, &a.id).await.unwrap().state, "cancelled");
        assert_eq!(mgr.get(1, &b.id).await.unwrap().state, "running");
    }

    #[tokio::test]
    async fn retention_is_measured_from_completion_not_creation() {
        let mgr = FileJobManager::new();
        let (job, _) = mgr.create(1, "copy", vec![]).await;
        // Simulate a job that ran for two hours before finishing.
        {
            let mut jobs = mgr.jobs.lock().await;
            jobs.get_mut(&job.id).unwrap().created = Instant::now() - Duration::from_secs(2 * 3600);
        }
        mgr.finish(&job.id, Ok(None)).await;
        let (_other, _) = mgr.create(1, "copy", vec![]).await;
        assert!(
            mgr.get(1, &job.id).await.is_some(),
            "a just-finished long job must stay visible for the retention window"
        );
    }

    #[tokio::test]
    async fn finish_records_progress_and_failure() {
        let mgr = FileJobManager::new();
        let (job, _) = mgr.create(7, "copy", vec![]).await;
        mgr.progress(&job.id, 42, Some(100)).await;
        let got = mgr.get(7, &job.id).await.unwrap();
        assert_eq!(got.progress.unwrap().bytes, 42);
        mgr.finish(
            &job.id,
            Ok(Some(JobProgress {
                bytes: 100,
                estimated_bytes: Some(100),
            })),
        )
        .await;
        assert_eq!(mgr.get(7, &job.id).await.unwrap().state, "succeeded");
        let (bad, _) = mgr.create(7, "copy", vec![]).await;
        mgr.finish(&bad.id, Err("disk full".into())).await;
        let got = mgr.get(7, &bad.id).await.unwrap();
        assert_eq!(got.state, "failed");
        assert_eq!(got.error.as_deref(), Some("disk full"));
    }
}
