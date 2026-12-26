//! Axiom's deterministic execution kernel.
//!
//! The domain layer owns job contracts and lifecycle invariants. Infrastructure
//! adapters are explicit traits; the core never assumes an unavailable OS control.

pub mod approval;
pub mod artifacts;
pub mod artifact_store;
pub mod commit;
pub mod checkpoint;
pub mod contract;
pub mod error;
pub mod durability;
pub mod execution;
pub mod ledger;
#[cfg(target_os = "linux")]
pub mod linux_cgroup;
#[cfg(target_os = "linux")]
pub mod linux_sandbox;
pub mod sandbox;
pub mod sandbox_backend;
pub mod scheduler;
pub mod state;
#[cfg(target_os = "linux")]
pub mod startup;
pub mod store;
pub mod verifier;

pub use contract::{JobContract, ResourceBudget};
pub use error::{RuntimeError, RuntimeResult};
pub use state::{AttemptId, JobId, JobState};
pub use store::{JobSnapshot, JobStore, Lease};
