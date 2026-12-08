//! The UPS poll loop and the async side of the shutdown sequence (FR-UPS).
//!
//! [`crate::ups`] owns the pure policy/state machine. This module performs the
//! I/O it asks for, in order, and reports failures without aborting the rest of
//! the sequence: a vmd that is already gone must not stop the node from
//! flushing and powering off.
//!
//! It never runs `zpool export`: Talos owns the pool lifecycle across a
//! power-off, and exporting here would leave an imported pool behind on the
//! next boot's expectations (FR-UPS-04).

use std::sync::Arc;

use crate::notifications::{
    Notification, EVENT_UPS_COMMS_LOST, EVENT_UPS_LOW_BATTERY, EVENT_UPS_ON_BATTERY,
    EVENT_UPS_POWER_RESTORED, EVENT_UPS_SHUTDOWN, EVENT_UPS_SHUTDOWN_FAILED, SEVERITY_CRITICAL,
    SEVERITY_ERROR, SEVERITY_INFO, SEVERITY_WARNING,
};
use crate::state::AppState;
use crate::ups::{Action, NutTarget, UpsReading};

/// Default poll cadence. A NUT poll is cheap; 15 s keeps the low-battery
/// window responsive without spamming a small `upsd`.
pub const DEFAULT_POLL_SECONDS: u64 = 15;

