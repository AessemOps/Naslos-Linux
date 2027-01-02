//! Historical reporting routes (FR-RPT): metadata and downsampled series.

use crate::json;
use crate::reporting::ReportRange;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::Utc;
use serde::Deserialize;
use std::fmt::Write as _;
use std::sync::Arc;

#[derive(Debug, Default, Deserialize)]
pub struct SeriesQuery {
    pub range: Option<String>,
    /// `metric` is the documented name; `series` is accepted as the design
    /// doc's older spelling. Both accept a comma-separated list.
    pub metric: Option<String>,
    pub series: Option<String>,
}

/// `GET /api/reports` — the fixed ranges and the series allowlist actually
/// present in the store.
pub async fn reports_get(State(state): State<Arc<AppState>>) -> Response {
    let reporter = state.reporting.clone();
    // `metadata` takes the same mutex the recorder holds across prune/rewrite
    // and fsync; keep that wait off the async worker.
    match tokio::task::spawn_blocking(move || reporter.metadata()).await {
        Ok(meta) => match serde_json::to_value(meta) {
            Ok(value) => json(StatusCode::OK, value),
            Err(_) => json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "could not encode reporting metadata" }),
            ),
        },
        Err(e) => {
            tracing::warn!("reporting metadata task failed: {e}");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "reporting metadata failed" }),
            )
        }
    }
}

/// `GET /api/reports/series?range=24h|7d|30d&metric=...`
pub async fn reports_series_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SeriesQuery>,
) -> Response {
    let Some(range_text) = query.range.as_deref() else {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "range is required (24h, 7d or 30d)" }),
        );
    };
    let Some(range) = ReportRange::parse(range_text) else {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "range must be one of 24h, 7d, 30d" }),
        );
    };

    let mut metrics = Vec::new();
    for raw in [query.metric, query.series].into_iter().flatten() {
        for key in raw.split(',') {
            let key = key.trim();
            if !key.is_empty() {
                metrics.push(key.to_string());
            }
        }
    }
    // Bound the parse surface; the store also caps the selected series at 8
    // and reports everything beyond it as ignored.
    metrics.truncate(64);

    let reporter = state.reporting.clone();
    let now = Utc::now().timestamp();
    match tokio::task::spawn_blocking(move || reporter.query(range, &metrics, now)).await {
        Ok(result) => match serde_json::to_value(result) {
            Ok(value) => json(StatusCode::OK, value),
            Err(_) => json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "could not encode reporting series" }),
            ),
        },
        Err(e) => {
            tracing::warn!("reporting query task failed: {e}");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "reporting query failed" }),
            )
        }
    }
}

/// Escapes a Prometheus label value per the text exposition format spec.
fn escape_prom_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn push_gauge_f64(out: &mut String, name: &str, help: &str, value: f64) {
    if !value.is_finite() {
        return;
    }
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} gauge");
    let _ = writeln!(out, "{name} {value}");
}

fn push_metric_u64(out: &mut String, name: &str, kind: &str, help: &str, value: u64) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    let _ = writeln!(out, "{name} {value}");
}

