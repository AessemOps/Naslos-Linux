//! A small Kubernetes client over the bundled `kubectl` CLI (port of the
//! client-go dynamic/typed calls the reconcilers need).
//!
//! Consistent with the plan's bundled-CLI decision for helm/talosctl: rather
//! than pull in kube-rs, drive `kubectl` with `-o json` and reuse the
//! in-cluster kubeconfig the helm adapter builds.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// A DNS-1123 subdomain (what Kubernetes accepts for a Secret name).
pub fn is_dns1123_subdomain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    .unwrap_or(false)
                && label
                    .chars()
                    .last()
                    .map(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    .unwrap_or(false)
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// Operator-supplied Secret names must be a DNS-1123 subdomain and stay in the
/// Naslos namespace convention; anything else is a path to another app's
/// Secret (SEC-2026-D12).
pub fn validate_credentials_secret(name: &str) -> Result<(), String> {
    if !is_dns1123_subdomain(name) {
        return Err(format!("invalid Secret name {name:?}"));
    }
    if !name.starts_with("naslos-") {
        return Err(format!("Secret name {name:?} must start with \"naslos-\""));
    }
    Ok(())
}

/// A `kubectl`-backed Kubernetes client.
pub struct Client {
    binary: String,
    kubeconfig: Option<PathBuf>,
    /// The default namespace for namespaced resources.
    pub namespace: String,
}

impl Client {
    pub fn new(namespace: &str) -> Self {
        Self::with_binary(
            std::env::var("KUBECTL_BIN").unwrap_or_else(|_| "kubectl".to_string()),
            namespace,
        )
    }

    /// Build a client with an explicit kubectl binary (used by fake clients).
    pub fn with_binary(binary: impl Into<String>, namespace: &str) -> Self {
        Self {
            binary: binary.into(),
            kubeconfig: crate::helm::resolve_api_kubeconfig(),
            namespace: namespace.to_string(),
        }
    }

    fn base_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(kc) = &self.kubeconfig {
            args.push("--kubeconfig".into());
            args.push(kc.display().to_string());
        }
        args
    }

    async fn run(&self, args: &[String], stdin: Option<String>) -> Result<String, String> {
        self.run_with_timeout(args, stdin, Duration::from_secs(60))
            .await
    }

    async fn run_with_timeout(
        &self,
        args: &[String],
        stdin: Option<String>,
        timeout: Duration,
    ) -> Result<String, String> {
        let mut full = self.base_args();
        full.extend(args.iter().cloned());

        let mut cmd = tokio::process::Command::new(&self.binary);
        crate::proc::scrub(&mut cmd);
        cmd.kill_on_drop(true);
        cmd.args(&full);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }

        let mut child = cmd.spawn().map_err(|e| format!("running kubectl: {e}"))?;
        if let Some(data) = stdin {
            use tokio::io::AsyncWriteExt;
            if let Some(mut si) = child.stdin.take() {
                si.write_all(data.as_bytes())
                    .await
                    .map_err(|e| format!("writing to kubectl stdin: {e}"))?;
                let _ = si.shutdown().await;
            }
        }

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| "kubectl: timed out".to_string())?
            .map_err(|e| format!("kubectl: {e}"))?;

        if !output.status.success() {
            return Err(format!(
                "kubectl {}: {}",
                args.first().cloned().unwrap_or_default(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Server-side apply one object (JSON) with the naslos field manager.
    pub async fn apply(&self, object: &serde_json::Value) -> Result<(), String> {
        let data = serde_json::to_string(object).map_err(|e| e.to_string())?;
        self.run(
            &[
                "apply".into(),
                "-f".into(),
                "-".into(),
                "--server-side".into(),
                "--field-manager".into(),
                "naslos-api".into(),
            ],
            Some(data),
        )
        .await
        .map(|_| ())
    }

    /// Create one object (JSON), failing when it already exists. Used where an
    /// upsert would overwrite someone else's object (the replica key Secret).
    pub async fn create(&self, object: &serde_json::Value) -> Result<(), String> {
        let data = serde_json::to_string(object).map_err(|e| e.to_string())?;
        self.run(&["create".into(), "-f".into(), "-".into()], Some(data))
            .await
            .map(|_| ())
    }

    /// Delete a resource, ignoring a missing one.
    pub async fn delete(&self, kind: &str, name: &str, namespace: &str) -> Result<(), String> {
        self.run(
            &[
                "delete".into(),
                kind.into(),
                name.into(),
                "-n".into(),
                namespace.into(),
                "--ignore-not-found".into(),
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    /// Fetch a resource as JSON; `Ok(None)` when it does not exist.
    pub async fn get_json(
        &self,
        kind: &str,
        name: &str,
        namespace: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        match self
            .run(
                &[
                    "get".into(),
                    kind.into(),
                    name.into(),
                    "-n".into(),
                    namespace.into(),
                    "-o".into(),
                    "json".into(),
                ],
                None,
            )
            .await
        {
            Ok(out) => Ok(serde_json::from_str(out.trim()).ok()),
            Err(e) if e.contains("NotFound") || e.contains("not found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// List resources as JSON (a `kubectl get ... -o json` items array).
    pub async fn list_json(
        &self,
        kind: &str,
        namespace: &str,
        selector: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let mut args = vec![
            "get".to_string(),
            kind.to_string(),
            "-n".to_string(),
            namespace.to_string(),
            "-o".to_string(),
            "json".to_string(),
        ];
        if let Some(sel) = selector {
            args.push("-l".into());
            args.push(sel.into());
        }
        let out = self.run(&args, None).await?;
        serde_json::from_str(out.trim()).map_err(|e| format!("parsing kubectl output: {e}"))
    }

    /// Delete a pod so its controller recreates it (Authelia restart).
    pub async fn delete_pod(&self, name: &str, namespace: &str) -> Result<(), String> {
        self.delete("pod", name, namespace).await
    }

    /// Roll a workload (e.g. the Cilium DaemonSet after an MTU change). `kind`
    /// is a literal supplied by the caller, never operator input.
    pub async fn rollout_restart(
        &self,
        namespace: &str,
        kind: &str,
        name: &str,
    ) -> Result<(), String> {
        self.run(
            &[
                "rollout".into(),
                "restart".into(),
                format!("{kind}/{name}"),
                "-n".into(),
                namespace.into(),
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    /// Wait for a workload rollout to finish. The `kubectl` process timeout is
    /// slightly longer than the rollout timeout so the CLI can report the
    /// failure instead of being killed.
    pub async fn rollout_status(
        &self,
        namespace: &str,
        kind: &str,
        name: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let seconds = timeout.as_secs().max(1);
        self.run_with_timeout(
            &[
                "rollout".into(),
                "status".into(),
                format!("{kind}/{name}"),
                "-n".into(),
                namespace.into(),
                "--timeout".into(),
                format!("{seconds}s"),
            ],
            None,
            timeout + Duration::from_secs(10),
        )
        .await
        .map(|_| ())
    }

    /// Merge-patch a resource (used for the SSO ConfigMap's `data` keys, so the
    /// chart's ownership of other fields is untouched).
    pub async fn patch_merge(
        &self,
        kind: &str,
        name: &str,
        namespace: &str,
        patch: &serde_json::Value,
    ) -> Result<(), String> {
        let data = serde_json::to_string(patch).map_err(|e| e.to_string())?;
        self.run(
            &[
                "patch".into(),
                kind.into(),
                name.into(),
                "-n".into(),
                namespace.into(),
                "--type".into(),
                "merge".into(),
                "-p".into(),
                data,
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    /// Strategic-merge-patch a resource. Unlike a merge patch this merges the
    /// container list by name, which is what the app image re-pull needs.
    pub async fn patch_strategic(
        &self,
        kind: &str,
        name: &str,
        namespace: &str,
        patch: &serde_json::Value,
    ) -> Result<(), String> {
        let data = serde_json::to_string(patch).map_err(|e| e.to_string())?;
        self.run(
            &[
                "patch".into(),
                kind.into(),
                name.into(),
                "-n".into(),
                namespace.into(),
                "--type".into(),
                "strategic".into(),
                "-p".into(),
                data,
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    /// Scale a labelled workload set to `replicas` (FR-UPS-04 app scale-down).
    /// Uses `kubectl scale --current-replicas`-free form: every matched object
    /// is set explicitly, and a missing kind or an empty match is not an error
    /// (the app may be chart-managed or already gone).
    pub async fn scale_labeled(
        &self,
        namespace: &str,
        kind: &str,
        selector: &str,
        replicas: u32,
    ) -> Result<(), String> {
        self.run(
            &[
                "scale".into(),
                kind.into(),
                "-n".into(),
                namespace.into(),
                "-l".into(),
                selector.into(),
                "--replicas".into(),
                replicas.to_string(),
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    /// The replica count of the first workload matching a label selector, or
    /// `None` when none matches. Used by the UPS scale-down to record the
    /// prior count for a faithful restore.
    pub async fn replicas(
        &self,
        namespace: &str,
        kind: &str,
        selector: &str,
    ) -> Result<Option<u32>, String> {
        let out = self
            .run(
                &[
                    "get".into(),
                    kind.into(),
                    "-n".into(),
                    namespace.into(),
                    "-l".into(),
                    selector.into(),
                    "-o".into(),
                    "jsonpath={.items[*].spec.replicas}".into(),
                ],
                None,
            )
            .await?;
        // Any workload with replicas > 0 means the set is running; take the max
        // so a multi-workload app restores its largest prior count.
        Ok(out
            .split_whitespace()
            .filter_map(|v| v.parse::<u32>().ok())
            .max())
    }

    /// Write a Secret's string data (server-side apply).
    pub async fn write_secret(
        &self,
        namespace: &str,
        name: &str,
        data: &std::collections::HashMap<String, String>,
    ) -> Result<(), String> {
        let object = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": name, "namespace": namespace },
            "type": "Opaque",
            "stringData": data,
        });
        self.apply(&object).await
    }
}

/// Whether the cert-manager Certificate CRD is present (best-effort probe).
pub async fn cert_manager_available(client: &Client) -> bool {
    client
        .run(
            &[
                "get".into(),
                "crds".into(),
                "certificates.cert-manager.io".into(),
                "-o".into(),
                "name".into(),
            ],
            None,
        )
        .await
        .is_ok()
}

impl Client {
    /// List a cluster-scoped resource (no `-n`).
    pub async fn list_cluster(&self, kind: &str) -> Result<serde_json::Value, String> {
        let out = self
            .run(
                &["get".into(), kind.into(), "-o".into(), "json".into()],
                None,
            )
            .await?;
        serde_json::from_str(out.trim()).map_err(|e| format!("parsing kubectl output: {e}"))
    }

    /// The API server's `gitVersion` (for the System page).
    pub async fn server_version(&self) -> Result<String, String> {
        let out = self
            .run(&["version".into(), "-o".into(), "json".into()], None)
            .await?;
        let value: serde_json::Value = serde_json::from_str(out.trim())
            .map_err(|e| format!("parsing kubectl version: {e}"))?;
        value
            .pointer("/serverVersion/gitVersion")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| "kubectl version returned no serverVersion.gitVersion".to_string())
    }

    /// Tail one pod's log (the upgrader Job's progress).
    pub async fn pod_logs(&self, namespace: &str, pod: &str, tail: u32) -> Result<String, String> {
        self.run(
            &[
                "logs".into(),
                pod.into(),
                "-n".into(),
                namespace.into(),
                "--tail".into(),
                tail.to_string(),
            ],
            None,
        )
        .await
    }

    /// Fetch a raw API-server path through `kubectl get --raw` (the kubelet
    /// proxy paths in `app_usage`). Callers must validate any name they
    /// interpolate into `path`; node names are DNS-1123 subdomains.
    pub async fn get_raw(&self, path: &str) -> Result<String, String> {
        if !path.starts_with('/')
            || path.contains("..")
            || path.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid raw API path {path:?}"));
        }
        self.run(&["get".into(), "--raw".into(), path.to_string()], None)
            .await
    }

    /// List pods in one namespace, or across every namespace when empty.
    pub async fn list_pods(&self, namespace: &str) -> Result<serde_json::Value, String> {
        if namespace.is_empty() {
            let out = self
                .run(
                    &[
                        "get".into(),
                        "pods".into(),
                        "-A".into(),
                        "-o".into(),
                        "json".into(),
                    ],
                    None,
                )
                .await?;
            return serde_json::from_str(out.trim())
                .map_err(|e| format!("parsing kubectl output: {e}"));
        }
        self.list_json("pods", namespace, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_args_include_kubeconfig_when_present() {
        let c = Client {
            binary: "kubectl".into(),
            kubeconfig: Some(PathBuf::from("/tmp/kc")),
            namespace: "naslos".into(),
        };
        assert_eq!(
            c.base_args(),
            vec!["--kubeconfig".to_string(), "/tmp/kc".to_string()]
        );
    }

    #[test]
    fn base_args_empty_without_kubeconfig() {
        let c = Client {
            binary: "kubectl".into(),
            kubeconfig: None,
            namespace: "naslos".into(),
        };
        assert!(c.base_args().is_empty());
    }

    #[tokio::test]
    async fn raw_paths_are_validated_before_running_kubectl() {
        let c = Client {
            binary: "kubectl".into(),
            kubeconfig: None,
            namespace: "naslos".into(),
        };
        assert!(c.get_raw("api/v1/nodes").await.is_err());
        assert!(c.get_raw("/api/v1/nodes/a b").await.is_err());
        assert!(c.get_raw("/api/../v1/nodes").await.is_err());
    }

    #[test]
    fn secret_names_are_strict_and_namespaced_by_convention() {
        assert!(validate_credentials_secret("naslos-ddns-home").is_ok());
        assert!(validate_credentials_secret("../other").is_err());
        assert!(validate_credentials_secret("my-app-secret").is_err());
        assert!(is_dns1123_subdomain("a.b-c"));
        assert!(!is_dns1123_subdomain("Upper"));
    }
}
