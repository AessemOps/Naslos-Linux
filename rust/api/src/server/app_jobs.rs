//! Async app lifecycle jobs (port of `server/app_jobs.go`, FR-APP-18).
//!
//! A cold install blocks on Helm's `--wait` for up to five minutes; running it
//! inside the request meant a closed modal killed the install. Jobs decouple the
//! two: the handler validates, enqueues and answers 202, while the install runs
//! in a server-owned task the operator polls. Jobs live in memory; the app
//! record remains the durable outcome.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::apps::{ChartPin, InstallRequest, View};

/// The notifier an async job uses to report a terminal failure. It is a plain
/// closure so the job manager does not depend on `AppState`; the server wires
/// one that emits the `job_failure` event (FR-ALT-13).
pub type FailureNotifier = Arc<
    dyn Fn(
            String,
            String,
            String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// The lifecycle of one app job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
}

/// Which lifecycle operation the job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Install,
    Upgrade,
    Uninstall,
}

/// The coarse install phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStage {
    Preparing,
    Installing,
    Finalizing,
}

impl JobStage {
    pub fn parse(s: &str) -> JobStage {
        match s {
            "installing" => JobStage::Installing,
            "finalizing" => JobStage::Finalizing,
            _ => JobStage::Preparing,
        }
    }
}

/// The serializable snapshot of one job.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JobPublic {
    pub id: String,
    pub kind: JobKind,
    pub app: String,
    pub state: JobState,
    pub stage: JobStage,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(rename = "startedAt")]
    pub started_at: DateTime<Utc>,
    #[serde(rename = "finishedAt", skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(
        rename = "baseDomain",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub base_domain: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// One async lifecycle operation.
pub struct AppJob {
    public: Mutex<JobPublic>,
    pub kind: JobKind,
    pub app: String,
    pub request: Option<InstallRequest>,
    pub values: Option<serde_json::Map<String, serde_json::Value>>,
    /// Dataset selection for an upgrade. `None` keeps the record's list and
    /// `Some(vec![])` detaches every dataset.
    pub datasets: Option<Vec<String>>,
    /// Environment variables for an upgrade. `None` keeps the stored Secret.
    pub env: Option<Vec<crate::app_env::EnvVar>>,
    /// Source/channel/version confirmed by the request for an upgrade.
    pub pin: ChartPin,
    pub result: Mutex<Option<View>>,
}

impl AppJob {
    pub fn snapshot(&self) -> JobPublic {
        self.public.lock().unwrap().clone()
    }

    pub fn state(&self) -> JobState {
        self.public.lock().unwrap().state
    }

    fn set_stage(&self, stage: &str, message: &str) {
        let mut p = self.public.lock().unwrap();
        p.stage = JobStage::parse(stage);
        p.message = message.to_string();
    }

    fn finish(&self, state: JobState, err: String, view: Option<View>) {
        {
            let mut p = self.public.lock().unwrap();
            p.state = state;
            p.error = err;
            p.finished_at = Some(Utc::now());
        }
        *self.result.lock().unwrap() = view;
    }
}

/// Keeps running jobs plus the last ~20 finished ones.
#[derive(Default)]
pub struct AppJobManager {
    inner: Mutex<JobManagerInner>,
    notifier: Mutex<Option<FailureNotifier>>,
}

#[derive(Default)]
struct JobManagerInner {
    jobs: HashMap<String, Arc<AppJob>>,
    order: Vec<String>,
}