/// `GET /api/metrics/prometheus` — Prometheus text exposition format (`0.0.4`)
/// over the live system, memory, ZFS ARC, pool, and network snapshot.
pub async fn prometheus_metrics_get(State(state): State<Arc<AppState>>) -> Response {
    let m = state.metrics.get();
    let mut out = String::with_capacity(2048);

    push_gauge_f64(
        &mut out,
        "naslos_cpu_usage_percent",
        "Current aggregate CPU usage percentage.",
        m.cpu.usage_percent,
    );
    if m.cpu.cores >= 0 {
        push_metric_u64(
            &mut out,
            "naslos_cpu_cores",
            "gauge",
            "Number of logical CPU cores.",
            m.cpu.cores as u64,
        );
    }
    if m.cpu.load_avg1.is_finite() && m.cpu.load_avg5.is_finite() && m.cpu.load_avg15.is_finite() {
        let _ = writeln!(out, "# HELP naslos_cpu_load_average System load average.");
        let _ = writeln!(out, "# TYPE naslos_cpu_load_average gauge");
        let _ = writeln!(
            out,
            "naslos_cpu_load_average{{period=\"1m\"}} {}",
            m.cpu.load_avg1
        );
        let _ = writeln!(
            out,
            "naslos_cpu_load_average{{period=\"5m\"}} {}",
            m.cpu.load_avg5
        );
        let _ = writeln!(
            out,
            "naslos_cpu_load_average{{period=\"15m\"}} {}",
            m.cpu.load_avg15
        );
    }
    if let Some(temp) = m.cpu.temperature_c {
        push_gauge_f64(
            &mut out,
            "naslos_cpu_temperature_celsius",
            "CPU package temperature in degrees Celsius.",
            temp,
        );
    }

    push_metric_u64(
        &mut out,
        "naslos_memory_total_bytes",
        "gauge",
        "Total physical memory in bytes.",
        m.memory.total,
    );
    push_metric_u64(
        &mut out,
        "naslos_memory_used_bytes",
        "gauge",
        "Used physical memory in bytes.",
        m.memory.used,
    );
    push_metric_u64(
        &mut out,
        "naslos_memory_available_bytes",
        "gauge",
        "Available physical memory in bytes.",
        m.memory.available,
    );
    push_gauge_f64(
        &mut out,
        "naslos_memory_usage_percent",
        "Memory utilization percentage.",
        m.memory.usage_percent,
    );
    if m.memory.arc_size > 0 || m.memory.arc_max > 0 {
        push_metric_u64(
            &mut out,
            "naslos_zfs_arc_size_bytes",
            "gauge",
            "Current ZFS ARC size in bytes.",
            m.memory.arc_size,
        );
        push_metric_u64(
            &mut out,
            "naslos_zfs_arc_max_bytes",
            "gauge",
            "Configured ZFS ARC maximum size in bytes.",
            m.memory.arc_max,
        );
    }

    push_metric_u64(
        &mut out,
        "naslos_network_receive_bytes_total",
        "counter",
        "Aggregate received network bytes.",
        m.network.bytes_recv,
    );
    push_metric_u64(
        &mut out,
        "naslos_network_transmit_bytes_total",
        "counter",
        "Aggregate transmitted network bytes.",
        m.network.bytes_sent,
    );
    if let Some(ifaces) = m.network.interfaces.as_deref() {
        if !ifaces.is_empty() {
            let _ = writeln!(
                out,
                "# HELP naslos_network_interface_receive_bytes_total Received bytes per network interface."
            );
            let _ = writeln!(
                out,
                "# TYPE naslos_network_interface_receive_bytes_total counter"
            );
            for nic in ifaces {
                let name = escape_prom_label(&nic.name);
                let _ = writeln!(
                    out,
                    "naslos_network_interface_receive_bytes_total{{interface=\"{name}\"}} {}",
                    nic.bytes_recv
                );
            }
            let _ = writeln!(
                out,
                "# HELP naslos_network_interface_transmit_bytes_total Transmitted bytes per network interface."
            );
            let _ = writeln!(
                out,
                "# TYPE naslos_network_interface_transmit_bytes_total counter"
            );
            for nic in ifaces {
                let name = escape_prom_label(&nic.name);
                let _ = writeln!(
                    out,
                    "naslos_network_interface_transmit_bytes_total{{interface=\"{name}\"}} {}",
                    nic.bytes_sent
                );
            }
        }
    }

    if let Some(pools) = m.zfs.pools.as_deref() {
        if !pools.is_empty() {
            let _ = writeln!(
                out,
                "# HELP naslos_zfs_pool_size_bytes Total ZFS pool size in bytes."
            );
            let _ = writeln!(out, "# TYPE naslos_zfs_pool_size_bytes gauge");
            for p in pools {
                let name = escape_prom_label(&p.name);
                let _ = writeln!(
                    out,
                    "naslos_zfs_pool_size_bytes{{pool=\"{name}\"}} {}",
                    p.size
                );
            }
            let _ = writeln!(
                out,
                "# HELP naslos_zfs_pool_alloc_bytes Allocated ZFS pool bytes."
            );
            let _ = writeln!(out, "# TYPE naslos_zfs_pool_alloc_bytes gauge");
            for p in pools {
                let name = escape_prom_label(&p.name);
                let _ = writeln!(
                    out,
                    "naslos_zfs_pool_alloc_bytes{{pool=\"{name}\"}} {}",
                    p.alloc
                );
            }
            let _ = writeln!(
                out,
                "# HELP naslos_zfs_pool_free_bytes Free ZFS pool bytes."
            );
            let _ = writeln!(out, "# TYPE naslos_zfs_pool_free_bytes gauge");
            for p in pools {
                let name = escape_prom_label(&p.name);
                let _ = writeln!(
                    out,
                    "naslos_zfs_pool_free_bytes{{pool=\"{name}\"}} {}",
                    p.free
                );
            }
            let _ = writeln!(
                out,
                "# HELP naslos_zfs_pool_usage_percent ZFS pool capacity utilization percentage."
            );
            let _ = writeln!(out, "# TYPE naslos_zfs_pool_usage_percent gauge");
            for p in pools {
                if p.usage_percent.is_finite() {
                    let name = escape_prom_label(&p.name);
                    let _ = writeln!(
                        out,
                        "naslos_zfs_pool_usage_percent{{pool=\"{name}\"}} {}",
                        p.usage_percent
                    );
                }
            }
            let _ = writeln!(
                out,
                "# HELP naslos_zfs_pool_healthy 1 if the ZFS pool health is ONLINE, 0 otherwise."
            );
            let _ = writeln!(out, "# TYPE naslos_zfs_pool_healthy gauge");
            for p in pools {
                let name = escape_prom_label(&p.name);
                let healthy = if p.health.eq_ignore_ascii_case("ONLINE") {
                    1
                } else {
                    0
                };
                let _ = writeln!(out, "naslos_zfs_pool_healthy{{pool=\"{name}\"}} {healthy}");
            }
            if pools
                .iter()
                .any(|p| p.fragmentation_percent.is_some_and(|v| v.is_finite()))
            {
                let _ = writeln!(
                    out,
                    "# HELP naslos_zfs_pool_fragmentation_percent ZFS pool fragmentation percentage."
                );
                let _ = writeln!(out, "# TYPE naslos_zfs_pool_fragmentation_percent gauge");
                for p in pools {
                    if let Some(frag) = p.fragmentation_percent.filter(|v| v.is_finite()) {
                        let name = escape_prom_label(&p.name);
                        let _ = writeln!(
                            out,
                            "naslos_zfs_pool_fragmentation_percent{{pool=\"{name}\"}} {frag}"
                        );
                    }
                }
            }
        }
    }

    push_metric_u64(
        &mut out,
        "naslos_zfs_locked_datasets",
        "gauge",
        "Number of encrypted ZFS datasets currently locked.",
        m.zfs.locked_datasets.len() as u64,
    );
    push_metric_u64(
        &mut out,
        "naslos_system_uptime_seconds",
        "gauge",
        "System uptime in seconds.",
        m.system.uptime,
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from(out))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    fn state_with_store() -> (Arc<AppState>, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.bin");
        let mut state = AppState::for_test("test-secret");
        state.reporting = Arc::new(crate::reporting::Reporter::new(
            true,
            path.clone(),
            crate::reporting::DEFAULT_MAX_BYTES,
        ));
        (Arc::new(state), dir, path)
    }

    fn admin_request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 55555u16))))
            .header(auth::PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", "boss")
            .header("Remote-Groups", "naslos_admins")
            .body(Body::empty())
            .unwrap()
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn metadata_lists_the_three_ranges() {
        let (state, _dir, _path) = state_with_store();
        let app = crate::server::build_router(state);
        let response = app.oneshot(admin_request("/api/reports")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["available"], true);
        let ranges = body["ranges"].as_array().unwrap();
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0]["range"], "24h");
        assert_eq!(ranges[1]["resolution"], 300);
        assert_eq!(ranges[2]["range"], "30d");
    }

    #[tokio::test]
    async fn series_requires_a_known_range() {
        let (state, _dir, _path) = state_with_store();
        let app = crate::server::build_router(state);
        for uri in [
            "/api/reports/series",
            "/api/reports/series?range=1h",
            "/api/reports/series?range=86400",
        ] {
            let response = app.clone().oneshot(admin_request(uri)).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn series_returns_points_and_reports_ignored_keys() {
        let (state, _dir, _path) = state_with_store();
        let now = Utc::now().timestamp();
        state
            .reporting
            .record_sample(now - 60, "cpu.usage_percent", "cpu", "percent", 12.5);
        let app = crate::server::build_router(state);
        let response = app
            .oneshot(admin_request(
                "/api/reports/series?range=24h&metric=cpu.usage_percent,not.a.metric",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["available"], true);
        assert_eq!(body["range"], "24h");
        assert_eq!(body["resolution"], 60);
        let series = body["series"].as_array().unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0]["key"], "cpu.usage_percent");
        assert_eq!(series[0]["unit"], "percent");
        let point = &series[0]["points"][0];
        assert_eq!(point.as_array().unwrap().len(), 6);
        assert!(body["ignored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "not.a.metric"));
    }

    #[tokio::test]
    async fn series_request_is_capped_at_eight_and_defaults_when_omitted() {
        let (state, _dir, _path) = state_with_store();
        let now = Utc::now().timestamp();
        state
            .reporting
            .record_sample(now - 60, "cpu.usage_percent", "cpu", "percent", 12.5);
        state
            .reporting
            .record_sample(now - 60, "memory.usage_percent", "memory", "percent", 25.0);
        let app = crate::server::build_router(state);
        let response = app
            .clone()
            .oneshot(admin_request("/api/reports/series?range=24h"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["series"].as_array().unwrap().len(), 2);

        let mut uri = String::from("/api/reports/series?range=24h&metric=");
        for index in 0..10 {
            if index > 0 {
                uri.push(',');
            }
            uri.push_str(&format!("cpu.usage_percent.{}", index));
        }
        let response = app.oneshot(admin_request(&uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["series"].as_array().unwrap().len(), 0);
        assert_eq!(body["ignored"].as_array().unwrap().len(), 10);
    }

    #[tokio::test]
    async fn series_cap_selects_eight_registered_series() {
        let (state, _dir, _path) = state_with_store();
        let now = Utc::now().timestamp();
        for index in 0..10 {
            state.reporting.record_sample(
                now - 60,
                &format!("test.metric{index}"),
                "cpu",
                "percent",
                index as f64,
            );
        }
        let app = crate::server::build_router(state);
        let mut uri = String::from("/api/reports/series?range=24h&metric=");
        for index in 0..10 {
            if index > 0 {
                uri.push(',');
            }
            uri.push_str(&format!("test.metric{index}"));
        }
        let response = app.oneshot(admin_request(&uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["series"].as_array().unwrap().len(), 8);
        assert_eq!(body["ignored"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_disabled_store_reports_unavailable_without_an_error_page() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = crate::server::build_router(state);
        let response = app
            .oneshot(admin_request("/api/reports/series?range=24h"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["available"], false);
        assert!(body["error"].is_string());
        assert!(body["series"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prometheus_metrics_exposes_live_snapshot_and_escapes_labels() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let mut snap = crate::metrics::SystemMetrics::default();
        snap.cpu.usage_percent = 37.5;
        snap.cpu.cores = 8;
        snap.cpu.load_avg1 = 1.25;
        snap.cpu.load_avg5 = 0.9;
        snap.cpu.load_avg15 = 0.5;
        snap.cpu.temperature_c = Some(48.0);
        snap.memory.total = 32_000_000_000;
        snap.memory.used = 12_000_000_000;
        snap.memory.available = 20_000_000_000;
        snap.memory.usage_percent = 37.5;
        snap.memory.arc_size = 4_000_000_000;
        snap.memory.arc_max = 8_000_000_000;
        snap.network.bytes_recv = 1234;
        snap.network.bytes_sent = 5678;
        snap.network.interfaces = Some(vec![crate::metrics::NetworkInterface {
            name: "eth\"0\\a".to_string(),
            ip_address: "192.0.2.10".to_string(),
            mac_address: "00:11:22:33:44:55".to_string(),
            bytes_recv: 100,
            bytes_sent: 200,
        }]);
        snap.zfs.pools = Some(vec![
            crate::metrics::PoolMetrics {
                name: "tank".to_string(),
                size: 1_000_000,
                alloc: 400_000,
                free: 600_000,
                usage_percent: 40.0,
                health: "ONLINE".to_string(),
                fragmentation_percent: Some(12.0),
            },
            crate::metrics::PoolMetrics {
                name: "backup".to_string(),
                size: 2_000_000,
                alloc: 1_500_000,
                free: 500_000,
                usage_percent: 75.0,
                health: "DEGRADED".to_string(),
                fragmentation_percent: None,
            },
        ]);
        snap.system.uptime = 86_400;
        state.metrics.update(snap);

        let app = crate::server::build_router(state);
        let response = app
            .oneshot(admin_request("/api/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("naslos_cpu_usage_percent 37.5\n"));
        assert!(text.contains("naslos_cpu_temperature_celsius 48\n"));
        assert!(text.contains("naslos_zfs_arc_size_bytes 4000000000\n"));
        assert!(text.contains(
            "naslos_network_interface_receive_bytes_total{interface=\"eth\\\"0\\\\a\"} 100\n"
        ));
        assert!(text.contains("naslos_zfs_pool_healthy{pool=\"tank\"} 1\n"));
        assert!(text.contains("naslos_zfs_pool_healthy{pool=\"backup\"} 0\n"));
        assert!(text.contains("naslos_zfs_pool_fragmentation_percent{pool=\"tank\"} 12\n"));
        assert!(text.contains("naslos_system_uptime_seconds 86400\n"));
    }
}
