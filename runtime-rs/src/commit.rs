use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    contract::CommitMode,
    approval::ApprovalNonceStore,
    error::{RuntimeError, RuntimeResult},
    verifier::CriterionResult,
};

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
    pub commit_mode: CommitMode,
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
            self.verification_id,
            self.job_id,
            self.attempt_id,
            &self.contract_hash,
            &self.output_digest,
            &self.base_revision,
            &self.verifier_version,
            &self.environment_digest,
            &self.commit_mode,
            &self.results,
            self.verified_at_ms,
        ))?)
    }
}

/// Approval is a separately signed, expiring authorization. The approval key
/// must be controlled by the approval service, not the execution worker.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalProof {
    pub approval_id: Uuid,
    pub approver_id: String,
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub contract_hash: String,
    pub output_digest: String,
    pub base_revision: String,
    pub approved_at_ms: i64,
    pub expires_at_ms: i64,
    pub nonce: String,
    pub signature: String,
}

impl ApprovalProof {
    fn validate(&self) -> RuntimeResult<()> {
        if self.approval_id.is_nil()
            || self.approver_id.trim().is_empty()
            || self.approver_id.len() > 256
            || self.nonce.trim().is_empty()
            || self.nonce.len() > 256
            || self.expires_at_ms <= self.approved_at_ms
        {
            return Err(RuntimeError::InvalidProof);
        }
        Ok(())
    }

    pub fn sign(&mut self, key: &[u8]) -> RuntimeResult<()> {
        if key.len() < 32 {
            return Err(RuntimeError::InvalidProof);
        }
        self.validate()?;
        self.signature.clear();
        let body = self.signing_bytes()?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&body);
        self.signature = hex::encode(mac.finalize().into_bytes());
        Ok(())
    }

    pub fn verify(&self, key: &[u8]) -> RuntimeResult<()> {
        if key.len() < 32 {
            return Err(RuntimeError::InvalidProof);
        }
        self.validate()?;
        let body = self.signing_bytes()?;
        let signature = hex::decode(&self.signature).map_err(|_| RuntimeError::InvalidProof)?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&body);
        mac.verify_slice(&signature).map_err(|_| RuntimeError::InvalidProof)
    }

    fn signing_bytes(&self) -> RuntimeResult<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            self.approval_id,
            &self.approver_id,
            self.job_id,
            self.attempt_id,
            &self.contract_hash,
            &self.output_digest,
            &self.base_revision,
            self.approved_at_ms,
            self.expires_at_ms,
            &self.nonce,
        ))?)
    }
}

#[derive(Clone, Debug)]
pub struct CommitRequest {
    pub mode: CommitMode,
    pub expected_contract_hash: String,
    pub expected_output_digest: String,
    pub approval: Option<ApprovalProof>,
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

pub fn authorize_commit(
    proof: &VerificationProof,
    verifier_key: &[u8],
    approval_key: Option<&[u8]>,
    request: &CommitRequest,
    current_base_revision: &str,
    now_ms: i64,
) -> RuntimeResult<()> {
    proof.verify(verifier_key)?;
    if proof.commit_mode != request.mode || request.mode == CommitMode::Never {
        return Err(RuntimeError::InvalidProof);
    }
    if proof.contract_hash != request.expected_contract_hash
        || proof.output_digest != request.expected_output_digest
    {
        return Err(RuntimeError::InvalidProof);
    }
    if proof.base_revision != current_base_revision {
        return Err(RuntimeError::Integrity(
            "target base revision changed; rebase and reverify".into(),
        ));
    }

    match request.mode {
        CommitMode::Automatic => {
            if request.approval.is_some() {
                return Err(RuntimeError::InvalidProof);
            }
        }
        CommitMode::HumanApproval => {
            let approval = request.approval.as_ref().ok_or(RuntimeError::InvalidProof)?;
            let key = approval_key.ok_or(RuntimeError::InvalidProof)?;
            approval.verify(key)?;
            if approval.job_id != proof.job_id
                || approval.attempt_id != proof.attempt_id
                || approval.contract_hash != proof.contract_hash
                || approval.output_digest != proof.output_digest
                || approval.base_revision != proof.base_revision
                || approval.approved_at_ms > now_ms
                || approval.expires_at_ms <= now_ms
            {
                return Err(RuntimeError::InvalidProof);
            }
        }
        CommitMode::Never => return Err(RuntimeError::InvalidProof),
    }
    Ok(())
}

pub fn commit_verified<T: CommitTarget>(
    target: &T,
    proof: &VerificationProof,
    verifier_key: &[u8],
    approval_key: Option<&[u8]>,
    request: &CommitRequest,
    committed_at_ms: i64,
) -> RuntimeResult<CommitReceipt> {
    if request.mode == CommitMode::HumanApproval {
        return Err(RuntimeError::InvalidProof);
    }
    let current = target.current_revision()?;
    authorize_commit(
        proof,
        verifier_key,
        approval_key,
        request,
        &current,
        committed_at_ms,
    )?;
    let resulting = target.promote(&current, &proof.output_digest)?;
    Ok(CommitReceipt {
        commit_id: Uuid::new_v4(),
        job_id: proof.job_id,
        attempt_id: proof.attempt_id,
        output_digest: proof.output_digest.clone(),
        previous_revision: current,
        resulting_revision: resulting,
        committed_at_ms,
    })
}


/// Commits a verified artifact while atomically consuming its human approval.
/// The nonce is burned before promotion; a failed promotion requires a fresh
/// approval. This is intentional fail-safe behavior, not a retry token.
pub fn commit_verified_with_approval<T: CommitTarget, N: ApprovalNonceStore>(
    target: &T,
    nonce_store: &N,
    proof: &VerificationProof,
    verifier_key: &[u8],
    approval_key: Option<&[u8]>,
    request: &CommitRequest,
) -> RuntimeResult<CommitReceipt> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| RuntimeError::Integrity("system clock precedes Unix epoch".into()))?
        .as_millis()
        .try_into()
        .map_err(|_| RuntimeError::Integrity("system clock is outside supported range".into()))?;
    commit_verified_with_approval_at(
        target, nonce_store, proof, verifier_key, approval_key, request, now_ms,
    )
}

