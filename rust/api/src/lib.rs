//! Naslos HTTP API (Rust port of `api/`).
//!
//! Slice S1 (Phase 2 foundation): config, logsafe, auth, metrics and the Talos
//! CLI adapter, plus the full route surface behind the correct auth gates. The
//! four dashboard endpoints and `/api/auth/me` are live; not-yet-ported owner
//! handlers return a documented 501.

pub mod account_preferences;
pub mod agent;
pub mod alert_policy;
mod alert_transport;
pub mod app_env;
pub mod app_usage;
pub mod apps;
pub mod audit;
pub mod auth;
pub mod authelia;
pub mod buddy;
pub mod catalog;
pub mod certs;
pub mod chartsrepo;
pub mod cloud;
pub mod config;
pub mod dataset_encryption;
pub mod datasets;
pub mod ddns;
pub mod directory;
pub mod dnsrecords;
pub mod dr;
pub mod health_watch;
pub mod helm;
pub mod identity;
pub mod images;
pub mod kube;
pub mod logsafe;
pub mod mcp;
pub mod metrics;
pub mod network;
pub mod node_settings;
pub mod notifications;
pub mod pack;
pub mod proc;
pub mod providers;
pub mod rbac;
pub mod remote_access;
pub mod reporting;
pub mod routing;
pub mod schedule;
pub mod semver;
pub mod server;
pub mod shares;
pub mod smart_selftest_schedule;
pub mod smtp;
pub mod spare_autoreplace;
pub mod state;
pub mod syslog;
pub mod system;
pub mod talos;
pub mod upgrade;
pub mod ups;
pub mod ups_runtime;
pub mod virt;
pub mod vmd;
pub mod webhook;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// Serialize like Go's `json.NewEncoder.Encode`: JSON plus a trailing newline.
pub fn json(status: StatusCode, value: serde_json::Value) -> Response {
    let mut body = serde_json::to_vec(&value).unwrap_or_default();
    body.push(b'\n');
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}