impl AppJobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wire the terminal-failure notifier (FR-ALT-13). The server sets this
    /// once at startup with a closure over `AppState`; tests leave it unset.
    pub fn set_notifier(&self, notifier: FailureNotifier) {
        *self.notifier.lock().unwrap() = Some(notifier);
    }

    /// A running job for an app, whatever its kind (Helm serialises operations
    /// on a release).
    pub fn conflicting(&self, app: &str) -> Option<JobPublic> {
        let inner = self.inner.lock().unwrap();
        for job in inner.jobs.values() {
            if job.state() == JobState::Running && job.app == app {
                return Some(job.snapshot());
            }
        }
        None
    }

    /// Whether any app lifecycle job is running. The system upgrader refuses
    /// to start while one is: both drive Helm against the same cluster.
    pub fn has_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .jobs
            .values()
            .any(|j| j.state() == JobState::Running)
    }

    pub fn add(&self, job: Arc<AppJob>) {
        let mut inner = self.inner.lock().unwrap();
        Self::add_locked(&mut inner, job);
    }

    fn add_locked(inner: &mut JobManagerInner, job: Arc<AppJob>) {
        let id = job.snapshot().id;
        inner.jobs.insert(id.clone(), job);
        inner.order.push(id);
        // Keep running jobs plus the last ~20 finished ones.
        let mut kept: Vec<String> = Vec::new();
        let mut finished = 0;
        for id in inner.order.iter().rev() {
            let Some(j) = inner.jobs.get(id) else {
                continue;
            };
            let running = j.state() == JobState::Running;
            if running || finished < 20 {
                kept.push(id.clone());
                if !running {
                    finished += 1;
                }
            }
        }
        kept.reverse();
        inner.jobs.retain(|id, _| kept.contains(id));
        inner.order = kept;
    }

    pub fn get(&self, id: &str) -> Option<Arc<AppJob>> {
        self.inner.lock().unwrap().jobs.get(id).cloned()
    }

    /// Register a running job without spawning one (handler tests).
    #[cfg(test)]
    pub(crate) fn add_running_for_test(&self, app: &str) {
        let job = Arc::new(AppJob {
            public: Mutex::new(JobPublic {
                id: random_job_id(),
                kind: JobKind::Upgrade,
                app: app.to_string(),
                state: JobState::Running,
                stage: JobStage::Preparing,
                message: String::new(),
                started_at: Utc::now(),
                finished_at: None,
                base_domain: String::new(),
                error: String::new(),
            }),
            kind: JobKind::Upgrade,
            app: app.to_string(),
            request: None,
            values: None,
            datasets: None,
            env: None,
            pin: ChartPin::default(),
            result: Mutex::new(None),
        });
        self.add(job);
    }

    pub fn list(&self) -> Vec<JobPublic> {
        let inner = self.inner.lock().unwrap();
        inner
            .order
            .iter()
            .filter_map(|id| inner.jobs.get(id).map(|j| j.snapshot()))
            .collect()
    }

    /// Register and start a lifecycle job, refusing a second job for the same
    /// app while one is running. The check and insert happen under one lock, so
    /// two concurrent requests cannot both pass (SEC-2026-D14).
    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    pub fn enqueue(
        self: &Arc<Self>,
        kind: JobKind,
        app: &str,
        base_domain: &str,
        request: Option<InstallRequest>,
        values: Option<serde_json::Map<String, serde_json::Value>>,
        datasets: Option<Vec<String>>,
        env: Option<Vec<crate::app_env::EnvVar>>,
        pin: ChartPin,
        manager: Option<Arc<crate::apps::Manager>>,
    ) -> Result<JobPublic, JobPublic> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(running) = inner
            .jobs
            .values()
            .find(|j| j.state() == JobState::Running && j.app == app)
        {
            return Err(running.snapshot());
        }
        let job = Arc::new(AppJob {
            public: Mutex::new(JobPublic {
                id: random_job_id(),
                kind,
                app: app.to_string(),
                state: JobState::Running,
                stage: JobStage::Preparing,
                message: String::new(),
                started_at: Utc::now(),
                finished_at: None,
                base_domain: base_domain.to_string(),
                error: String::new(),
            }),
            kind,
            app: app.to_string(),
            request,
            values,
            datasets,
            env,
            pin,
            result: Mutex::new(None),
        });
        let snapshot = job.snapshot();
        Self::add_locked(&mut inner, job.clone());
        drop(inner);

        let notifier = self.notifier.lock().unwrap().clone();
        let manager_for_task = self.clone();
        let job_for_task = job.clone();
        tokio::spawn(async move {
            run_job(manager_for_task, job_for_task, manager, notifier).await;
        });
        Ok(snapshot)
    }
}

