//! The API HTTP server (port of the `api/internal/server` router + the S1
//! handler set). Every owner-facing route lives on the `owner` router behind
//! `require_auth`; `/api/auth/me`, `/api/dashboard` and `/api/metrics` are
//! auth-but-not-admin; the rest of `/api/` is admin-only. Routes whose ported
//! handler is not in this slice return a documented 501 Not Implemented so the
//! route surface (and its auth) already matches Go.

pub mod account;
pub mod ai;
pub mod app_jobs;
pub mod apps;
pub mod buddy;
pub mod buddy_owner;
pub mod buddy_refusal;
pub mod buddy_restore;
pub mod buddy_schedules;
pub mod buddy_send;
pub mod catalog;
pub mod cloud;
pub mod config_export;
pub mod config_import;
pub mod dataset_registry;
pub mod ddns;
pub mod disks;
pub mod domains;
pub mod file_api;
pub mod files;
pub mod folders;
pub mod handlers;
pub mod mcp;
pub mod network;
pub mod notifications;
pub mod pods;
pub mod providers;
pub mod quotas;
pub mod rag;
pub mod remote_access;
pub mod replication;
pub mod reports;
pub mod search;
pub mod setup;
pub mod share_acl;
pub mod share_links;
pub mod shares;
pub mod storage_schedules;
pub mod system;
pub mod system_settings;
pub mod users;
pub mod virt;
pub mod ws;
pub mod zfs;

use crate::auth;
use crate::state::AppState;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::Response;
use axum::routing::{any, delete, get, post, put};
use axum::Router;
use std::sync::Arc;

/// The status a not-yet-ported owner route returns.
pub const NOT_PORTED_STATUS: u16 = 501;

/// Auth-but-not-admin routes (any authenticated user). No auth layers: the
/// public router applies them, the MCP internal router injects a synthetic
/// identity instead.
fn user_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/auth/me", get(handlers::auth_me))
        .route("/api/dashboard", get(handlers::dashboard))
        .route("/api/metrics", get(handlers::metrics))
        .route("/api/account/password", put(account::account_password_put))
        .route(
            "/api/account/preferences",
            get(account::account_preferences_get).put(account::account_preferences_put),
        )
        // First-run setup state is readable by every authenticated user so the
        // shell can gate admins and explain setup to non-admins (FR-EASY-02).
        .route("/api/setup/state", get(setup::setup_state_get))
        // File browser (FR-FILE-08): signed-in baseline, MCP tokens refused in
        // the handlers. Literal routes precede parameterized ones.
        .route("/api/files/roots", get(file_api::roots_get))
        .route("/api/files/list", get(file_api::list_get))
        .route("/api/files/stat", get(file_api::stat_get))
        .route("/api/files/download", get(file_api::download_get))
        .route("/api/files/preview", get(file_api::preview_get))
        .route("/api/files/mkdir", post(file_api::mkdir_post))
        .route("/api/files/rename", post(file_api::rename_post))
        .route("/api/files/move", post(file_api::move_post))
        .route("/api/files/copy", post(file_api::copy_post))
        .route("/api/files/delete", post(file_api::delete_post))
        .route("/api/files/trash", get(file_api::trash_get))
        .route(
            "/api/files/trash/restore",
            post(file_api::trash_restore_post),
        )
        .route("/api/files/trash/empty", post(file_api::trash_empty_post))
        .route("/api/files/upload/begin", post(file_api::upload_begin_post))
        .route(
            "/api/files/upload/{sessionId}/chunk",
            put(file_api::upload_chunk_put),
        )
        .route(
            "/api/files/upload/{sessionId}/commit",
            post(file_api::upload_commit_post),
        )
        .route(
            "/api/files/upload/{sessionId}",
            delete(file_api::upload_cancel_delete),
        )
        .route("/api/files/jobs", get(file_api::jobs_get))
        .route(
            "/api/files/jobs/{id}",
            get(file_api::job_get).delete(file_api::job_delete),
        )
        // Share links (FR-LINK-08): signed-in baseline; users list/revoke their
        // own links and admins see/revoke all. MCP tokens are refused in the
        // handlers. Creation/revocation are audited by the generic middleware.
        .route(
            "/api/share-links",
            get(share_links::share_links_get).post(share_links::share_links_post),
        )
        .route(
            "/api/share-links/{id}",
            delete(share_links::share_link_delete),
        )
        // Search and cited Ask (FR-RAG-16..21): signed-in baseline, MCP tokens
        // refused in the handlers. Search hits are permission-checked live by
        // the user's broker worker; Ask streams SSE and audits question
        // metadata without question/answer text.
        .route("/api/search", post(search::search_post))
        .route("/api/search/ask", post(search::ask_post))
}

