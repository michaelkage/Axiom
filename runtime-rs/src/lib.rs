//! Axiom's deterministic execution kernel.
//!
//! The domain layer owns job contracts and lifecycle invariants. Infrastructure
//! adapters are explicit traits; the core never assumes an unavailable OS control.

pub mod approval;
pub mod artifacts;
pub mod commit;
pub mod checkpoint;
pub mod contract;
pub mod error;
pub mod ledger;
pub mod postgres_coordinator;
pub mod sandbox;
pub mod scheduler;
pub mod state;
pub mod store;
pub mod verifier;

pub use contract::{JobContract, ResourceBudget};
pub use error::{RuntimeError, RuntimeResult};
pub use postgres_coordinator::{AttemptResultStatus, CloudClaim, PostgresCoordinator};
pub use state::{AttemptId, JobId, JobState};
pub use store::{JobSnapshot, JobStore, Lease};
