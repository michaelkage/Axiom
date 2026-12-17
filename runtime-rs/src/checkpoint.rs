use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{RuntimeError, RuntimeResult};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LedgerCheckpoint {
    pub job_id: String,
    pub through_sequence: u64,
    pub terminal_event_hash: String,
    pub key_id: String,
    pub created_at_ms: i64,
    pub signature_hex: String,
}

#[derive(Serialize)]
struct CheckpointBody<'a> {
    job_id: &'a str,
    through_sequence: u64,
    terminal_event_hash: &'a str,
    key_id: &'a str,
    created_at_ms: i64,
}

impl LedgerCheckpoint {
    pub fn sign(
        key: &[u8],
        job_id: &str,
        through_sequence: u64,
        terminal_event_hash: &str,
        key_id: &str,
        created_at_ms: i64,
    ) -> RuntimeResult<Self> {
        if key.len() < 32
            || job_id.is_empty()
            || through_sequence == 0
            || terminal_event_hash.len() != 64
            || !terminal_event_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || key_id.is_empty()
        {
            return Err(RuntimeError::Crypto);
        }

        let normalized_hash = terminal_event_hash.to_ascii_lowercase();
        let body = CheckpointBody {
            job_id,
            through_sequence,
            terminal_event_hash: &normalized_hash,
            key_id,
            created_at_ms,
        };
        let canonical = serde_json::to_vec(&body)?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&canonical);

        Ok(Self {
            job_id: job_id.into(),
            through_sequence,
            terminal_event_hash: normalized_hash,
            key_id: key_id.into(),
            created_at_ms,
            signature_hex: hex::encode(mac.finalize().into_bytes()),
        })
    }

    pub fn verify(&self, key: &[u8]) -> RuntimeResult<()> {
        if key.len() < 32
            || self.job_id.is_empty()
            || self.through_sequence == 0
            || self.terminal_event_hash.len() != 64
            || !self.terminal_event_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.key_id.is_empty()
        {
            return Err(RuntimeError::Integrity(
                "invalid checkpoint envelope".into(),
            ));
        }

        let body = CheckpointBody {
            job_id: &self.job_id,
            through_sequence: self.through_sequence,
            terminal_event_hash: &self.terminal_event_hash,
            key_id: &self.key_id,
            created_at_ms: self.created_at_ms,
        };
        let canonical = serde_json::to_vec(&body)?;
        let signature = hex::decode(&self.signature_hex).map_err(|_| {
            RuntimeError::Integrity("invalid checkpoint signature encoding".into())
        })?;
        let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
        mac.update(&canonical);
        mac.verify_slice(&signature)
            .map_err(|_| RuntimeError::Integrity("checkpoint signature mismatch".into()))
    }
}

/// Implementations must store checkpoints outside the database being protected.
/// expected_previous_sequence is a compare-and-set guard against rollback and
/// concurrent publishers. A table in the same trust domain is not an anchor.
pub trait CheckpointAnchor: Send + Sync {
    fn latest(&self, job_id: &str) -> RuntimeResult<Option<LedgerCheckpoint>>;

    fn publish(
        &self,
        checkpoint: &LedgerCheckpoint,
        expected_previous_sequence: u64,
    ) -> RuntimeResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_signature_binds_job_sequence_and_terminal_hash() {
        let key = [0x5a; 32];
        let checkpoint = LedgerCheckpoint::sign(
            &key,
            "job-1",
            7,
            &"ab".repeat(32),
            "runtime-key-1",
            1234,
        )
        .unwrap();
        checkpoint.verify(&key).unwrap();

        let uppercase = LedgerCheckpoint::sign(
            &key,
            "job-1",
            7,
            &"AB".repeat(32),
            "runtime-key-1",
            1234,
        )
        .unwrap();
        uppercase.verify(&key).unwrap();

        let mut altered = checkpoint.clone();
        altered.through_sequence = 8;
        assert!(altered.verify(&key).is_err());

        let mut altered = checkpoint;
        altered.terminal_event_hash = "cd".repeat(32);
        assert!(altered.verify(&key).is_err());
    }

    #[test]
    fn checkpoint_rejects_weak_keys_and_invalid_hashes() {
        assert!(LedgerCheckpoint::sign(
            &[1; 16],
            "job",
            1,
            &"ab".repeat(32),
            "k",
            1
        )
        .is_err());
        assert!(LedgerCheckpoint::sign(&[1; 32], "job", 1, "not-a-hash", "k", 1).is_err());
    }
}