/// Admin-only owner routes. Handlers not in S1 answer 501. No auth layers for
/// the same reason as `user_routes`.
fn owner_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/catalog", get(catalog::catalog_get))
        .route("/api/catalog/{name}", get(catalog::catalog_app_get))
        .route("/api/apps", get(apps::apps_get).post(apps::apps_post))
        .route("/api/apps/jobs", get(apps::app_jobs_get))
        .route("/api/apps/jobs/{id}", get(apps::app_job_detail_get))
        // Registered before `{name}`: axum matches in order here, so these
        // would otherwise be parsed as app names.
        .route("/api/apps/updates", get(apps::app_updates_get))
        .route("/api/apps/usage", get(apps::app_usage_get))
        .route(
            "/api/apps/namespaces",
            get(apps::app_namespaces_get).put(apps::app_namespaces_put),
        )
        .route(
            "/api/apps/{name}",
            get(apps::app_detail_get)
                .put(apps::app_detail_put)
                .delete(apps::app_detail_delete),
        )
        .route(
            "/api/apps/{name}/exposure",
            get(apps::app_exposure_get).put(apps::app_exposure_put),
        )
        .route(
            "/api/apps/{name}/dns/reconcile",
            post(apps::app_dns_reconcile_post),
        )
        .route("/api/apps/{name}/services", get(apps::app_services_get))
        .route("/api/apps/{name}/pods", get(apps::app_pods_get))
        .route("/api/apps/{name}/quota", get(apps::app_quota_get))
        .route("/api/apps/{name}/start", post(apps::app_start_post))
        .route("/api/apps/{name}/stop", post(apps::app_stop_post))
        .route(
            "/api/sources",
            get(catalog::sources_get).post(catalog::sources_post),
        )
        .route("/api/sources/refresh", post(catalog::sources_refresh))
        .route(
            "/api/sources/{name}",
            get(catalog::source_detail_get).delete(catalog::source_detail_delete),
        )
        .route(
            "/api/domains",
            get(domains::domains_get).post(domains::domains_post),
        )
        .route(
            "/api/domains/{name}/certificate",
            get(domains::domain_certificate_get),
        )
        .route("/api/domains/{name}/sso", post(domains::domain_sso_post))
        .route(
            "/api/domains/{name}",
            get(domains::domain_detail_get)
                .put(domains::domain_detail_put)
                .delete(domains::domain_detail_delete),
        )
        .route("/api/providers", get(providers::providers_get))
        .route("/api/ddns", get(ddns::ddns_get).post(ddns::ddns_post))
        .route("/api/ddns/{id}/run", post(ddns::ddns_run_post))
        .route(
            "/api/ddns/{id}",
            get(ddns::ddns_detail_get)
                .put(ddns::ddns_detail_put)
                .delete(ddns::ddns_detail_delete),
        )
        // AI model connections (FR-RAG-01..05, C1): admin-only, audited by the
        // middleware. Literal test route before `{id}`.
        .route(
            "/api/ai/connections",
            get(ai::connections_get).post(ai::connection_post),
        )
        .route("/api/ai/connections/test", post(ai::connection_test_draft))
        .route(
            "/api/ai/connections/{id}",
            put(ai::connection_put).delete(ai::connection_delete),
        )
        .route(
            "/api/ai/connections/{id}/test",
            post(ai::connection_test_saved),
        )
        // Per-dataset indexing settings, dry scan, consent and index control
        // (FR-RAG-05/06, C2). Literal routes before `{id}`.
        .route("/api/ai/datasets", get(rag::datasets_get))
        .route(
            "/api/ai/datasets/{id}",
            get(rag::dataset_get).put(rag::dataset_put),
        )
        .route(
            "/api/ai/datasets/{id}/dry-scan",
            post(rag::dataset_dry_scan),
        )
        .route("/api/ai/datasets/{id}/rescan", post(rag::dataset_rescan))
        .route(
            "/api/ai/datasets/{id}/index",
            axum::routing::delete(rag::dataset_delete_index),
        )
        .route("/api/system/version", get(system::version))
        // API-owned node settings (D1): toggles that survive web upgrades.
        .route(
            "/api/system/settings",
            get(system_settings::settings_get).put(system_settings::settings_put),
        )
        .route("/api/system/config/export", get(config_export::export))
        // First-run setup writes (admin-only, audited by the middleware).
        .route("/api/setup/steps/{step}", put(setup::setup_step_put))
        .route("/api/setup/complete", post(setup::setup_complete_post))
        .route("/api/setup/rerun", post(setup::setup_rerun_post))
        // UPS test-connection and the live status card (FR-UPS-02).
        .route("/api/system/ups/test", post(system_settings::ups_test))
        .route("/api/system/ups/status", get(system_settings::ups_status))
        .route("/api/system/ups/cancel", post(system_settings::ups_cancel))
        .route(
            "/api/system/config/import",
            post(config_import::import_config),
        )
        // Disaster-recovery config backups (FR-CFG-08).
        .route(
            "/api/system/dr/backup",
            post(system_settings::dr_backup_now),
        )
        .route(
            "/api/system/dr/backups",
            get(system_settings::dr_backups_get),
        )
        .route(
            "/api/system/dr/restore",
            post(system_settings::dr_restore_post),
        )
        .route("/api/system/dr/ack", put(system_settings::dr_ack_put))
        .route("/api/system/updates", get(system::updates_get))
        .route("/api/system/updates/check", post(system::updates_check))
        .route("/api/system/reboot", post(system::reboot_post))
        .route("/api/system/shutdown", post(system::shutdown_post))
        .route("/api/system/operations", post(system::operation_post))
        .route(
            "/api/system/operations/current",
            get(system::operation_current),
        )
        // Bounded historical reporting (FR-RPT). Read-only and admin-only.
        .route("/api/reports", get(reports::reports_get))
        .route("/api/reports/series", get(reports::reports_series_get))
        .route(
            "/api/metrics/prometheus",
            get(reports::prometheus_metrics_get),
        )
        .route("/api/disks", get(disks::disks_get))
        .route("/api/disks/health", get(disks::disks_health_get))
        .route("/api/disks/selftest", post(disks::disks_selftest_post))
        .route("/api/disks/recommend", post(disks::disks_recommend))
        // Guided storage setup (FR-SETUP): read-only planner, consent-bound
        // apply job and job polling. Admin-only like every other owner route.
        .route("/api/setup/plan", post(setup::setup_plan_post))
        .route("/api/setup/apply", post(setup::setup_apply_post))
        .route("/api/setup/jobs", get(setup::setup_jobs_get))
        .route("/api/setup/jobs/{id}", get(setup::setup_job_detail_get))
        .route(
            "/api/volumes/zfs",
            get(zfs::pools_get).post(zfs::pools_post),
        )
        .route(
            "/api/volumes/zfs/arc",
            get(zfs::zfs_arc_get).put(zfs::zfs_arc_put),
        )
        .route(
            "/api/volumes/zfs/import",
            get(zfs::import_get).post(zfs::import_post),
        )
        .route("/api/volumes/zfs/{pool}/health", get(zfs::pool_health_get))
        .route(
            "/api/volumes/zfs/{pool}/scrub",
            post(storage_schedules::pool_scrub_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/devices",
            post(zfs::pool_devices_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/raidz/expand",
            post(zfs::pool_raidz_expand_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/spares",
            post(zfs::pool_spares_post).delete(zfs::pool_spares_delete),
        )
        .route(
            "/api/volumes/zfs/{pool}/cache",
            post(zfs::pool_cache_post).delete(zfs::pool_cache_delete),
        )
        .route(
            "/api/volumes/zfs/{pool}/spare-autoreplace",
            get(zfs::pool_spare_autoreplace_get).put(zfs::pool_spare_autoreplace_put),
        )
        .route(
            "/api/volumes/zfs/{pool}/special",
            post(zfs::pool_special_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/log",
            post(zfs::pool_log_post).delete(zfs::pool_log_delete),
        )
        .route(
            "/api/volumes/zfs/{pool}/replace",
            post(zfs::pool_replace_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/offline",
            post(zfs::pool_offline_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/online",
            post(zfs::pool_online_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/attach",
            post(zfs::pool_attach_post),
        )
        .route(
            "/api/volumes/zfs/{pool}/detach",
            post(zfs::pool_detach_post),
        )
        .route(
            "/api/volumes/zfs/{pool}",
            get(zfs::pool_detail_get).delete(zfs::pool_detail_delete),
        )
        .route(
            "/api/storage/schedules",
            get(storage_schedules::schedules_get)
                .post(storage_schedules::schedules_post)
                .delete(storage_schedules::schedules_delete),
        )
        .route("/api/replication/send", post(replication::send_post))
        .route("/api/replication/jobs", get(replication::jobs_get))
        .route(
            "/api/replication/jobs/{id}",
            get(replication::job_detail_get).delete(replication::job_detail_delete),
        )
        .route(
            "/api/datasets",
            get(zfs::datasets_get)
                .post(zfs::datasets_post)
                .delete(zfs::datasets_delete),
        )
        // Literal routes below `/api/datasets`: axum matches them separately
        // from the exact collection route above.
        .route("/api/datasets/keystatus", get(zfs::datasets_keystatus_get))
        .route("/api/datasets/unlock", post(zfs::datasets_unlock_post))
        .route("/api/datasets/lock", post(zfs::datasets_lock_post))
        .route(
            "/api/datasets/change-key",
            post(zfs::datasets_change_key_post),
        )
        // Per-user / per-group quotas (FR-QUO). The dataset travels in the
        // query/body (like `/api/datasets/keystatus?name=`): the owner router's
        // `/api/{*rest}` fallback shadows a second catch-all path.
        .route(
            "/api/datasets/quotas",
            get(quotas::quotas_get)
                .put(quotas::quotas_put)
                .delete(quotas::quotas_delete),
        )
        // Dataset lifecycle (FR-STO-17…20). A dataset name contains `/`, so
        // clients URL-encode it into the single `{name}` segment (`%2F`).
        .route("/api/datasets/{name}", put(zfs::datasets_put))
        .route(
            "/api/datasets/{name}/snapshots",
            get(zfs::datasets_snapshots_get).post(zfs::datasets_snapshots_post),
        )
        .route(
            "/api/datasets/{name}/snapshots/{snapshot}",
            axum::routing::delete(zfs::datasets_snapshots_delete),
        )
        .route(
            "/api/datasets/{name}/snapshots/{snapshot}/hold",
            post(zfs::datasets_snapshot_hold_post),
        )
        .route(
            "/api/datasets/{name}/snapshots/{snapshot}/release",
            post(zfs::datasets_snapshot_release_post),
        )
        .route(
            "/api/datasets/{name}/rollback",
            post(zfs::datasets_rollback_post),
        )
        .route("/api/datasets/{name}/clone", post(zfs::datasets_clone_post))
        .route(
            "/api/datasets/{name}/promote",
            post(zfs::datasets_promote_post),
        )
        .route(
            "/api/zvols",
            get(zfs::zvols_get)
                .post(zfs::zvols_post)
                .put(zfs::zvols_resize)
                .delete(zfs::zvols_delete),
        )
        .route("/api/virt/capabilities", get(virt::capabilities_get))
        .route("/api/virt/vms", get(virt::vms_get).post(virt::vms_post))
        .route(
            "/api/virt/vms/{name}",
            get(virt::vm_detail_get)
                .put(virt::vm_detail_put)
                .delete(virt::vm_detail_delete),
        )
        .route("/api/virt/vms/{name}/start", post(virt::vm_start_post))
        .route("/api/virt/vms/{name}/stop", post(virt::vm_stop_post))
        .route(
            "/api/virt/vms/{name}/force-stop",
            post(virt::vm_force_stop_post),
        )
        .route("/api/virt/vms/{name}/restart", post(virt::vm_restart_post))
        .route(
            "/api/virt/vms/{name}/disk/import",
            post(virt::vm_disk_import_post),
        )
        .route(
            "/api/virt/vms/{name}/disk/export",
            get(virt::vm_disk_export),
        )
        .route(
            "/api/virt/vms/{name}/snapshots",
            get(virt::vm_snapshots_get).post(virt::vm_snapshot_post),
        )
        .route(
            "/api/virt/vms/{name}/snapshots/{snap}/restore",
            post(virt::vm_snapshot_restore_post),
        )
        .route("/api/virt/images", get(virt::images_get))
        .route(
            "/api/virt/images/upload",
            post(virt::image_upload_post).delete(virt::image_upload_cancel),
        )
        .route("/api/virt/images/import", post(virt::image_import_post))
        .route(
            "/api/virt/images/{name}",
            axum::routing::delete(virt::image_delete),
        )
        .route("/api/ws/vm/{name}/vnc", get(virt::vm_vnc_ws))
        .route("/api/ws/logs", get(ws::logs_ws))
        .route("/api/pods", get(pods::pods_get))
        .route("/api/namespaces", get(pods::namespaces_get))
        .route("/api/ws/exec", get(ws::exec_ws))
        .route(
            "/api/shares",
            get(shares::shares_get).post(shares::shares_post),
        )
        .route(
            "/api/folders",
            get(folders::folders_get).post(folders::folders_post),
        )
        .route(
            "/api/folders/{name}",
            axum::routing::delete(folders::folder_delete),
        )
        .route("/api/shares/paths", get(shares::share_paths_get))
        .route(
            "/api/shares/folders",
            get(shares::share_folders_get)
                .post(shares::share_folders_post)
                .delete(shares::share_folders_delete),
        )
        .route("/api/shares/status", get(shares::shares_status_get))
        .route(
            "/api/shares/acl",
            get(share_acl::share_acl_path_get).put(share_acl::share_acl_path_put),
        )
        .route("/api/shares/acl/presets", get(share_acl::share_acl_presets))
        .route(
            "/api/shares/acl/type",
            get(share_acl::share_acl_type_get).post(share_acl::share_acl_type_migrate),
        )
        .route(
            "/api/shares/apply",
            post(shares::shares_apply_post).put(shares::shares_apply_post),
        )
        .route("/api/shares/config/samba", get(shares::samba_config_get))
        .route("/api/shares/config/nfs", get(shares::nfs_config_get))
        .route(
            "/api/shares/{name}",
            get(shares::share_detail_get)
                .put(shares::share_detail_put)
                .delete(shares::share_detail_delete),
        )
        .route(
            "/api/shares/{name}/acl",
            get(share_acl::share_acl_get).put(share_acl::share_acl_put),
        )
        .route(
            "/api/shares/{name}/acl/preview",
            post(share_acl::share_acl_preview),
        )
        .route(
            "/api/notifications",
            get(notifications::notifications_get).put(notifications::notifications_put),
        )
        .route(
            "/api/notifications/test",
            post(notifications::notification_test_post),
        )
        .route(
            "/api/notifications/webhook",
            get(notifications::webhook_get)
                .put(notifications::webhook_put)
                .delete(notifications::webhook_delete),
        )
        .route(
            "/api/notifications/webhook/test",
            post(notifications::webhook_test_post),
        )
        .route(
            "/api/notifications/smtp",
            get(notifications::smtp_get)
                .put(notifications::smtp_put)
                .delete(notifications::smtp_delete),
        )
        .route(
            "/api/notifications/smtp/test",
            post(notifications::smtp_test_post),
        )
        .route(
            "/api/notifications/syslog",
            get(notifications::syslog_get)
                .put(notifications::syslog_put)
                .delete(notifications::syslog_delete),
        )
        .route(
            "/api/notifications/syslog/test",
            post(notifications::syslog_test_post),
        )
        // Capacity/quota alert policy thresholds (FR-ALT-10/11). A policy, not a
        // channel: it applies to every configured alert channel.
        .route(
            "/api/notifications/policy",
            get(notifications::policy_get).put(notifications::policy_put),
        )
        // Host network settings (FR-NET). Literal change routes before the
        // `{id}` wildcard, and all of them before the `/api/{*rest}` fallback.
        .route("/api/network", get(network::network_get))
        .route("/api/network/changes", post(network::change_post))
        // NetBird remote access (FR-NB, package N2). Admin-only, audited.
        .route(
            "/api/remote-access/netbird",
            get(remote_access::netbird_get)
                .put(remote_access::netbird_put)
                .delete(remote_access::netbird_delete),
        )
        .route(
            "/api/network/changes/{id}/revert",
            post(network::change_revert_post),
        )
        .route("/api/network/changes/{id}", get(network::change_detail_get))
        .route("/api/buddy/status", get(buddy_owner::status))
        .route(
            "/api/buddy/peers",
            get(buddy_owner::peers_get)
                .post(buddy_owner::peers_post)
                .delete(buddy_owner::peers_delete),
        )
        .route(
            "/api/buddy/identity",
            get(buddy_owner::identity_get).post(buddy_owner::identity_post),
        )
        .route("/api/buddy/send", post(buddy_send::send_post))
        .route("/api/buddy/restore", post(buddy_restore::restore))
        .route("/api/buddy/jobs", get(buddy_send::jobs_get))
        .route(
            "/api/buddy/jobs/{id}",
            get(buddy_send::job_detail_get).delete(buddy_send::job_detail_delete),
        )
        .route(
            "/api/buddy/schedules",
            get(buddy_schedules::schedules_get)
                .post(buddy_schedules::schedules_post)
                .delete(buddy_schedules::schedules_delete),
        )
        // S3-compatible cloud backup (FR-REP-11/12/13). The `/test` route is
        // registered before `{id}` so the literal suffix can never be parsed as
        // a destination id.
        .route(
            "/api/cloud/destinations",
            get(cloud::destinations_get).post(cloud::destination_post),
        )
        .route(
            "/api/cloud/destinations/{id}/test",
            post(cloud::destination_test),
        )
        .route(
            "/api/cloud/destinations/{id}",
            get(cloud::destination_get)
                .put(cloud::destination_put)
                .delete(cloud::destination_delete),
        )
        .route("/api/cloud/send", post(cloud::send_post))
        .route("/api/cloud/restore", post(cloud::restore_post))
        .route("/api/cloud/verify", post(cloud::verify_post))
        .route("/api/cloud/jobs", get(cloud::jobs_get))
        .route(
            "/api/cloud/jobs/{id}",
            get(cloud::job_get).delete(cloud::job_delete),
        )
        .route("/api/cloud/chains", get(cloud::chains_get))
        .route(
            "/api/cloud/schedules",
            get(crate::cloud::schedules::schedules_get)
                .post(crate::cloud::schedules::schedules_post)
                .delete(crate::cloud::schedules::schedules_delete),
        )
        .route("/api/users", get(users::users_get).post(users::users_post))
        .route(
            "/api/users/{uid}",
            get(users::user_detail_get)
                .put(users::user_detail_put)
                .delete(users::user_detail_delete),
        )
        .route("/api/users/{uid}/password", post(users::user_password_post))
        .route("/api/users/{uid}/{action}", post(users::user_enable_post))
        .route(
            "/api/groups",
            get(users::groups_get).post(users::groups_post),
        )
        .route(
            "/api/datasets/registry",
            get(dataset_registry::list).post(dataset_registry::create),
        )
        .route(
            "/api/datasets/registry/{name}",
            axum::routing::delete(dataset_registry::delete),
        )
        .route(
            "/api/groups/{cn}",
            get(users::group_detail_get)
                .put(users::group_detail_put)
                .delete(users::group_detail_delete),
        )
        // The MCP settings surface (FR-MCP). Mounted on the owner router
        // like every other admin route; the MCP endpoint itself is a
        // separate public route at `/mcp` guarded by bearer tokens.
        .route("/api/mcp", get(mcp::mcp_get).put(mcp::mcp_put))
        .route("/api/mcp/tokens", post(mcp::tokens_post))
        .route(
            "/api/mcp/tokens/{id}",
            axum::routing::delete(mcp::token_delete),
        )
        // Append-only audit trail (FR-AUD-09). Read-only, admin-only, and the
        // read itself is audited by `crate::audit::middleware`.
        .route("/api/audit", get(crate::audit::list))
        .route("/api/audit/verify", get(crate::audit::verify))
        .route("/api/audit/export", get(crate::audit::export))
        // Unknown /api paths stay behind auth so their existence is not
        // leaked; the public fallback below only serves non-API paths.
        .route("/api/{*rest}", any(not_found))
}

/// The full authenticated route surface, built for `build_router` (auth
/// layers applied) and `internal_router` (synthetic MCP identity) alike.
pub fn build_router(state: Arc<AppState>) -> Router {
    // Public: health probes.
    let mut public: Router<Arc<AppState>> = Router::new()
        .route("/api/health", get(handlers::health))
        .route("/api/ready", get(handlers::ready));

    // Buddy peers authenticate with their own Ed25519 key, not the proxy.
    //
    // The routes are always mounted because the chart always renders the
    // receiver capability and receive is enabled at runtime from the API-owned
    // node settings. `require_configured` (scoped to this router only) answers
    // 503 until a receive dataset is chosen (the historical disabled shape), so
    // a request can never abort the API through a missing `BuddyState`
    // (AUD-2611-T6-1).
    let buddy_routes: Router<Arc<AppState>> = Router::new()
        .route("/api/buddy/v1/status", get(buddy::status))
        .route("/api/buddy/v1/enroll", post(buddy::enroll))
        .route("/api/buddy/v1/backups", get(buddy::backups))
        .route(
            "/api/buddy/v1/chunks/{*source}",
            get(buddy::chunks).put(buddy::chunks),
        )
        .route("/api/buddy/v1/chains/{*source}", get(buddy::chains))
        .route("/api/buddy/v1/sequence/{*source}", get(buddy::sequence))
        .route(
            "/api/buddy/v1/manifest/{*source}",
            get(buddy::manifest).put(buddy::manifest),
        )
        .route("/api/buddy/v1/prune/{*source}", post(buddy::prune))
        .route("/api/buddy/v1", any(buddy_disabled))
        .route("/api/buddy/v1/{*rest}", any(buddy_disabled))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            buddy::require_configured,
        ));
    public = public.merge(buddy_routes);

    // Every authenticated route: one role check after authentication, then the
    // audit middleware around the role check and the handler. The layer order
    // is outermost first: require_auth -> audit begin -> require_role ->
    // handler -> audit end, so a denied mutation is recorded too.
    let authenticated = user_routes()
        .merge(owner_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::rbac::require_role,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::audit::middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    // The MCP endpoint (FR-MCP). Public reachability, but the guard rejects
    // everything without a valid bearer token, so it is never actually
    // anonymous: disabled -> 404, no/invalid token -> 401, blocked -> 429.
    // The proxy-secret/CIDR checks still apply (SEC-10 has no opt-out).
    let mcp: Router<Arc<AppState>> = Router::new()
        .route("/mcp", any(crate::mcp::service::entry))
        .route("/mcp/", any(crate::mcp::service::entry))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::mcp::auth::guard,
        ));

    public
        .merge(authenticated)
        .merge(mcp)
        // Outermost: correlate every response, including public routes and
        // pre-auth 401s. Audit reads this value so record/header match.
        .layer(middleware::from_fn(crate::audit::request_id_middleware))
        .with_state(state)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
}

/// The MCP tool dispatcher's view of the API: every authenticated route
/// without the auth middlewares. It is NEVER mounted on the HTTP listener —
/// only `build_router` is — and the dispatch inserts a synthetic
/// `mcp:<token>` identity per call, so tools get validated, owner-gated
/// handler behavior (validation, agent/vmd calls, error shapes) for free.
///
/// The security model rests on this function not being reachable from the
/// network: `tests::forged_identity_cannot_bypass_the_public_auth_layers`
/// proves client-injected identities cannot bypass `build_router`'s layers.
pub fn internal_router(state: Arc<AppState>) -> Router {
    owner_routes()
        .merge(user_routes())
        .with_state(state)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
}

/// Answer for the Buddy peer routes until a receive dataset is configured.
async fn buddy_disabled() -> Response {
    crate::json(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": "Buddy Backup is disabled on this instance" }),
    )
}

async fn not_found() -> Response {
    crate::json(
        StatusCode::NOT_FOUND,
        serde_json::json!({ "error": "not found" }),
    )
}

async fn method_not_allowed() -> Response {
    crate::json(
        StatusCode::METHOD_NOT_ALLOWED,
        serde_json::json!({ "error": "method not allowed" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    /// Dummy values for the registry probe and the auth sweep: realistic
    /// placeholders for `{param}` segments.
    fn dummy_args() -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        for key in ["name", "pool", "uid", "cn", "id", "snap"] {
            map.insert(key.into(), serde_json::json!("mcp-probe"));
        }
        map.insert("service".into(), serde_json::json!("samba"));
        map.insert("action".into(), serde_json::json!("enable"));
        map
    }

    /// Resolve `{param}` and add the query args a tool declares.
    fn probe_uri(path: &str, query: &[&str]) -> String {
        let args = dummy_args();
        let mut out = String::new();
        let mut rest = path;
        while let Some((head, tail)) = rest.split_once('{') {
            let (param, after) = tail.split_once('}').unwrap();
            let value = args
                .get(param)
                .and_then(serde_json::Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or("mcp-probe");
            out.push_str(head);
            out.push_str(value);
            rest = after;
        }
        out.push_str(rest);
        if !query.is_empty() {
            let pairs: Vec<String> = query
                .iter()
                .map(|key| {
                    format!(
                        "{key}={}",
                        args.get(*key)
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("mcp-probe")
                    )
                })
                .collect();
            out.push('?');
            out.push_str(&pairs.join("&"));
        }
        out
    }

    /// The owner/user route inventory: every MCP registry entry (resolved
    /// with dummy values) plus the routes that are not tools (WS endpoints,
    /// the settings API surface).
    fn route_inventory() -> Vec<(axum::http::Method, String)> {
        let mut out = Vec::new();
        for tool in crate::mcp::tools::all_tools() {
            if tool.special != crate::mcp::tools::Special::None {
                continue; // no route to match (pod_logs)
            }
            out.push((tool.method.clone(), probe_uri(tool.path, tool.query)));
        }
        for (method, path) in [
            (axum::http::Method::GET, "/api/ws/logs".to_string()),
            (axum::http::Method::GET, "/api/ws/exec".to_string()),
            (
                axum::http::Method::GET,
                "/api/ws/vm/mcp-probe/vnc".to_string(),
            ),
            (axum::http::Method::POST, "/api/system/shutdown".to_string()),
            (
                axum::http::Method::POST,
                "/api/apps/mcp-probe/start".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/apps/mcp-probe/stop".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/system/config/export".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/system/config/import".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/system/dr/backup".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/system/dr/backups".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/system/dr/restore".to_string(),
            ),
            (axum::http::Method::PUT, "/api/system/dr/ack".to_string()),
            (axum::http::Method::GET, "/api/ai/connections".to_string()),
            (axum::http::Method::POST, "/api/ai/connections".to_string()),
            (
                axum::http::Method::POST,
                "/api/ai/connections/test".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/ai/connections/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/ai/connections/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/ai/connections/mcp-probe/test".to_string(),
            ),
            (axum::http::Method::GET, "/api/mcp".to_string()),
            (axum::http::Method::PUT, "/api/mcp".to_string()),
            (axum::http::Method::POST, "/api/mcp/tokens".to_string()),
            (
                axum::http::Method::DELETE,
                "/api/mcp/tokens/mcp-probe".to_string(),
            ),
            (axum::http::Method::GET, "/api/audit".to_string()),
            (axum::http::Method::GET, "/api/audit/verify".to_string()),
            (axum::http::Method::GET, "/api/audit/export".to_string()),
            (
                axum::http::Method::GET,
                "/api/cloud/destinations".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/cloud/destinations".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/cloud/destinations/mcp-probe/test".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/cloud/destinations/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/cloud/destinations/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/cloud/destinations/mcp-probe".to_string(),
            ),
            (axum::http::Method::POST, "/api/cloud/send".to_string()),
            (axum::http::Method::POST, "/api/cloud/restore".to_string()),
            (axum::http::Method::POST, "/api/cloud/verify".to_string()),
            (axum::http::Method::GET, "/api/cloud/jobs".to_string()),
            (
                axum::http::Method::GET,
                "/api/cloud/jobs/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/cloud/jobs/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/cloud/chains?destination=mcp-probe&source=tank%2Fdata".to_string(),
            ),
            (axum::http::Method::GET, "/api/cloud/schedules".to_string()),
            (axum::http::Method::POST, "/api/cloud/schedules".to_string()),
            (
                axum::http::Method::DELETE,
                "/api/cloud/schedules?id=mcp-probe".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/shares/acl?path=tank%2Fdata".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/shares/acl?path=tank%2Fdata".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/shares/acl/presets".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/shares/acl/type?path=%2Fvar%2Fmnt%2Ftank%2Fdata".to_string(),
            ),
            (axum::http::Method::POST, "/api/shares/acl/type".to_string()),
            (
                axum::http::Method::GET,
                "/api/shares/mcp-probe/acl".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/shares/mcp-probe/acl".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/shares/mcp-probe/acl/preview".to_string(),
            ),
            (axum::http::Method::POST, "/api/setup/plan".to_string()),
            (axum::http::Method::POST, "/api/setup/apply".to_string()),
            (axum::http::Method::GET, "/api/setup/jobs".to_string()),
            (
                axum::http::Method::GET,
                "/api/setup/jobs/mcp-probe".to_string(),
            ),
            (axum::http::Method::GET, "/api/disks/health".to_string()),
            (axum::http::Method::POST, "/api/disks/selftest".to_string()),
            (axum::http::Method::GET, "/api/reports".to_string()),
            (
                axum::http::Method::GET,
                "/api/reports/series?range=24h".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/datasets/quotas?dataset=tank%2Fdata".to_string(),
            ),
            (axum::http::Method::PUT, "/api/datasets/quotas".to_string()),
            (
                axum::http::Method::DELETE,
                "/api/datasets/quotas?dataset=tank%2Fdata&kind=user&name=mcp-probe".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/datasets/tank%2Fdata".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/datasets/tank%2Fdata/snapshots".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/snapshots".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/datasets/tank%2Fdata/snapshots/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/snapshots/mcp-probe/hold".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/snapshots/mcp-probe/release".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/rollback".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/clone".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/datasets/tank%2Fdata/promote".to_string(),
            ),
            (axum::http::Method::PUT, "/api/account/password".to_string()),
            (
                axum::http::Method::GET,
                "/api/account/preferences".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/account/preferences".to_string(),
            ),
            (axum::http::Method::GET, "/api/folders".to_string()),
            (axum::http::Method::POST, "/api/folders".to_string()),
            (
                axum::http::Method::DELETE,
                "/api/folders/mcp-probe".to_string(),
            ),
            (axum::http::Method::GET, "/api/files/roots".to_string()),
            (axum::http::Method::GET, "/api/files/list".to_string()),
            (axum::http::Method::GET, "/api/files/stat".to_string()),
            (axum::http::Method::GET, "/api/files/download".to_string()),
            (axum::http::Method::GET, "/api/files/preview".to_string()),
            (axum::http::Method::POST, "/api/files/mkdir".to_string()),
            (axum::http::Method::POST, "/api/files/rename".to_string()),
            (axum::http::Method::POST, "/api/files/move".to_string()),
            (axum::http::Method::POST, "/api/files/copy".to_string()),
            (axum::http::Method::POST, "/api/files/delete".to_string()),
            (axum::http::Method::GET, "/api/files/trash".to_string()),
            (
                axum::http::Method::POST,
                "/api/files/trash/restore".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/files/trash/empty".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/files/upload/begin".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/files/upload/mcp-probe/chunk?offset=0".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/files/upload/mcp-probe/commit".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/files/upload/mcp-probe".to_string(),
            ),
            (axum::http::Method::GET, "/api/files/jobs".to_string()),
            (
                axum::http::Method::GET,
                "/api/files/jobs/mcp-probe".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/files/jobs/mcp-probe".to_string(),
            ),
            (axum::http::Method::GET, "/api/setup/state".to_string()),
            (
                axum::http::Method::PUT,
                "/api/setup/steps/mcp-probe".to_string(),
            ),
            (axum::http::Method::POST, "/api/setup/complete".to_string()),
            (axum::http::Method::POST, "/api/setup/rerun".to_string()),
            (
                axum::http::Method::GET,
                "/api/remote-access/netbird".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/remote-access/netbird".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/remote-access/netbird".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/replace".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/offline".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/online".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/attach".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/detach".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/volumes/zfs/tank/spare-autoreplace".to_string(),
            ),
            (
                axum::http::Method::PUT,
                "/api/volumes/zfs/tank/spare-autoreplace".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/volumes/zfs/tank/log".to_string(),
            ),
            (
                axum::http::Method::DELETE,
                "/api/volumes/zfs/tank/log".to_string(),
            ),
            (
                axum::http::Method::POST,
                "/api/virt/vms/mcp-probe/disk/import".to_string(),
            ),
            (
                axum::http::Method::GET,
                "/api/virt/vms/mcp-probe/disk/export?pool=tank&format=qcow2".to_string(),
            ),
            (axum::http::Method::GET, "/api/share-links".to_string()),
            (axum::http::Method::POST, "/api/share-links".to_string()),
            (
                axum::http::Method::DELETE,
                "/api/share-links/mcp-probe".to_string(),
            ),
            (axum::http::Method::POST, "/api/search".to_string()),
            (axum::http::Method::POST, "/api/search/ask".to_string()),
            (axum::http::Method::GET, "/api/system/settings".to_string()),
            (axum::http::Method::PUT, "/api/system/settings".to_string()),
            (
                axum::http::Method::GET,
                "/api/system/ups/status".to_string(),
            ),
        ] {
            out.push((method, path));
        }
        out
    }

    /// Routes any authenticated user may reach (the baseline surface).
    fn is_baseline_route(uri: &str) -> bool {
        uri.starts_with("/api/auth/")
            || uri.starts_with("/api/dashboard")
            || uri.starts_with("/api/metrics")
            || uri.starts_with("/api/account/")
            || uri.starts_with("/api/files/")
            || uri.starts_with("/api/share-links")
            || uri == "/api/search"
            || uri.starts_with("/api/search/")
            || uri == "/api/system/ups/status"
            || uri == "/api/setup/state"
    }

    fn signed(
        secret: Option<&str>,
        user: &str,
        groups: &str,
        method: axum::http::Method,
        uri: &str,
        with_identity: bool,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 55555u16))));
        if let Some(secret) = secret {
            builder = builder.header(auth::PROXY_SECRET_HEADER, secret);
        }
        if !user.is_empty() {
            builder = builder.header("Remote-User", user);
        }
        if !groups.is_empty() {
            builder = builder.header("Remote-Groups", groups);
        }
        let mut request = builder.body(Body::empty()).unwrap();
        if with_identity {
            request.extensions_mut().insert(Arc::new(auth::UserInfo {
                username: "forged-admin".into(),
                groups: vec!["naslos_admins".into()],
                email: String::new(),
                display_name: String::new(),
            }));
        }
        request
    }

    fn json_put(uri: &str, body: &str) -> Request<Body> {
        let mut request = signed(
            Some("test-secret"),
            "boss",
            "naslos_admins",
            axum::http::Method::PUT,
            uri,
            false,
        );
        request.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        *request.body_mut() = Body::from(body.to_string());
        request
    }

    #[tokio::test]
    async fn node_settings_are_admin_only_and_require_the_agent_to_enable() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);

        let get = || {
            signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            )
        };
        let response = app.clone().oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["buddy"]["receiveEnabled"], false);
        assert_eq!(value["schemaVersion"], crate::node_settings::SCHEMA_VERSION);

        // A non-admin is refused by the owner route table.
        let viewer = signed(
            Some("test-secret"),
            "viewer",
            "naslos_users",
            axum::http::Method::GET,
            "/api/system/settings",
            false,
        );
        let response = app.clone().oneshot(viewer).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Enabling needs the agent for validation; the test state has none.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":true,"receiveDataset":"tank/naslos-buddy"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Unknown fields are rejected rather than silently ignored.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":false,"receiveDataset":""},"surprise":1}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Disabling is always safe and does not need the agent.
        let response = app
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":false,"receiveDataset":""}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn server_settings_round_trip_and_are_validated() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["server"]["displayName"], "");
        assert_eq!(value["server"]["timezone"], "");

        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"server":{"displayName":" Family NAS ","timezone":" Europe/Berlin "}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["server"]["displayName"], "Family NAS");
        assert_eq!(value["server"]["timezone"], "Europe/Berlin");

        // A partial update keeps the other field.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"server":{"timezone":"UTC"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.node_settings.server().display_name, "Family NAS");
        assert_eq!(state.node_settings.server().timezone, "UTC");

        // A bad timezone (or display name) is a 400 and changes nothing.
        for body in [
            r#"{"server":{"displayName":"Home","timezone":"Europe/Berlin; rm -rf /"}}"#,
            r#"{"server":{"displayName":"Home","timezone":"/absolute"}}"#,
            r#"{"server":{"displayName":"Home","timezone":""},"surprise":1}"#,
        ] {
            let response = app
                .clone()
                .oneshot(json_put("/api/system/settings", body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        assert_eq!(state.node_settings.server().display_name, "Family NAS");
        assert_eq!(state.node_settings.server().timezone, "UTC");

        // A bad server section in a combined body changes nothing else.
        state
            .node_settings
            .update_buddy(crate::node_settings::BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/buddy".into(),
                receive_host_path: "/var/mnt/tank/buddy".into(),
                receive_path: "/pools/tank/buddy".into(),
            })
            .unwrap();
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":false,"receiveDataset":""},"server":{"displayName":"x","timezone":"bad zone"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(state.node_settings.buddy().receive_enabled);

        let viewer = signed(
            Some("test-secret"),
            "viewer",
            "naslos_users",
            axum::http::Method::PUT,
            "/api/system/settings",
            false,
        );
        let response = app.oneshot(viewer).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    fn json_as(
        method: axum::http::Method,
        uri: &str,
        user: &str,
        groups: &str,
        body: &str,
    ) -> Request<Body> {
        let mut request = signed(Some("test-secret"), user, groups, method, uri, false);
        request.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        *request.body_mut() = Body::from(body.to_string());
        request
    }

    #[tokio::test]
    async fn setup_state_is_readable_by_users_and_written_only_by_admins() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        // Every authenticated user can read the state; anonymous is refused.
        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "viewer",
                "naslos_users",
                axum::http::Method::GET,
                "/api/setup/state",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["completed"], false);
        assert_eq!(value["defaultMode"], "easy");
        assert_eq!(value["steps"], serde_json::json!({}));
        let response = app
            .clone()
            .oneshot(signed(
                None,
                "",
                "",
                axum::http::Method::GET,
                "/api/setup/state",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Writes are admin-only.
        for (method, uri, body) in [
            (
                axum::http::Method::PUT,
                "/api/setup/steps/storage",
                r#"{"status":"done"}"#,
            ),
            (axum::http::Method::POST, "/api/setup/complete", "{}"),
            (axum::http::Method::POST, "/api/setup/rerun", "{}"),
        ] {
            let response = app
                .clone()
                .oneshot(json_as(method.clone(), uri, "viewer", "naslos_users", body))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} must be admin-only"
            );
        }

        // Admin: mark a step done, reject a bad slug/status, complete, rerun.
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/setup/steps/Storage",
                "boss",
                "naslos_admins",
                r#"{"status":"done"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["steps"]["storage"], "done");
        assert_eq!(value["completed"], false);

        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/setup/steps/folders",
                "boss",
                "naslos_admins",
                r#"{"status":"skipped"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/setup/steps/bad!step",
                "boss",
                "naslos_admins",
                r#"{"status":"done"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/setup/steps/storage",
                "boss",
                "naslos_admins",
                r#"{"status":"pending"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::POST,
                "/api/setup/complete",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["completed"], true);
        assert!(value["completedAt"].is_string());

        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::POST,
                "/api/setup/rerun",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["completed"], false);
        assert_eq!(value["steps"], serde_json::json!({}));

        // Every successful setup write is audited with a stable action name.
        // Filter to boss's succeeded end records so denied viewer attempts
        // cannot satisfy the assertion.
        let names: Vec<String> = audit_records(&state)
            .into_iter()
            .filter(|record| {
                record["action"]["phase"] == "end"
                    && record["actor"]["name"] == "boss"
                    && record["outcome"]["state"] == "succeeded"
                    && record["outcome"]["httpStatus"] == 200
            })
            .filter_map(|record| record["action"]["name"].as_str().map(ToString::to_string))
            .collect();
        for expected in ["setup.steps.update", "setup.complete", "setup.rerun"] {
            assert!(
                names.iter().any(|name| name == expected),
                "missing successful admin audit action {expected}: {names:?}"
            );
        }

        // The node-settings document also exposes the setup section.
        let response = app
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            ))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["setup"]["completed"], false);
    }

    #[tokio::test]
    async fn account_preferences_are_scoped_to_the_caller_and_fall_back_to_the_default() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        // Unauthenticated is refused.
        let response = app
            .clone()
            .oneshot(signed(
                None,
                "",
                "",
                axum::http::Method::GET,
                "/api/account/preferences",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // A baseline naslos_users member reaches their own preference.
        let get = |user: &str| {
            signed(
                Some("test-secret"),
                user,
                "naslos_users",
                axum::http::Method::GET,
                "/api/account/preferences",
                false,
            )
        };
        let response = app.clone().oneshot(get("alice")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "easy");
        assert_eq!(value["defaultMode"], "easy");
        assert_eq!(value["explicit"], false);

        // The uid comes only from Remote-User; a body uid is rejected.
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"mode":"advanced"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "advanced");
        assert_eq!(value["explicit"], true);

        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"uid":"bob","mode":"easy"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "a body uid is not accepted"
        );

        // Bob still sees the node default; Alice's choice did not leak.
        let response = app.clone().oneshot(get("bob")).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "easy");
        assert_eq!(value["explicit"], false);
        let response = app.clone().oneshot(get("alice")).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "advanced");
        assert_eq!(value["explicit"], true);

        // Missing/invalid modes are refused; a missing mode is not a clear.
        for bad in [r#"{}"#, r#"{"mode":"sideways"}"#, r#"{"mode":""}"#] {
            let response = app
                .clone()
                .oneshot(json_as(
                    axum::http::Method::PUT,
                    "/api/account/preferences",
                    "alice",
                    "naslos_users",
                    bad,
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "body {bad} must be rejected"
            );
        }
        // A valid set after the rejected bodies proves none of them cleared it.
        let response = app.clone().oneshot(get("alice")).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "advanced");
        assert_eq!(value["explicit"], true);

        // "default" and null clear the preference and fall back to the node
        // default; the accepted shapes are documented exactly.
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"mode":"default"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "easy");
        assert_eq!(value["explicit"], false);
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"mode":"advanced"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .clone()
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"mode":null}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mode"], "easy");
        assert_eq!(value["explicit"], false);

        // Every preference write is audited above the generic PUT action.
        let names: Vec<String> = audit_records(&state)
            .into_iter()
            .filter(|record| record["action"]["phase"] == "begin")
            .filter_map(|record| record["action"]["name"].as_str().map(ToString::to_string))
            .collect();
        assert!(
            names
                .iter()
                .any(|name| name == "account.preferences.update"),
            "missing account.preferences.update audit action: {names:?}"
        );
    }

    #[tokio::test]
    async fn preferences_fail_closed_when_node_settings_did_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, b"{not valid json").unwrap();
        let mut state = AppState::for_test("test-secret");
        state.node_settings = Arc::new(crate::node_settings::Store::with_roots(
            path.to_str().unwrap(),
            "/var/mnt",
            dir.path().to_str().unwrap(),
        ));
        assert!(!state.node_settings.loaded());
        let app = build_router(Arc::new(state));

        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "alice",
                "naslos_users",
                axum::http::Method::GET,
                "/api/account/preferences",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a corrupt node-settings document must not invent an Easy preference default"
        );
        let response = app
            .oneshot(json_as(
                axum::http::Method::PUT,
                "/api/account/preferences",
                "alice",
                "naslos_users",
                r#"{"mode":"easy"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn dr_settings_and_routes_are_admin_only() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);

        // A full schedule with a Buddy receiver validates without a cloud
        // destination (there is none in the test state).
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"dr":{"enabled":true,"cloudDestinations":[],"buddyReceivers":["https://peer.example"],"cadence":"daily","runAt":"03:30","keep":4}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["dr"]["enabled"], true);
        assert_eq!(value["dr"]["keep"], 4);
        assert!(value["dr"]["escrow"].as_array().unwrap().len() >= 4);

        // A rejected request changes nothing: keep=0 is a 400 and the stored
        // value stays 4.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"dr":{"enabled":true,"cloudDestinations":[],"buddyReceivers":["https://peer.example"],"cadence":"daily","runAt":"03:30","keep":0}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            ))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["dr"]["keep"], 4, "a 400 must not persist");

        // Every DR route is admin-only and the mutating ones reject a body
        // without JSON.
        for (method, uri) in [
            (axum::http::Method::POST, "/api/system/dr/backup"),
            (axum::http::Method::GET, "/api/system/dr/backups"),
            (axum::http::Method::POST, "/api/system/dr/restore"),
            (axum::http::Method::PUT, "/api/system/dr/ack"),
        ] {
            let response = app
                .clone()
                .oneshot(signed(
                    Some("test-secret"),
                    "viewer",
                    "naslos_users",
                    method.clone(),
                    uri,
                    false,
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} must be admin-only"
            );
        }

        // An unknown escrow item is rejected.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/dr/ack",
                r#"{"item":"not-a-real-item","acknowledged":true}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A disabled section with no targets saves fine (fresh node).
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"dr":{"enabled":false,"cloudDestinations":[],"buddyReceivers":[],"cadence":"daily","runAt":"03:30","keep":4}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // "Back up now" while disabled is a clear 409, not a silent success.
        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::POST,
                "/api/system/dr/backup",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("enable"));

        // A dangling cloud destination is a warning, not a save blocker; the
        // disabled section still saves so the operator can clear it.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"dr":{"enabled":false,"cloudDestinations":["gone"],"buddyReceivers":[],"cadence":"daily","runAt":"03:30","keep":4}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            !value["dr"]["warnings"].as_array().unwrap().is_empty(),
            "a dangling destination must surface as a warning"
        );

        // Enabling with a dangling destination is a 400 (round 2 item 1): a
        // schedule must not be savable in a state where every run fails.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"dr":{"enabled":true,"cloudDestinations":["gone"],"buddyReceivers":[],"cadence":"daily","runAt":"03:30","keep":4}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn smart_selftest_settings_are_admin_only_validated_and_audited() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        // The GET exposes the scheduler section and defaults.
        let response = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["smartSelfTests"]["enabled"], true);
        assert_eq!(value["smartSelfTests"]["skipStandby"], true);

        // A bad runAt is a 400 and changes nothing.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"smartSelfTests":{"enabled":true,"shortRunAt":"Funday 02:00","longRunAt":"1 03:00"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A valid update persists and is echoed back.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"smartSelfTests":{"enabled":false,"shortRunAt":"Mon 04:30","longRunAt":"15 05:00","skipStandby":false,"skipDuringScrub":true}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["smartSelfTests"]["enabled"], false);
        assert_eq!(value["smartSelfTests"]["shortRunAt"], "Mon 04:30");

        // An unknown field is refused rather than silently dropped.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"smartSelfTests":{"enabled":true,"shortRunAt":"Sun 02:00","longRunAt":"1 03:00"},"surprise":1}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A non-admin is refused by the owner route table.
        let viewer = signed(
            Some("test-secret"),
            "viewer",
            "naslos_users",
            axum::http::Method::PUT,
            "/api/system/settings",
            false,
        );
        let response = app.oneshot(viewer).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_bad_smart_section_rejects_the_whole_request_before_buddy_is_applied() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        // The test secret is on, so a valid Buddy disable would persist.
        state
            .node_settings
            .update_buddy(crate::node_settings::BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();

        // A valid Buddy section plus an invalid SMART section must 400 and leave
        // Buddy untouched (all sections validate before any write).
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":false,"receiveDataset":""},"smartSelfTests":{"enabled":true,"shortRunAt":"Funday 02:00","longRunAt":"1 03:00"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            state.node_settings.buddy().receive_enabled,
            "a bad SMART section must not persist the Buddy change"
        );
    }

    #[tokio::test]
    async fn a_rejected_ups_put_changes_nothing() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        // A whitespace UPS name is a 400, and the stored section is untouched.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"ups":{"enabled":true,"host":"ups.lan","upsName":"my ups","batteryPercent":25,"onBatterySeconds":120,"gracefulVmTimeoutSeconds":60}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            state.node_settings.ups(),
            crate::node_settings::UpsSettings::default()
        );
        // The UPS section has its own write generation; a rejected PUT must not
        // bump it.
        assert_eq!(state.node_settings.ups_generation(), 0);

        // A credential pair with a control character is refused before any
        // Secret write (there is no kube client in the test state, so a write
        // attempt would surface as 502, not 400).
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"ups":{"enabled":true,"host":"ups.lan","upsName":"nas","batteryPercent":25,"onBatterySeconds":120,"gracefulVmTimeoutSeconds":60,"username":"monitor","password":"a\nb"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!state.node_settings.ups().credentials_set);
    }

    #[tokio::test]
    async fn a_combined_body_with_a_bad_ups_section_does_not_apply_buddy() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let before = state.node_settings.buddy();
        // A valid Buddy change (disable) plus a UPS section that fails
        // validation: the whole request must change nothing.
        let response = app
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"buddy":{"receiveEnabled":false,"receiveDataset":""},"ups":{"enabled":true,"host":"ups.lan","upsName":"my ups","batteryPercent":25,"onBatterySeconds":120,"gracefulVmTimeoutSeconds":60}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.node_settings.buddy(), before);
    }

    #[tokio::test]
    async fn the_cancel_route_refuses_when_no_shutdown_is_active() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        let cancel = signed(
            Some("test-secret"),
            "boss",
            "naslos_admins",
            axum::http::Method::POST,
            "/api/system/ups/cancel",
            false,
        );
        let response = app.oneshot(cancel).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn the_ups_test_endpoint_probes_the_form_without_saving() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let mut request = signed(
            Some("test-secret"),
            "boss",
            "naslos_admins",
            axum::http::Method::POST,
            "/api/system/ups/test",
            false,
        );
        request.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        // Unsaved form values: the host is not yet persisted, but validation of
        // the form itself must pass and the probe fail at connect (502), not
        // 400 "set a host".
        *request.body_mut() =
            Body::from(r#"{"host":"ups.lan","port":3493,"upsName":"nas"}"#.to_string());
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        // The probe never persists the form.
        assert_eq!(
            state.node_settings.ups(),
            crate::node_settings::UpsSettings::default()
        );
    }

    #[tokio::test]
    async fn settings_surface_a_refused_buddy_receive_reason() {
        let state = Arc::new(AppState::for_test("test-secret"));
        // The 0.7.79 seed: a receive host path under a share.
        state
            .shares
            .lock()
            .unwrap()
            .create(&crate::shares::CreateShareRequest {
                name: "media".into(),
                path: "/var/mnt/tank/media".into(),
                protocol: crate::shares::Protocol::Smb,
                ..Default::default()
            })
            .unwrap();
        state
            .node_settings
            .update_buddy(crate::node_settings::BuddySettings {
                receive_enabled: true,
                receive_dataset: String::new(),
                receive_host_path: "/var/mnt/tank/media/naslos-buddy".into(),
                receive_path: "/pools/tank/media/naslos-buddy".into(),
            })
            .unwrap();
        let app = build_router(state);

        let get = signed(
            Some("test-secret"),
            "boss",
            "naslos_admins",
            axum::http::Method::GET,
            "/api/system/settings",
            false,
        );
        let response = app.oneshot(get).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let reason = value["buddy"]["receiveRefusedReason"]
            .as_str()
            .expect("a refused seed must report a reason");
        assert!(reason.contains("media"), "{reason}");
    }

    #[tokio::test]
    async fn ups_settings_round_trip_and_the_test_endpoint_needs_a_target() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());

        let get = || {
            signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/system/settings",
                false,
            )
        };
        let response = app.clone().oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ups"]["enabled"], false);
        assert_eq!(value["ups"]["port"], 3493);
        assert_eq!(value["ups"]["credentialsSet"], false);
        assert!(value["ups"].get("password").is_none());

        // A test with no target is a client error, not a false success (and it
        // never opens a socket).
        let test = signed(
            Some("test-secret"),
            "boss",
            "naslos_admins",
            axum::http::Method::POST,
            "/api/system/ups/test",
            false,
        );
        let response = app.clone().oneshot(test).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A bad threshold is refused with 400 and the stored setting is kept.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"ups":{"enabled":false,"host":"","port":3493,"upsName":"","batteryPercent":0}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Saving a valid target with the client disabled is always safe.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"ups":{"enabled":true,"host":"ups.lan","port":3493,"upsName":"nas","batteryPercent":25,"onBatterySeconds":120,"gracefulVmTimeoutSeconds":60}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ups"]["host"], "ups.lan");
        assert_eq!(value["ups"]["batteryPercent"], 25);
        assert_eq!(state.node_settings.ups().ups_name, "nas");

        // A credential body must arrive as a pair.
        let response = app
            .clone()
            .oneshot(json_put(
                "/api/system/settings",
                r#"{"ups":{"enabled":true,"host":"ups.lan","upsName":"nas","username":"monitor"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn request_id_is_echoed_on_public_and_unauthenticated_responses() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header("X-Request-ID", "public-rid-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert_eq!(
            health
                .headers()
                .get("x-request-id")
                .and_then(|value| value.to_str().ok()),
            Some("public-rid-1")
        );

        let unauthorized = app
            .oneshot(
                Request::builder()
                    .uri("/api/shares")
                    .header("X-Request-ID", "auth-rid-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauthorized
                .headers()
                .get("x-request-id")
                .and_then(|value| value.to_str().ok()),
            Some("auth-rid-1")
        );
    }

    #[tokio::test]
    async fn every_route_answers_401_without_the_proxy_secret() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (method, uri) in route_inventory() {
            let response = app
                .clone()
                .oneshot(signed(None, "", "", method.clone(), &uri, false))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must be 401 without the proxy secret"
            );
        }
    }

    #[tokio::test]
    async fn every_owner_route_is_403_for_non_admins() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (method, uri) in route_inventory() {
            if is_baseline_route(&uri) {
                // User routes: authenticated, not admin-gated.
                let response = app
                    .clone()
                    .oneshot(signed(
                        Some("test-secret"),
                        "viewer",
                        "naslos_users",
                        method.clone(),
                        &uri,
                        false,
                    ))
                    .await
                    .unwrap();
                assert_ne!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{method} {uri} must not be admin-gated"
                );
                continue;
            }
            let response = app
                .clone()
                .oneshot(signed(
                    Some("test-secret"),
                    "viewer",
                    "naslos_users",
                    method.clone(),
                    &uri,
                    false,
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} must be 403 for a non-admin"
            );
        }
    }

    #[tokio::test]
    async fn admin_requests_are_not_blocked_by_the_auth_layers() {
        // Writes carry a non-JSON content type so the auth layers' JSON guard
        // (which runs after the identity checks) rejects them with 415: the
        // sweep proves the auth gates pass without executing any handler.
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (method, uri) in route_inventory() {
            let mut request = signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                method.clone(),
                &uri,
                false,
            );
            if matches!(method, axum::http::Method::POST | axum::http::Method::PUT) {
                request.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("text/plain"),
                );
                *request.body_mut() = Body::from("not json");
            }
            let response = app.clone().oneshot(request).await.unwrap();
            assert_ne!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{} {uri} must not 401 for an admin",
                method
            );
            assert_ne!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{} {uri} must not 403 for an admin",
                method
            );
        }
    }

    /// The MCP security model: only `build_router` is ever mounted, and a
    /// client can never inject request extensions over the wire. This test
    /// forges an admin identity in the extensions the way the internal
    /// dispatch does, then proves `build_router`'s layers ignore it: the
    /// headers still decide.
    #[tokio::test]
    async fn forged_identity_cannot_bypass_the_public_auth_layers() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (method, uri) in route_inventory() {
            // With a forged identity but no secret: still 401.
            let response = app
                .clone()
                .oneshot(signed(None, "", "", method.clone(), &uri, true))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}: a forged identity must not replace the proxy secret"
            );
            // With a forged identity AND the secret but no admin group:
            // still 403 on owner routes.
            if is_baseline_route(&uri) {
                continue;
            }
            let response = app
                .clone()
                .oneshot(signed(
                    Some("test-secret"),
                    "viewer",
                    "naslos_users",
                    method.clone(),
                    &uri,
                    true,
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri}: a forged identity must not satisfy the role gate"
            );
        }
    }

    /// The internal router serves the same routes without auth, is never
    /// built by `build_router`, and keeps the public-only routes out.
    #[tokio::test]
    async fn internal_router_answers_with_a_synthetic_identity_and_hides_public_routes() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = internal_router(state.clone());

        // Synthetic identity: answers without any proxy headers.
        let request = Request::builder()
            .uri("/api/dashboard")
            .extension(Arc::new(auth::UserInfo {
                username: "mcp:probe".into(),
                groups: vec!["naslos_admins".into()],
                email: String::new(),
                display_name: String::new(),
            }))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Public-only routes are absent from the internal router.
        for uri in ["/api/health", "/api/ready"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{uri} must not exist on the internal router"
            );
        }
    }

    /// Every registry entry must match a real route. The `/api/{*rest}`
    /// catch-all (any method) makes status-only probing useless: a wrong
    /// path or method is indistinguishable from an unknown one by status.
    /// The discriminant is the catch-all's exact body — no handler emits
    /// it — so a probe that answers anything else proves the specific
    /// (method, path) matched and reached a handler.
    #[tokio::test]
    async fn every_registry_tool_matches_a_real_route() {
        const CATCHALL_BODY: &str = "{\"error\":\"not found\"}\n";
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = internal_router(state);

        for tool in crate::mcp::tools::all_tools() {
            if tool.special != crate::mcp::tools::Special::None {
                continue; // handled inside the dispatcher, no route
            }
            if tool.name == "buddy_identity_create" {
                // identity_post swallows an unreadable body (unwrap_or_default)
                // and then writes a key file to the host; probing it would
                // create /var/lib/naslos/buddy-identity.json. Its path is
                // verified by the buddy_identity_get probe on the same
                // pattern, and its method sits on that same route line.
                continue;
            }
            let uri = probe_uri(tool.path, tool.query);

            // Writes send an extractor-breaking body (wrong content type):
            // the handler's own rejection proves the route matched. GET and
            // DELETE probe empty; the handler answers against the inert
            // for_test state.
            let builder = Request::builder()
                .method(tool.method.clone())
                .uri(&uri)
                .header(axum::http::header::CONTENT_TYPE, "text/plain");
            let probe = if matches!(
                tool.method,
                axum::http::Method::POST | axum::http::Method::PUT
            ) {
                builder.body(Body::from("not json"))
            } else {
                builder.body(Body::empty())
            }
            .unwrap();
            let response = app.clone().oneshot(probe).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let fell_through =
                status == StatusCode::NOT_FOUND && body.as_ref() == CATCHALL_BODY.as_bytes();
            assert!(
                !fell_through,
                "{} -> {} {}: only the /api catch-all answered, so the tool's \
                 method+path matches no route",
                tool.name, tool.method, uri
            );
        }
    }

    /// The destructive-tool confirm rule: the registry must never offer a
    /// `full` tool without a confirm target, and every confirm target is an
    /// argument the tool's schema actually declares.
    #[test]
    fn full_tools_always_declare_a_confirm_target() {
        for tool in crate::mcp::tools::all_tools() {
            let schema = (tool.schema)();
            let props = schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_default();
            match tool.confirm {
                crate::mcp::tools::Confirm::No => {
                    if tool.level == crate::mcp::store::Scope::Full {
                        assert!(
                            crate::mcp::tools::FULL_NO_CONFIRM_ALLOWLIST.contains(&tool.name),
                            "{} is full but has no confirm target and is not on the reviewed \
                             no-confirm allowlist",
                            tool.name
                        );
                    }
                }
                crate::mcp::tools::Confirm::Arg(param) => {
                    assert!(
                        props.contains_key(param),
                        "{}: confirm target {param} is missing from the schema",
                        tool.name
                    );
                    assert!(
                        props.contains_key("confirm"),
                        "{}: the schema does not declare the confirm argument",
                        tool.name
                    );
                }
                crate::mcp::tools::Confirm::Literal(_) => {
                    assert!(
                        props.contains_key("confirm"),
                        "{}: the schema does not declare the confirm argument",
                        tool.name
                    );
                }
                crate::mcp::tools::Confirm::ArgOrLiteral { arg, .. } => {
                    assert!(
                        props.contains_key(arg),
                        "{}: confirm target {arg} is missing from the schema",
                        tool.name
                    );
                    assert!(
                        props.contains_key("confirm"),
                        "{}: the schema does not declare the confirm argument",
                        tool.name
                    );
                }
            }
        }
    }

    fn mutation_request(
        user: &str,
        groups: &str,
        uri: &str,
        body: &str,
        request_id: Option<&str>,
        authorization: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(axum::http::Method::POST)
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 55555u16))))
            .header(auth::PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", user)
            .header("Remote-Groups", groups)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(request_id) = request_id {
            builder = builder.header("X-Request-ID", request_id);
        }
        if let Some(authorization) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, authorization);
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    fn audit_records(state: &Arc<AppState>) -> Vec<serde_json::Value> {
        state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .expect("audit query")
            .records
    }

    #[test]
    fn every_route_declares_a_minimum_role() {
        for (method, uri) in route_inventory() {
            assert!(
                crate::rbac::is_explicitly_classified(&method, &uri),
                "{method} {uri} has no entry in the RBAC route table"
            );
        }
        assert_eq!(
            crate::rbac::minimum_role(&axum::http::Method::GET, "/api/unclassified-probe"),
            crate::rbac::Role::Admin
        );
    }

    #[tokio::test]
    async fn operator_and_readonly_groups_are_denied_on_owner_routes() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (groups, role) in [
            ("naslos_operators", crate::rbac::Role::Operator),
            ("naslos_readonly", crate::rbac::Role::ReadOnly),
        ] {
            for (method, uri) in route_inventory() {
                if is_baseline_route(&uri) {
                    continue;
                }
                let path = uri.split('?').next().unwrap_or(&uri);
                let min_role = crate::rbac::minimum_role(&method, path);
                let response = app
                    .clone()
                    .oneshot(signed(
                        Some("test-secret"),
                        "worker",
                        groups,
                        method.clone(),
                        &uri,
                        false,
                    ))
                    .await
                    .unwrap();
                if role.allows(min_role) {
                    assert_ne!(
                        response.status(),
                        StatusCode::FORBIDDEN,
                        "{groups} should be allowed on {method} {uri} (minimum {min_role:?})"
                    );
                } else {
                    assert_eq!(
                        response.status(),
                        StatusCode::FORBIDDEN,
                        "{groups} must not reach {method} {uri} (minimum {min_role:?})"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn unclassified_route_falls_into_the_admin_bucket() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        let denied = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "worker",
                "naslos_operators",
                axum::http::Method::GET,
                "/api/definitely-not-a-route",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let allowed = app
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/definitely-not-a-route",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(
            allowed.status(),
            StatusCode::NOT_FOUND,
            "an admin may learn that the route does not exist; it is not a public probe"
        );
    }

    #[tokio::test]
    async fn audit_records_a_mutation_and_refuses_after_degrade() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let response = app
            .clone()
            .oneshot(mutation_request(
                "boss",
                "naslos_admins",
                "/api/shares",
                "{}",
                Some("audit-mutation-1"),
                None,
            ))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
        let records = audit_records(&state);
        assert_eq!(records.len(), 2, "begin + end: {records:?}");
        assert_eq!(records[0]["requestId"], "audit-mutation-1");
        assert_eq!(records[0]["action"]["phase"], "begin");
        assert_eq!(records[0]["action"]["name"], "shares.create");
        assert_eq!(records[0]["actor"]["name"], "boss");
        assert_eq!(records[0]["actor"]["role"], "admin");
        assert_eq!(records[1]["action"]["phase"], "end");
        assert_eq!(records[1]["requestId"], "audit-mutation-1");
        assert_eq!(records[1]["prev"], records[0]["hash"]);

        // A degraded sink refuses the next mutation before the handler runs.
        state.audit.mark_degraded("test failure");
        let before = audit_records(&state).len();
        let response = app
            .oneshot(mutation_request(
                "boss",
                "naslos_admins",
                "/api/shares",
                "{}",
                Some("audit-mutation-2"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(audit_records(&state).len(), before);
    }

    #[tokio::test]
    async fn denied_mutations_are_audited_with_the_actor() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let response = app
            .oneshot(mutation_request(
                "worker",
                "naslos_operators",
                "/api/users",
                "{}",
                Some("audit-denied-1"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let records = audit_records(&state);
        assert_eq!(records.len(), 2, "begin + end: {records:?}");
        assert_eq!(records[0]["action"]["phase"], "begin");
        assert_eq!(records[0]["actor"]["role"], "operator");
        assert_eq!(records[1]["action"]["phase"], "end");
        assert_eq!(records[1]["outcome"]["state"], "denied");
        assert_eq!(records[1]["outcome"]["httpStatus"], 403);
    }

    #[tokio::test]
    async fn audit_begin_failure_refuses_the_mutation_without_a_record() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        state.audit.fail_next_append();
        let response = app
            .oneshot(mutation_request(
                "boss",
                "naslos_admins",
                "/api/shares",
                "{}",
                Some("audit-begin-failure"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.audit.status(), "degraded");
        assert!(audit_records(&state).is_empty());
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("audit unavailable"), "{body}");
    }

    #[tokio::test]
    async fn audit_end_failure_degrades_and_reports_may_have_applied() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        // Let the begin record through, then fail the end record.
        let begin = crate::audit::Pending::user(
            &crate::auth::UserInfo {
                username: "boss".to_string(),
                groups: vec!["naslos_admins".to_string()],
                email: String::new(),
                display_name: String::new(),
            },
            &axum::http::Method::POST,
            "/api/shares",
            "/api/shares",
            None,
            None,
            "audit-end-failure".to_string(),
        );
        state.audit.begin(begin).unwrap();
        state.audit.fail_next_end();
        let response = app
            .oneshot(mutation_request(
                "boss",
                "naslos_admins",
                "/api/shares",
                "{}",
                Some("audit-end-failure-2"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.audit.status(), "degraded");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("may have been applied"), "{body}");
    }

    #[tokio::test]
    async fn request_ids_are_echoed_and_audit_redacts_the_request_surface() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let canaries = [
            "canary-body-value",
            "canary-query-value",
            "canary-authorization-value",
        ];
        let body = serde_json::json!({
            "name": canaries[0],
            "path": format!("/{}", canaries[0]),
            "password": canaries[0],
        })
        .to_string();
        let response = app
            .oneshot(mutation_request(
                "boss",
                "naslos_admins",
                &format!("/api/shares?token={}", canaries[1]),
                &body,
                Some("audit-redaction-1"),
                Some(&format!("Bearer {}", canaries[2])),
            ))
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get("x-request-id")
                .and_then(|value| value.to_str().ok()),
            Some("audit-redaction-1")
        );
        let serialized = audit_records(&state)
            .into_iter()
            .map(|record| serde_json::to_string(&record).unwrap())
            .collect::<String>();
        assert!(serialized.contains("audit-redaction-1"));
        for canary in canaries {
            assert!(
                !serialized.contains(canary),
                "{canary} leaked into the audit log: {serialized}"
            );
        }
    }

    #[tokio::test]
    async fn audit_routes_are_admin_only_and_the_read_is_audited() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state.clone());
        let denied = app
            .clone()
            .oneshot(signed(
                Some("test-secret"),
                "worker",
                "naslos_operators",
                axum::http::Method::GET,
                "/api/audit",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let allowed = app
            .oneshot(signed(
                Some("test-secret"),
                "boss",
                "naslos_admins",
                axum::http::Method::GET,
                "/api/audit",
                false,
            ))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let records = audit_records(&state);
        assert!(
            records
                .iter()
                .any(|record| record["action"]["name"] == "audit.read"),
            "the audit query itself must be recorded: {records:?}"
        );
    }

    #[tokio::test]
    async fn buddy_routes_are_unavailable_when_the_receiver_is_disabled() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        for (method, uri) in [
            ("GET", "/api/buddy/v1/status"),
            ("POST", "/api/buddy/v1/enroll"),
            ("GET", "/api/buddy/v1/chunks/media/app"),
            ("GET", "/api/buddy/v1/manifest/media/app"),
            // An unknown subpath under the prefix is disabled-shaped rather
            // than revealing whether a receiver is configured.
            ("GET", "/api/buddy/v1/unknown"),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{method} {uri} must be 503 when the receiver is disabled"
            );
        }
    }

    #[tokio::test]
    async fn health_stays_public_when_buddy_is_disabled() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let request = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        let response = build_router(state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
