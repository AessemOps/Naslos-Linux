//! naslos-files: the privileged file broker (FR-FILE).
//!
//! Bearer-token API, pinned TLS/CA, LDAP identity resolution with a bounded
//! cache, worker-process isolation, dataset visibility, `.naslos/` state,
//! quiesce hooks, the file operations (A2) and cancellable move/copy jobs.

pub mod dataset;
pub mod extract;
pub mod fsops;
pub mod identity;
pub mod index;
pub mod jobs;
pub mod naslos;
pub mod ops;
pub mod path;
pub mod server;
pub mod worker;
pub mod zipstream;