/// Deterministic clock-injected implementation kept private so callers cannot
/// backdate approval validation. Production callers must use the system-clock
/// entry point above; tests exercise boundary timestamps through this helper.
fn commit_verified_with_approval_at<T: CommitTarget, N: ApprovalNonceStore>(
    target: &T,
    nonce_store: &N,
    proof: &VerificationProof,
    verifier_key: &[u8],
    approval_key: Option<&[u8]>,
    request: &CommitRequest,
    committed_at_ms: i64,
) -> RuntimeResult<CommitReceipt> {
    let current = target.current_revision()?;
    authorize_commit(proof, verifier_key, approval_key, request, &current, committed_at_ms)?;
    if request.mode == CommitMode::HumanApproval {
        let approval = request.approval.as_ref().ok_or(RuntimeError::InvalidProof)?;
        nonce_store.consume(approval.approval_id, &approval.nonce, approval.expires_at_ms, committed_at_ms)?;
    }
    let resulting = target.promote(&current, &proof.output_digest)?;
    Ok(CommitReceipt {
        commit_id: Uuid::new_v4(),
        job_id: proof.job_id,
        attempt_id: proof.attempt_id,
        output_digest: proof.output_digest.clone(),
        previous_revision: current,
        resulting_revision: resulting,
        committed_at_ms,
    })
}