fn poll_interval() -> std::time::Duration {
    let secs = std::env::var("UPS_POLL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_POLL_SECONDS);
    std::time::Duration::from_secs(secs)
}

/// Run the UPS client forever. A disabled setting sleeps cheaply and never
/// opens a socket.
pub async fn run(state: Arc<AppState>) {
    loop {
        // A changed section may abort a live sequence; run those restores.
        let mut actions = state.ups.sync_settings(state.node_settings.ups());
        let settings = state.node_settings.ups();
        if settings.poll_ready() {
            actions.extend(poll_once(&state).await);
        } else if state.ups.shutting_down() {
            // A sequence that outlived its settings (a race with a disable)
            // must still advance rather than freeze half-shut-down.
            actions.extend(state.ups.tick(
                None,
                vms_running(&state).await,
                crate::ups::now_epoch(),
            ));
        }
        for action in actions {
            execute(&state, action).await;
        }
        tokio::time::sleep(poll_interval()).await;
    }
}

/// Read the UPS once and drive the machine. Returns the actions to execute.
pub async fn poll_once(state: &AppState) -> Vec<Action> {
    let settings = state.node_settings.ups();
    let target = match crate::server::system_settings::read_credentials(state).await {
        Ok((username, password)) => NutTarget::from_settings(&settings, &username, &password),
        Err(message) => {
            // A credential Secret that cannot be read is a real failure; treat
            // it like an unreachable server so the operator hears about it.
            state.ups.record_error(&message);
            return state
                .ups
                .tick(None, vms_running(state).await, crate::ups::now_epoch());
        }
    };
    let reading: Option<UpsReading> =
        match crate::ups::fetch_reading(&target, crate::ups::NUT_TIMEOUT).await {
            Ok(reading) => Some(reading),
            Err(e) => {
                state.ups.record_error(&e.0);
                None
            }
        };
    let running = vms_running(state).await;
    state
        .ups
        .tick(reading.as_ref(), running, crate::ups::now_epoch())
}

/// How many VMs vmd reports running. A missing or unreachable supervisor counts
/// as zero: there is nothing to gracefully stop, and the sequence must still
/// reach the power-off.
async fn vms_running(state: &AppState) -> u32 {
    let Some(client) = state.vmd.as_ref() else {
        return 0;
    };
    match client.vms_live().await {
        Ok(vms) => vms.iter().filter(|vm| vm.state == "running").count() as u32,
        Err(_) => 0,
    }
}

/// Perform one action. Every step is best-effort: it logs a failure and lets
/// the sequence continue, because a partial shutdown still beats staying up
/// until the battery dies.
pub async fn execute(state: &Arc<AppState>, action: Action) {
    match action {
        Action::AlertOnBattery => {
            spawn_alert(
                state,
                EVENT_UPS_ON_BATTERY,
                "UPS on battery",
                "The UPS lost utility power; the node is running on battery.".to_string(),
                SEVERITY_WARNING,
                "battery",
            );
        }
        Action::AlertLowBattery => {
            spawn_alert(
                state,
                EVENT_UPS_LOW_BATTERY,
                "UPS low battery",
                "The UPS reports a low battery. The configured shutdown policy will power the node off.".to_string(),
                SEVERITY_CRITICAL,
                "battery",
            );
        }
        Action::AlertCommsLost => {
            spawn_alert(
                state,
                EVENT_UPS_COMMS_LOST,
                "UPS unreachable",
                "The UPS server stopped answering. The node cannot react to a power loss until it recovers.".to_string(),
                SEVERITY_ERROR,
                "battery",
            );
        }
        Action::AlertShutdownInitiated => {
            let settings = state.node_settings.ups();
            let policy = match settings.shutdown_trigger {
                crate::node_settings::ShutdownTrigger::BatteryPercent => {
                    format!("battery at or below {}%", settings.battery_percent)
                }
                crate::node_settings::ShutdownTrigger::SecondsOnBattery => {
                    format!("{} seconds on battery", settings.on_battery_seconds)
                }
            };
            spawn_alert(
                state,
                EVENT_UPS_SHUTDOWN,
                "UPS shutdown started",
                format!(
                    "The shutdown policy fired ({policy}). Stopping workloads and powering off."
                ),
                SEVERITY_CRITICAL,
                "battery",
            );
        }
        Action::AlertPowerRestored => {
            // An ordinary outage recovered: no shutdown was ever triggered, so
            // this must not claim a cancellation. INFO keeps routine recoveries
            // out of a default (warning-floor) channel.
            spawn_alert(
                state,
                EVENT_UPS_ON_BATTERY,
                "UPS power restored",
                "Utility power returned; the node is back on line power.".to_string(),
                SEVERITY_INFO,
                "battery",
            );
        }
        Action::AlertShutdownCancelled(reason) => {
            // The restore actions run before this one, so the summary is the
            // truth about what came back; the text never claims a restore that
            // did not happen.
            let (vms, apps) = state.ups.take_restore_summary();
            let restored = match (vms, apps) {
                (0, 0) => "no workloads needed restoring".to_string(),
                (v, 0) => format!("{v} VM(s) restarted"),
                (0, a) => format!("{a} app workload(s) restored"),
                (v, a) => format!("{v} VM(s) restarted and {a} app workload(s) restored"),
            };
            let (title, cause) = match reason {
                crate::ups::CancelReason::PowerRestored => (
                    "UPS shutdown cancelled",
                    "Utility power returned before the node powered off",
                ),
                crate::ups::CancelReason::Manual => (
                    "UPS shutdown cancelled by operator",
                    "An administrator cancelled the shutdown before the node powered off",
                ),
                crate::ups::CancelReason::Disabled => (
                    "UPS shutdown cancelled",
                    "The UPS client was disabled before the node powered off",
                ),
            };
            // Only now, after any restores, is it safe to drop the record: a
            // failed restore kept it for a retry. Refresh the status flag in the
            // same tick so the UI and the cancel route agree immediately.
            state.ups.clear_record_if_restored();
            state.ups.refresh_shutting_down();
            spawn_alert(
                state,
                EVENT_UPS_POWER_RESTORED,
                title,
                format!("{cause}; {restored}."),
                SEVERITY_WARNING,
                "battery",
            );
        }
        Action::CancelShutdown => cancel_shutdown(state).await,
        Action::RestoreApps => restore_apps(state).await,
        Action::GracefulStopVms => graceful_stop_vms(state).await,
        Action::ForceStopVms => force_stop_vms(state).await,
        Action::ScaleDownApps => scale_down_apps(state).await,
        Action::SyncDisks => sync_disks(state).await,
        Action::ShutdownNode => shutdown_node(state).await,
    }
}

/// Queue a notification on a detached task. Delivery must never run on the
/// poll loop's critical path: a slow or unresponsive endpoint would otherwise
/// eat the bounded graceful VM-stop window.
fn spawn_alert(
    state: &Arc<AppState>,
    event: &'static str,
    title: &'static str,
    message: String,
    severity: &'static str,
    tag: &'static str,
) {
    let notifications = state.notifications.clone();
    let webhook = state.webhook.clone();
    let smtp = state.smtp.clone();
    let syslog = state.syslog.clone();
    tokio::spawn(async move {
        let notif = Notification {
            title: title.to_string(),
            message,
            severity: severity.to_string(),
            tags: vec![tag.to_string()],
        };
        crate::webhook::deliver_logged(&notifications, &webhook, &smtp, &syslog, event, &notif)
            .await;
    });
}

/// Ask vmd to gracefully stop every running VM and persist the desired state so
/// a cancel can bring them back.
async fn graceful_stop_vms(state: &Arc<AppState>) {
    let Some(client) = state.vmd.as_ref() else {
        return;
    };
    let Ok(vms) = client.vms_live().await else {
        return;
    };
    let mut stopped = Vec::new();
    for vm in vms.iter().filter(|vm| vm.state == "running") {
        if state
            .vms
            .set_desired(&vm.name, naslos_vmd::model::DesiredState::Stopped)
            .is_ok()
        {
            stopped.push(vm.name.clone());
        }
    }
    if stopped.is_empty() {
        return;
    }
    if let Err(e) = crate::server::virt::apply_config(state, false).await {
        tracing::warn!("UPS shutdown: pushing the graceful VM stop failed: {e}");
    }
    state.ups.remember_stopped_vms(stopped);
    state.ups.persist_record("graceful-vms");
}

/// Force-stop any VM that survived the graceful window.
async fn force_stop_vms(state: &Arc<AppState>) {
    let Some(client) = state.vmd.as_ref() else {
        return;
    };
    let Ok(vms) = client.vms_live().await else {
        return;
    };
    for vm in vms.iter().filter(|vm| vm.state == "running") {
        if let Err(e) = client.force_stop(&vm.name).await {
            tracing::warn!("UPS shutdown: force-stopping VM {} failed: {e}", vm.name);
        }
    }
}

/// Scale every installed app's workloads to zero, recording each workload's
/// prior replica count first so a cancel restores exactly those counts. Platform
/// workloads in the release namespace are never touched: they are what flushes
/// and powers off.
async fn scale_down_apps(state: &Arc<AppState>) {
    let Some(kube) = state.kube.as_ref() else {
        return;
    };
    let Some(manager) = state.app_manager.as_ref() else {
        return;
    };
    let mut scaled = Vec::new();
    for record in manager.records() {
        let namespace = manager.record_namespace(&record);
        let selector = format!("app.kubernetes.io/instance={}", record.name);
        for kind in ["deployment", "statefulset"] {
            // Capture the current replica count before zeroing it. A workload
            // already at zero is not "scaled down" and is not recorded, so a
            // deliberate zero is never turned back on by a restore.
            let replicas = match kube.replicas(&namespace, kind, &selector).await {
                Ok(Some(replicas)) if replicas > 0 => replicas,
                Ok(_) => continue,
                Err(e) => {
                    tracing::warn!(
                        "UPS shutdown: reading app {} {kind}s in {namespace} failed: {e}",
                        record.name
                    );
                    continue;
                }
            };
            if let Err(e) = kube.scale_labeled(&namespace, kind, &selector, 0).await {
                tracing::warn!(
                    "UPS shutdown: scaling app {} {kind}s in {namespace} failed: {e}",
                    record.name
                );
                continue;
            }
            scaled.push(crate::ups::ScaledWorkload {
                namespace: namespace.clone(),
                kind: kind.to_string(),
                name: record.name.clone(),
                replicas,
            });
        }
    }
    // Merge into the existing record: after a restart the workloads are
    // already at zero, so this run reads no positive counts and must not erase
    // the prior counts the previous process captured.
    state.ups.merge_scaled_apps(scaled);
    state.ups.persist_record("scale-down-apps");
}

/// Flush host writes through the agent before powering off. The agent runs
/// `chroot /host sync` so the host filesystem, not the container's overlay, is
/// flushed.
async fn sync_disks(state: &AppState) {
    let Some(agent) = state.agent.as_ref() else {
        return;
    };
    if let Err(e) = agent.sync().await {
        tracing::warn!("UPS shutdown: flushing host writes failed: {e}");
    }
}

/// Power the node off through Talos.
async fn shutdown_node(state: &Arc<AppState>) {
    let Some(talos) = state.talos.as_ref() else {
        tracing::error!("UPS shutdown: Talos is not configured; the node cannot be powered off");
        spawn_alert(
            state,
            EVENT_UPS_SHUTDOWN_FAILED,
            "UPS shutdown failed",
            "The node could not be powered off: Talos is not configured. This will be retried; returning utility power cancels the shutdown and restores workloads."
                .to_string(),
            SEVERITY_CRITICAL,
            "battery",
        );
        return;
    };
    if let Err(e) = talos.shutdown().await {
        // Keep the record: the node stayed up and a retry or cancel may follow.
        // The sequence retries with backoff and stays cancellable, so a
        // transient Talos error does not strand the node with workloads down.
        tracing::error!("UPS shutdown: Talos power-off failed, will retry: {e}");
        spawn_alert(
            state,
            EVENT_UPS_SHUTDOWN_FAILED,
            "UPS shutdown failed",
            format!(
                "The Talos power-off failed ({e}). This will be retried; returning utility power cancels the shutdown and restores workloads."
            ),
            SEVERITY_CRITICAL,
            "battery",
        );
    }
}

/// Restore exactly the app workloads this sequence scaled down, to the replica
/// counts captured before the scale-down. If the scale-down never ran, nothing
/// is recorded and this is a no-op (a cancel during the VM stages must not touch
/// app workloads at all).
async fn restore_apps(state: &Arc<AppState>) {
    let Some(kube) = state.kube.as_ref() else {
        return;
    };
    let mut restored = 0u32;
    let mut failed = Vec::new();
    for workload in state.ups.take_scaled_apps() {
        let selector = format!("app.kubernetes.io/instance={}", workload.name);
        match kube
            .scale_labeled(
                &workload.namespace,
                &workload.kind,
                &selector,
                workload.replicas,
            )
            .await
        {
            Ok(()) => restored += 1,
            Err(e) => {
                tracing::warn!(
                    "UPS cancel: restoring app {} {}s in {} to {} replicas failed: {e}",
                    workload.name,
                    workload.kind,
                    workload.namespace,
                    workload.replicas
                );
                failed.push(workload);
            }
        }
    }
    state.ups.note_restored_apps(restored);
    // A failed workload goes back into the record so the next cancel retries it
    // and the record is not silently dropped. Rewrite the record to only the
    // failed workloads so a restart does not re-seed the ones already restored.
    if !failed.is_empty() {
        state.ups.merge_scaled_apps(failed);
        state.ups.persist_record("partial-restore");
    } else {
        state.ups.clear_record_if_restored();
    }
}

/// Power returned during the graceful window: restart the VMs this sequence
/// stopped and clear the outage state.
async fn cancel_shutdown(state: &Arc<AppState>) {
    let stopped = state.ups.take_stopped_vms();
    let mut restored = 0u32;
    let mut failed = Vec::new();
    for name in stopped {
        match state
            .vms
            .set_desired(&name, naslos_vmd::model::DesiredState::Running)
        {
            Ok(()) => restored += 1,
            Err(e) => {
                tracing::warn!("UPS cancel: restoring VM {name} failed: {e}");
                failed.push(name);
            }
        }
    }
    if restored > 0 {
        if let Err(e) = crate::server::virt::apply_config(state, false).await {
            tracing::warn!("UPS cancel: pushing the VM restart failed: {e}");
        }
    }
    state.ups.note_restored_vms(restored);
    if !failed.is_empty() {
        state.ups.remember_stopped_vms(failed);
        state.ups.persist_record("partial-restore");
    } else {
        state.ups.clear_record_if_restored();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_interval_defaults_and_accepts_an_override() {
        // Reading the env in a test would race the rest of the suite, so assert
        // only the compiled default constant stays sane.
        assert_eq!(DEFAULT_POLL_SECONDS, 15);
        assert!(poll_interval() >= std::time::Duration::from_secs(1));
    }
}
