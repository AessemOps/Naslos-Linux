//! naslos-files: the privileged file broker (FR-FILE).
//!
//! A1 skeleton: bearer-token API, pinned TLS/CA pattern, health/readiness,
//! LDAP identity resolution with a bounded cache, worker-process isolation,
//! dataset visibility, `.naslos/` state creation and the quiesce hook.

pub mod dataset;
pub mod identity;
pub mod naslos;
pub mod path;
pub mod server;
pub mod worker;
