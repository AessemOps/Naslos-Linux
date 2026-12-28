//! NetBird enrolment API route test (FR-NB, package N2).
//!
//! Drives the real `TalosClient` and `kube::Client` against shell stubs so the
//! key custody guarantees are exercised end to end: the setup key never appears
//! on argv, in the audit log or in a response, the patch file is 0600 inside a
//! 0700 directory and removed right after apply, the Secret lands in
//! `naslos-keys`, and the guarded apply drops the key after `wt0` appears.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use naslos_api::kube::Client as KubeClient;
use naslos_api::remote_access::{self, KubeKeyStore, Node};
use naslos_api::server::build_router;
use naslos_api::state::{AppState, Cidr};
use naslos_api::talos::TalosClient;
use serde_json::Value;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";
const KEY: &str = "A1b2-c3d4-e5f6-g7h8";
const KEYS_NS: &str = "naslos-keys";

const MACHINE_CONFIG: &str = r#"apiVersion: v1alpha1
kind: HostnameConfig
auto: stable
---
machine:
  certSANs:
    - 10.0.0.9
"#;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn save(names: &[&'static str]) -> Self {
        Self {
            saved: names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn write_executable(path: &std::path::Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

fn talos_stub(path: &std::path::Path, state: &std::path::Path) {
    let script = format!(
        "#!/bin/sh\n\
         state='{state}'\n\
         all=\" $* \"\n\
         printf '%s\\n' \"$*\" >> \"$state/talos.argv.log\"\n\
         case \"$all\" in\n\
           *\" get machineconfig \"*) cat \"$state/machineconfig.yaml\"; exit 0 ;;\n\
           *\" get svc \"*) cat \"$state/services.json\"; exit 0 ;;\n\
           *\" get addresses \"*) cat \"$state/addresses.json\"; exit 0 ;;\n\
         esac\n\
         patch=\"\"; file=\"\"; mode=\"\"; prev=\"\"\n\
         for a in \"$@\"; do\n\
           case \"$prev\" in\n\
             --patch) patch=\"${{a#@}}\" ;;\n\
             --file) file=\"$a\" ;;\n\
             --mode) mode=\"$a\" ;;\n\
           esac\n\
           prev=\"$a\"\n\
         done\n\
         if [ -n \"$patch\" ]; then\n\
           n=$(cat \"$state/patch.count\" 2>/dev/null || echo 0)\n\
           n=$((n + 1)); echo \"$n\" > \"$state/patch.count\"\n\
           cp \"$patch\" \"$state/patch-$n.yaml\"\n\
           pmode=$(stat -c %a \"$patch\")\n\
           dpath=$(dirname \"$patch\")\n\
           dmode=$(stat -c %a \"$dpath\")\n\
           printf '%s|%s|%s|%s|%s\\n' \"$patch\" \"$pmode\" \"$dmode\" \"$dpath\" \"$mode\" >> \"$state/patch.log\"\n\
           printf '%s\\n' \"$mode\" >> \"$state/patch.modes\"\n\
           echo applied\n\
           exit 0\n\
         fi\n\
         if [ -n \"$file\" ]; then\n\
           n=$(cat \"$state/replaced.count\" 2>/dev/null || echo 0)\n\
           n=$((n + 1)); echo \"$n\" > \"$state/replaced.count\"\n\
           cp \"$file\" \"$state/replaced-$n.yaml\"\n\
           printf '%s\\n' \"$mode\" >> \"$state/replaced.modes\"\n\
           echo applied\n\
           exit 0\n\
         fi\n\
         echo '{{}}'\n\
         exit 0\n",
        state = state.display()
    );
    write_executable(path, &script);
}

fn kubectl_stub(path: &std::path::Path, state: &std::path::Path) {
    let script = format!(
        "#!/bin/sh\n\
         state='{state}'\n\
         all=\" $* \"\n\
         printf '%s\\n' \"$*\" >> \"$state/kubectl.argv.log\"\n\
         case \"$all\" in\n\
           *\" apply \"*)\n\
             payload=$(cat)\n\
             case \"$payload\" in\n\
               *'\"kind\":\"Secret\"'*) printf '%s' \"$payload\" > \"$state/secret.json\" ;;\n\
               *) printf '%s\\n' \"$payload\" >> \"$state/applied-objects.jsonl\" ;;\n\
             esac\n\
             echo '{{}}'; exit 0 ;;\n\
           *\" delete secret \"*) rm -f \"$state/secret.json\"; printf '%s\\n' \"$*\" >> \"$state/kubectl.deleted.log\"; echo '{{}}'; exit 0 ;;\n\
           *\" get secret \"*) if [ -f \"$state/secret.json\" ]; then cat \"$state/secret.json\"; exit 0; else echo 'Error from server (NotFound): secrets \"naslos-netbird-setup\" not found' >&2; exit 1; fi ;;\n\
         esac\n\
         echo '{{}}'\n\
         exit 0\n",
        state = state.display()
    );
    write_executable(path, &script);
}

fn request(method: Method, uri: &str, groups: &str, body: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 55555u16))))
        .header(naslos_api::auth::PROXY_SECRET_HEADER, SECRET)
        .header("Remote-User", "tester")
        .header("Remote-Groups", groups);
    if body.is_some() {
        builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
    }
    builder
        .body(Body::from(body.unwrap_or("").to_string()))
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> (StatusCode, String, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, text, value)
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn netbird_route_keeps_the_key_out_of_argv_audit_and_responses() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::save(&[
        "TALOSCTL_BIN",
        "TALOS_ENDPOINTS",
        "TALOS_NODES",
        "KUBECTL_BIN",
        "KUBECONFIG",
    ]);
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    talos_stub(&dir.path().join("talosctl"), &state_dir);
    kubectl_stub(&dir.path().join("kubectl"), &state_dir);
    std::fs::write(state_dir.join("machineconfig.yaml"), MACHINE_CONFIG).unwrap();
    std::fs::write(state_dir.join("services.json"), "").unwrap();
    std::fs::write(
        state_dir.join("addresses.json"),
        "{\"spec\":{\"linkName\":\"eth0\",\"address\":\"10.0.0.5/24\"}}\n",
    )
    .unwrap();

    std::env::set_var("TALOSCTL_BIN", dir.path().join("talosctl"));
    std::env::set_var("TALOS_ENDPOINTS", "10.0.0.1");
    std::env::set_var("TALOS_NODES", "10.0.0.1");
    std::env::set_var("KUBECTL_BIN", dir.path().join("kubectl"));
    std::env::remove_var("KUBECONFIG");

    let talos = Arc::new(TalosClient::from_env().expect("talos client"));
    let kube = Arc::new(KubeClient::new("naslos-apps"));
    let mut state = AppState::for_test(SECRET);
    state.trusted_cidrs = vec![Cidr::parse("127.0.0.1/32").unwrap()];
    state.talos = Some(talos.clone());
    state.kube = Some(kube.clone());
    state.remote_access = remote_access::Manager::new(
        talos as Arc<dyn Node>,
        Arc::new(KubeKeyStore::new(kube, KEYS_NS)),
        "",
    );
    let state = Arc::new(state);
    let app = build_router(state.clone());

    // Non-admin RBAC: 403 and no side effects.
    let response = app
        .clone()
        .oneshot(request(
            Method::PUT,
            "/api/remote-access/netbird",
            "naslos_users",
            Some(&format!("{{\"setupKey\":\"{KEY}\"}}")),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!state_dir.join("secret.json").exists());

    // Admin PUT: applies the guarded document, stores the key in the Secret
    // and returns only status (never the key).
    let response = app
        .clone()
        .oneshot(request(
            Method::PUT,
            "/api/remote-access/netbird",
            "naslos_admins",
            Some(&format!("{{\"setupKey\":\"{KEY}\"}}")),
        ))
        .await
        .unwrap();
    let (status, text, value) = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(value["enabled"], true);
    assert_eq!(value["setupKeyPending"], true);
    assert_eq!(value["cleanupFailed"], false);
    assert_eq!(value["serviceState"], "absent");
    assert_eq!(value["connected"], false);
    assert_eq!(value["managementUrl"], "https://api.netbird.io:443");
    assert!(
        !text.contains(KEY),
        "the response must never contain the key"
    );

    let response = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/api/system/settings",
            "naslos_admins",
            None,
        ))
        .await
        .unwrap();
    let (status, settings_text, settings) = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{settings_text}");
    assert_eq!(settings["remoteAccess"]["enabled"], true);
    assert_eq!(
        settings["remoteAccess"]["managementUrl"],
        "https://api.netbird.io:443"
    );
    assert!(settings["remoteAccess"]["lastApply"].is_string());
    assert!(
        !settings_text.contains(KEY),
        "GET /api/system/settings must not contain the key"
    );

    let secret: Value = serde_json::from_slice(
        &std::fs::read(state_dir.join("secret.json")).expect("the Secret was written"),
    )
    .unwrap();
    assert_eq!(secret["metadata"]["name"], "naslos-netbird-setup");
    assert_eq!(secret["metadata"]["namespace"], KEYS_NS);
    assert_eq!(secret["stringData"]["setupKey"], KEY);

    let patch_log = std::fs::read_to_string(state_dir.join("patch.log")).unwrap();
    let first = patch_log.lines().next().unwrap();
    let fields: Vec<&str> = first.split('|').collect();
    assert_eq!(fields.len(), 5, "{first}");
    assert_eq!(fields[1], "600", "patch file mode must be 0600");
    assert_eq!(fields[2], "700", "patch directory mode must be 0700");
    assert_eq!(fields[4], "try");
    let patch_path = std::path::Path::new(fields[0]);
    let patch_dir = std::path::Path::new(fields[3]);
    assert!(
        !patch_path.exists(),
        "the patch file must be deleted after apply"
    );
    assert!(!patch_dir.exists(), "the private patch dir must be removed");
    let first_patch = std::fs::read_to_string(state_dir.join("patch-1.yaml")).unwrap();
    assert!(first_patch.contains("NB_SETUP_KEY="));
    assert!(!first_patch.contains("NB_ADMIN_URL"));

    let talos_argv = std::fs::read_to_string(state_dir.join("talos.argv.log")).unwrap();
    assert!(!talos_argv.contains(KEY), "the key must never be on argv");
    assert!(
        talos_argv.contains("@/"),
        "talosctl reads the patch via @file"
    );
    let kubectl_argv = std::fs::read_to_string(state_dir.join("kubectl.argv.log")).unwrap();
    assert!(
        !kubectl_argv.contains(KEY),
        "the key must never be on kubectl argv"
    );

    // Simulate the peer coming up; the watchdog replaces the document to drop
    // the key and purges the Secret.
    std::fs::write(
        state_dir.join("services.json"),
        "{\"metadata\":{\"id\":\"ext-netbird\"},\"spec\":{\"running\":true,\"healthy\":true}}\n",
    )
    .unwrap();
    std::fs::write(
        state_dir.join("addresses.json"),
        "{\"spec\":{\"linkName\":\"wt0\",\"address\":\"100.64.7.9/16\"}}\n",
    )
    .unwrap();
    remote_access::tick(&state).await;

    let modes = std::fs::read_to_string(state_dir.join("patch.modes")).unwrap();
    let modes: Vec<&str> = modes.lines().collect();
    assert_eq!(modes, vec!["try", "no-reboot"]);
    let patch_log = std::fs::read_to_string(state_dir.join("patch.log")).unwrap();
    assert_eq!(patch_log.lines().count(), 2);
    for line in patch_log.lines() {
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields[1], "600");
        assert_eq!(fields[2], "700");
        assert!(!std::path::Path::new(fields[0]).exists());
        assert!(!std::path::Path::new(fields[3]).exists());
    }
    let replacement = std::fs::read_to_string(state_dir.join("patch-2.yaml")).unwrap();
    assert!(replacement.contains("$patch: delete"));
    assert!(replacement.contains("NB_LOG_LEVEL=info"));
    assert!(!replacement.contains("NB_SETUP_KEY"));
    assert!(
        !state_dir.join("secret.json").exists(),
        "the setup-key Secret must be purged after enrolment"
    );
    let deleted = std::fs::read_to_string(state_dir.join("kubectl.deleted.log")).unwrap();
    assert!(deleted.contains("naslos-netbird-setup"));
    // N3: the connected status with no managed domain rendered the raw-IP
    // dashboard rescue route, applied in the platform apps namespace.
    let applied =
        std::fs::read_to_string(state_dir.join("applied-objects.jsonl")).unwrap_or_default();
    assert!(
        applied.contains("naslos-remote-dashboard-ip"),
        "expected the raw-IP dashboard route to be applied: {applied}"
    );
    assert!(
        applied.contains("100.64.7.9"),
        "expected the raw-IP route Host to use the NetBird IP"
    );

    let response = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/api/remote-access/netbird",
            "naslos_admins",
            None,
        ))
        .await
        .unwrap();
    let (status, text, value) = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(value["serviceState"], "running");
    assert_eq!(value["netbirdIp"], "100.64.7.9");
    assert_eq!(value["connected"], true);
    assert_eq!(value["setupKeyPending"], false);
    assert_eq!(value["cleanupFailed"], false);
    assert!(!text.contains(KEY));

    // Simulate the applied document and service the stopping scenario.
    let applied = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_LOG_LEVEL=info\n"
    );
    std::fs::write(state_dir.join("machineconfig.yaml"), applied).unwrap();
    std::fs::write(state_dir.join("services.json"), "").unwrap();
    std::fs::write(
        state_dir.join("addresses.json"),
        "{\"spec\":{\"linkName\":\"eth0\",\"address\":\"10.0.0.5/24\"}}\n",
    )
    .unwrap();
    let response = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            "/api/remote-access/netbird",
            "naslos_admins",
            None,
        ))
        .await
        .unwrap();
    let (status, text, value) = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(value["enabled"], false);
    assert_eq!(value["cleanupFailed"], false);
    assert_eq!(value["serviceState"], "absent");
    assert!(!text.contains(KEY));

    let delete_patch = std::fs::read_to_string(state_dir.join("patch-3.yaml")).unwrap();
    assert!(delete_patch.contains("$patch: delete"));
    assert!(delete_patch.contains("name: netbird"));

    // The audit log records the mutations but never the setup key.
    let records = state
        .audit
        .query(&naslos_api::audit::AuditQuery::default())
        .unwrap()
        .records;
    let serialized = serde_json::to_string(&records).unwrap();
    assert!(
        !serialized.contains(KEY),
        "the audit log must not contain the key"
    );
    assert!(records
        .iter()
        .any(|r| r["action"]["name"] == "remote-access.netbird.update"));
    assert!(records
        .iter()
        .any(|r| r["action"]["name"] == "remote-access.netbird.read"));
    assert!(records
        .iter()
        .any(|r| r["action"]["name"] == "remote-access.netbird.delete"));
}
