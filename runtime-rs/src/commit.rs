use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{contract::CommitMode, error::{RuntimeError, RuntimeResult}, verifier::CriterionResult};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationProof {
    pub verification_id: Uuid,
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub contract_hash: String,
    pub output_digest: String,
    pub base_revision: String,
    pub verifier_version: String,
    pub environment_digest: String,
    pub results: Vec<CriterionResult>,
    pub verified_at_ms: i64,
    pub signature: String,
}

impl VerificationProof {
    pub fn sign(&mut self, key: &[u8]) -> RuntimeResult<()> {
        if key.len() < 32 || self.results.is_empty() || self.results.iter().any(|r| !r.passed) {
            return Err(RuntimeError::InvalidProof);
        }
        self.signature.clear();
        let body = self.signing_bytes()?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&body);
        self.signature = hex::encode(mac.finalize().into_bytes());
        Ok(())
    }

    pub fn verify(&self, key: &[u8]) -> RuntimeResult<()> {
        if key.len() < 32 || self.results.is_empty() || self.results.iter().any(|r| !r.passed) {
            return Err(RuntimeError::InvalidProof);
        }
        let body = self.signing_bytes()?;
        let signature = hex::decode(&self.signature).map_err(|_| RuntimeError::InvalidProof)?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&body);
        mac.verify_slice(&signature).map_err(|_| RuntimeError::InvalidProof)
    }

    fn signing_bytes(&self) -> RuntimeResult<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            self.verification_id, self.job_id, self.attempt_id, &self.contract_hash,
            &self.output_digest, &self.base_revision, &self.verifier_version,
            &self.environment_digest, &self.results, self.verified_at_ms
        ))?)
    }
}

#[derive(Clone, Debug)]
pub struct CommitRequest {
    pub mode: CommitMode,
    pub expected_contract_hash: String,
    pub expected_output_digest: String,
    pub approval_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitReceipt {
    pub commit_id: Uuid,
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub output_digest: String,
    pub previous_revision: String,
    pub resulting_revision: String,
    pub committed_at_ms: i64,
}

pub trait CommitTarget: Send + Sync {
    fn current_revision(&self) -> RuntimeResult<String>;
    /// Must compare the current revision with expected_revision atomically.
    fn promote(&self, expected_revision: &str, artifact_digest: &str) -> RuntimeResult<String>;
}

pub fn authorize_commit(proof: &VerificationProof, key: &[u8], request: &CommitRequest,
    current_base_revision: &str) -> RuntimeResult<()> {
    proof.verify(key)?;
    if request.mode == CommitMode::Never { return Err(RuntimeError::InvalidProof); }
    if proof.contract_hash != request.expected_contract_hash || proof.output_digest != request.expected_output_digest {
        return Err(RuntimeError::InvalidProof);
    }
    if proof.base_revision != current_base_revision {
        return Err(RuntimeError::Integrity("target base revision changed; rebase and reverify".into()));
    }
    if request.mode == CommitMode::HumanApproval && request.approval_digest.as_deref() != Some(proof.output_digest.as_str()) {
        return Err(RuntimeError::InvalidProof);
    }
    Ok(())
}

pub fn commit_verified<T: CommitTarget>(
    target: &T, proof: &VerificationProof, key: &[u8], request: &CommitRequest, committed_at_ms: i64,
) -> RuntimeResult<CommitReceipt> {
    let current = target.current_revision()?;
    authorize_commit(proof, key, request, &current)?;
    let resulting = target.promote(&current, &proof.output_digest)?;
    Ok(CommitReceipt {
        commit_id: Uuid::new_v4(), job_id: proof.job_id, attempt_id: proof.attempt_id,
        output_digest: proof.output_digest.clone(), previous_revision: current,
        resulting_revision: resulting, committed_at_ms,
    })
}

pub fn digest_revision(bytes: &[u8]) -> String { hex::encode(Sha256::digest(bytes)) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_is_bound_to_output_and_base_revision() {
        let key = [4_u8; 32];
        let mut proof = VerificationProof {
            verification_id: Uuid::new_v4(), job_id: Uuid::new_v4(), attempt_id: Uuid::new_v4(),
            contract_hash: "contract".into(), output_digest: "sha256:output".into(),
            base_revision: "rev-1".into(), verifier_version: "1".into(), environment_digest: "env".into(),
            results: vec![CriterionResult { criterion_id: "tests".into(), passed: true, evidence_digest: "evidence".into(), detail: "passed".into() }],
            verified_at_ms: 10, signature: String::new(),
        };
        proof.sign(&key).unwrap();
        let request = CommitRequest { mode: CommitMode::Automatic, expected_contract_hash: "contract".into(),
            expected_output_digest: "sha256:output".into(), approval_digest: None };
        authorize_commit(&proof, &key, &request, "rev-1").unwrap();
        assert!(authorize_commit(&proof, &key, &request, "rev-2").is_err());
    }
}