async fn run_job(
    _manager_handle: Arc<AppJobManager>,
    job: Arc<AppJob>,
    manager: Option<Arc<crate::apps::Manager>>,
    notifier: Option<FailureNotifier>,
) {
    let progress = {
        let job = job.clone();
        move |stage: &str, message: &str| job.set_stage(stage, message)
    };
    let progress_ref: Option<&crate::apps::ProgressFn> = Some(&progress);

    let Some(manager) = manager else {
        let err = "app management is not available".to_string();
        job.finish(JobState::Failed, err.clone(), None);
        notify_failure(notifier.as_ref(), &job, &err).await;
        return;
    };

    let outcome: Result<Option<View>, String> = match job.kind {
        JobKind::Install => {
            let req = job.request.clone().unwrap_or_default();
            manager.install(req, progress_ref).await.map(Some)
        }
        JobKind::Upgrade => manager
            .upgrade(
                &job.app,
                job.values.as_ref(),
                job.datasets.as_deref(),
                job.env.as_deref(),
                &job.pin,
                progress_ref,
            )
            .await
            .map(Some),
        JobKind::Uninstall => manager
            .uninstall(&job.app, progress_ref)
            .await
            .map(|_| None),
    };

    match outcome {
        Ok(view) => job.finish(JobState::Succeeded, String::new(), view),
        Err(e) => {
            job.finish(JobState::Failed, e.clone(), None);
            notify_failure(notifier.as_ref(), &job, &e).await;
        }
    }
}

/// Report a terminal job failure through the wired notifier, if any.
async fn notify_failure(notifier: Option<&FailureNotifier>, job: &AppJob, error: &str) {
    let Some(notifier) = notifier else { return };
    let kind = match job.kind {
        JobKind::Install => "app install",
        JobKind::Upgrade => "app upgrade",
        JobKind::Uninstall => "app uninstall",
    };
    notifier(kind.to_string(), job.app.clone(), error.to_string()).await;
}

/// A short random hex job id.
fn random_job_id() -> String {
    let mut buf = [0u8; 16];
    if getrandom::fill(&mut buf).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("job-{nanos:x}");
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_job(manager: &Arc<AppJobManager>, app: &str) -> Arc<AppJob> {
        let job = Arc::new(AppJob {
            public: Mutex::new(JobPublic {
                id: random_job_id(),
                kind: JobKind::Install,
                app: app.into(),
                state: JobState::Running,
                stage: JobStage::Preparing,
                message: String::new(),
                started_at: Utc::now(),
                finished_at: None,
                base_domain: String::new(),
                error: String::new(),
            }),
            kind: JobKind::Install,
            app: app.into(),
            request: None,
            values: None,
            datasets: None,
            env: None,
            pin: ChartPin::default(),
            result: Mutex::new(None),
        });
        manager.add(job.clone());
        job
    }

    #[test]
    fn conflicting_detects_a_running_job() {
        let m = Arc::new(AppJobManager::new());
        let _j = running_job(&m, "nginx");
        assert!(m.conflicting("nginx").is_some());
        assert!(m.conflicting("other").is_none());
    }

    #[test]
    fn list_preserves_enqueue_order() {
        let m = Arc::new(AppJobManager::new());
        let a = running_job(&m, "a");
        let b = running_job(&m, "b");
        let ids: Vec<String> = m.list().into_iter().map(|j| j.id).collect();
        assert_eq!(ids, vec![a.snapshot().id, b.snapshot().id]);
    }
}