pub fn digest_revision(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified_proof(mode: CommitMode) -> (VerificationProof, [u8; 32]) {
        let key = [4_u8; 32];
        let mut proof = VerificationProof {
            verification_id: Uuid::new_v4(),
            job_id: Uuid::new_v4(),
            attempt_id: Uuid::new_v4(),
            contract_hash: "contract".into(),
            output_digest: "sha256:output".into(),
            base_revision: "rev-1".into(),
            verifier_version: "1".into(),
            environment_digest: "env".into(),
            commit_mode: mode,
            results: vec![CriterionResult {
                criterion_id: "tests".into(),
                passed: true,
                evidence_digest: "evidence".into(),
                detail: "passed".into(),
            }],
            verified_at_ms: 10,
            signature: String::new(),
        };
        proof.sign(&key).unwrap();
        (proof, key)
    }

    #[test]
    fn proof_binds_output_base_and_commit_policy() {
        let (proof, key) = verified_proof(CommitMode::Automatic);
        let request = CommitRequest {
            mode: CommitMode::Automatic,
            expected_contract_hash: "contract".into(),
            expected_output_digest: "sha256:output".into(),
            approval: None,
        };
        authorize_commit(&proof, &key, None, &request, "rev-1", 20).unwrap();
        assert!(authorize_commit(&proof, &key, None, &request, "rev-2", 20).is_err());

        let mut changed_policy = proof.clone();
        changed_policy.commit_mode = CommitMode::HumanApproval;
        assert!(changed_policy.verify(&key).is_err());

        let bypass = CommitRequest { mode: CommitMode::Automatic, ..request.clone() };
        let (approval_required_proof, approval_verifier_key) =
            verified_proof(CommitMode::HumanApproval);
        assert!(authorize_commit(
            &approval_required_proof,
            &approval_verifier_key,
            None,
            &bypass,
            "rev-1",
            20,
        ).is_err());
    }

    struct TestTarget(std::sync::Mutex<String>);

    impl CommitTarget for TestTarget {
        fn current_revision(&self) -> RuntimeResult<String> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn promote(&self, expected_revision: &str, artifact_digest: &str) -> RuntimeResult<String> {
            let mut current = self.0.lock().unwrap();
            if *current != expected_revision {
                return Err(RuntimeError::Integrity("revision compare-and-set failed".into()));
            }
            *current = format!("promoted:{artifact_digest}");
            Ok(current.clone())
        }
    }

    #[test]
    fn human_approval_commit_is_consumed_exactly_once() {
        let (proof, verifier_key) = verified_proof(CommitMode::HumanApproval);
        let approval_key = [9_u8; 32];
        let mut approval = ApprovalProof {
            approval_id: Uuid::new_v4(),
            approver_id: "reviewer".into(),
            job_id: proof.job_id,
            attempt_id: proof.attempt_id,
            contract_hash: proof.contract_hash.clone(),
            output_digest: proof.output_digest.clone(),
            base_revision: proof.base_revision.clone(),
            approved_at_ms: 20,
            expires_at_ms: 100,
            nonce: "single-use-nonce".into(),
            signature: String::new(),
        };
        approval.sign(&approval_key).unwrap();
        let request = CommitRequest {
            mode: CommitMode::HumanApproval,
            expected_contract_hash: proof.contract_hash.clone(),
            expected_output_digest: proof.output_digest.clone(),
            approval: Some(approval),
        };
        let dir = tempfile::tempdir().unwrap();
        let nonce_store = crate::approval::SqliteApprovalNonceStore::open(
            dir.path().join("approval-consumption.sqlite")
        ).unwrap();
        let target = TestTarget(std::sync::Mutex::new("rev-1".into()));

        let receipt = commit_verified_with_approval_at(
            &target, &nonce_store, &proof, &verifier_key, Some(&approval_key), &request, 50,
        ).unwrap();
        assert_eq!(receipt.previous_revision, "rev-1");
        assert_eq!(target.current_revision().unwrap(), "promoted:sha256:output");

        let replay_target = TestTarget(std::sync::Mutex::new("rev-1".into()));
        assert!(matches!(
            commit_verified_with_approval_at(
                &replay_target, &nonce_store, &proof, &verifier_key, Some(&approval_key), &request, 51,
            ),
            Err(RuntimeError::InvalidProof)
        ));
        assert_eq!(replay_target.current_revision().unwrap(), "rev-1");
    }

    struct FailingTarget;

    impl CommitTarget for FailingTarget {
        fn current_revision(&self) -> RuntimeResult<String> {
            Ok("rev-1".into())
        }

        fn promote(&self, _expected_revision: &str, _artifact_digest: &str) -> RuntimeResult<String> {
            Err(RuntimeError::Integrity("simulated promotion failure".into()))
        }
    }

    #[test]
    fn failed_promotion_burns_human_approval_and_cannot_be_replayed() {
        let (proof, verifier_key) = verified_proof(CommitMode::HumanApproval);
        let approval_key = [7_u8; 32];
        let mut approval = ApprovalProof {
            approval_id: Uuid::new_v4(),
            approver_id: "reviewer".into(),
            job_id: proof.job_id,
            attempt_id: proof.attempt_id,
            contract_hash: proof.contract_hash.clone(),
            output_digest: proof.output_digest.clone(),
            base_revision: proof.base_revision.clone(),
            approved_at_ms: 20,
            expires_at_ms: 100,
            nonce: "burn-on-failure".into(),
            signature: String::new(),
        };
        approval.sign(&approval_key).unwrap();
        let request = CommitRequest {
            mode: CommitMode::HumanApproval,
            expected_contract_hash: proof.contract_hash.clone(),
            expected_output_digest: proof.output_digest.clone(),
            approval: Some(approval),
        };
        let dir = tempfile::tempdir().unwrap();
        let nonce_store = crate::approval::SqliteApprovalNonceStore::open(
            dir.path().join("approval-consumption.sqlite")
        ).unwrap();

        assert!(matches!(
            commit_verified_with_approval_at(
                &FailingTarget, &nonce_store, &proof, &verifier_key,
                Some(&approval_key), &request, 50,
            ),
            Err(RuntimeError::Integrity(_))
        ));

        let retry_target = TestTarget(std::sync::Mutex::new("rev-1".into()));
        assert!(matches!(
            commit_verified_with_approval_at(
                &retry_target, &nonce_store, &proof, &verifier_key,
                Some(&approval_key), &request, 51,
            ),
            Err(RuntimeError::InvalidProof)
        ));
        assert_eq!(retry_target.current_revision().unwrap(), "rev-1");
    }

    #[test]
    fn public_commit_entrypoint_does_not_accept_caller_backdated_time() {
        let (proof, verifier_key) = verified_proof(CommitMode::HumanApproval);
        let approval_key = [6_u8; 32];
        let mut approval = ApprovalProof {
            approval_id: Uuid::new_v4(),
            approver_id: "reviewer".into(),
            job_id: proof.job_id,
            attempt_id: proof.attempt_id,
            contract_hash: proof.contract_hash.clone(),
            output_digest: proof.output_digest.clone(),
            base_revision: proof.base_revision.clone(),
            approved_at_ms: 1,
            expires_at_ms: 2,
            nonce: "already-expired".into(),
            signature: String::new(),
        };
        approval.sign(&approval_key).unwrap();
        let request = CommitRequest {
            mode: CommitMode::HumanApproval,
            expected_contract_hash: proof.contract_hash.clone(),
            expected_output_digest: proof.output_digest.clone(),
            approval: Some(approval),
        };
        let dir = tempfile::tempdir().unwrap();
        let nonce_store = crate::approval::SqliteApprovalNonceStore::open(
            dir.path().join("approval-consumption.sqlite")
        ).unwrap();
        let target = TestTarget(std::sync::Mutex::new("rev-1".into()));

        assert!(matches!(
            commit_verified_with_approval(
                &target, &nonce_store, &proof, &verifier_key, Some(&approval_key), &request,
            ),
            Err(RuntimeError::InvalidProof)
        ));
        assert_eq!(target.current_revision().unwrap(), "rev-1");
    }

    #[test]
    fn human_approval_is_signed_scoped_and_expires() {
        let (proof, verifier_key) = verified_proof(CommitMode::HumanApproval);
        let approval_key = [8_u8; 32];
        let mut approval = ApprovalProof {
            approval_id: Uuid::new_v4(),
            approver_id: "user:reviewer-1".into(),
            job_id: proof.job_id,
            attempt_id: proof.attempt_id,
            contract_hash: proof.contract_hash.clone(),
            output_digest: proof.output_digest.clone(),
            base_revision: proof.base_revision.clone(),
            approved_at_ms: 20,
            expires_at_ms: 100,
            nonce: "approval-nonce-unique".into(),
            signature: String::new(),
        };
        approval.sign(&approval_key).unwrap();
        let request = CommitRequest {
            mode: CommitMode::HumanApproval,
            expected_contract_hash: proof.contract_hash.clone(),
            expected_output_digest: proof.output_digest.clone(),
            approval: Some(approval.clone()),
        };
        authorize_commit(
            &proof,
            &verifier_key,
            Some(&approval_key),
            &request,
            "rev-1",
            50,
        )
        .unwrap();
        assert!(authorize_commit(
            &proof,
            &verifier_key,
            Some(&approval_key),
            &request,
            "rev-1",
            100,
        )
        .is_err());

        let mut oversized = approval.clone();
        oversized.nonce = "n".repeat(257);
        assert!(oversized.verify(&approval_key).is_err());

        let mut missing_id = approval.clone();
        missing_id.approval_id = Uuid::nil();
        assert!(missing_id.verify(&approval_key).is_err());

        let mut oversized_approver = approval.clone();
        oversized_approver.approver_id = "a".repeat(257);
        assert!(oversized_approver.verify(&approval_key).is_err());

        let mut altered = approval;
        altered.output_digest = "different-output".into();
        let tampered_request = CommitRequest {
            approval: Some(altered),
            ..request
        };
        assert!(authorize_commit(
            &proof,
            &verifier_key,
            Some(&approval_key),
            &tampered_request,
            "rev-1",
            50,
        )
        .is_err());
    }
}
