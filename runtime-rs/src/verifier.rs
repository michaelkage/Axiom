use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{RuntimeError, RuntimeResult};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum VerificationStatus { Passed, Failed, Quarantined }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CriterionResult {
    pub criterion_id: String,
    pub passed: bool,
    pub evidence_digest: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationProof {
    pub verification_id: Uuid,
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub contract_hash: String,
    pub output_digest: String,
    pub verifier_version: String,
    pub environment_digest: String,
    pub results: Vec<CriterionResult>,
    pub status: VerificationStatus,
    pub verified_at_ms: i64,
    pub signature: String,
}

pub trait DeterministicCheck: Send + Sync {
    fn id(&self) -> &str;
    fn verify(&self, sealed_artifact: &[u8]) -> RuntimeResult<CriterionResult>;
}

pub struct Verifier {
    checks: Vec<Box<dyn DeterministicCheck>>,
}

impl Verifier {
    pub fn new(checks: Vec<Box<dyn DeterministicCheck>>) -> Self { Self { checks } }

    pub fn verify(&self, artifact: &[u8]) -> RuntimeResult<Vec<CriterionResult>> {
        if artifact.is_empty() { return Err(RuntimeError::InvalidProof); }
        let mut results = Vec::with_capacity(self.checks.len());
        for check in &self.checks {
            let result = check.verify(artifact)?;
            if result.criterion_id != check.id() {
                return Err(RuntimeError::Integrity("verifier returned evidence for a different criterion".into()));
            }
            results.push(result);
        }
        if results.is_empty() || results.iter().any(|r| !r.passed) {
            return Err(RuntimeError::InvalidProof);
        }
        Ok(results)
    }
}
