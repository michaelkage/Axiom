use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{RuntimeError, RuntimeResult};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerEvent {
    pub event_id: String,
    pub job_id: String,
    pub sequence: u64,
    pub event_type: String,
    pub occurred_at_ms: i64,
    pub actor: String,
    pub contract_hash: String,
    pub previous_hash: Option<String>,
    pub payload_digest: String,
    /// Hex-encoded event payload. The signed digest is recomputed from these bytes on verification.
    pub payload_hex: String,
    pub event_hash: String,
    pub signature: String,
}

#[derive(Serialize)]
struct EventBody<'a> {
    event_id: &'a str,
    job_id: &'a str,
    sequence: u64,
    event_type: &'a str,
    occurred_at_ms: i64,
    actor: &'a str,
    contract_hash: &'a str,
    previous_hash: &'a Option<String>,
    payload_digest: &'a str,
}

pub fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Hash a hex-encoded payload in bounded stack storage. Verification only needs
/// the digest, so decoding the complete payload into a heap allocation is wasteful.
fn digest_hex_payload(encoded: &str) -> RuntimeResult<String> {
    let input = encoded.as_bytes();
    if input.len() % 2 != 0 {
        return Err(RuntimeError::Integrity("invalid event payload encoding".into()));
    }

    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let mut hasher = Sha256::new();
    let mut decoded = [0_u8; 1024];
    let mut filled = 0;

    for pair in input.chunks_exact(2) {
        let high = nibble(pair[0])
            .ok_or_else(|| RuntimeError::Integrity("invalid event payload encoding".into()))?;
        let low = nibble(pair[1])
            .ok_or_else(|| RuntimeError::Integrity("invalid event payload encoding".into()))?;
        decoded[filled] = (high << 4) | low;
        filled += 1;

        if filled == decoded.len() {
            hasher.update(decoded);
            filled = 0;
        }
    }

    if filled != 0 {
        hasher.update(&decoded[..filled]);
    }

    Ok(hex::encode(hasher.finalize()))
}

pub fn sign_event(
    key: &[u8],
    event_id: &str,
    job_id: &str,
    sequence: u64,
    event_type: &str,
    occurred_at_ms: i64,
    actor: &str,
    contract_hash: &str,
    previous_hash: Option<String>,
    payload: &[u8],
) -> RuntimeResult<LedgerEvent> {
    if key.len() < 32 { return Err(RuntimeError::Crypto); }
    let payload_digest = digest(payload);
    let payload_hex = hex::encode(payload);
    let body = EventBody {
        event_id, job_id, sequence, event_type, occurred_at_ms, actor,
        contract_hash, previous_hash: &previous_hash, payload_digest: &payload_digest,
    };
    let canonical = serde_json::to_vec(&body)?;
    let event_hash = digest(&canonical);
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
    mac.update(event_hash.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    Ok(LedgerEvent {
        event_id: event_id.into(), job_id: job_id.into(), sequence, event_type: event_type.into(),
        occurred_at_ms, actor: actor.into(), contract_hash: contract_hash.into(),
        previous_hash, payload_digest, payload_hex, event_hash, signature,
    })
}

pub fn verify_event(key: &[u8], event: &LedgerEvent) -> RuntimeResult<()> {
    if key.len() < 32 { return Err(RuntimeError::Crypto); }
    if digest_hex_payload(&event.payload_hex)? != event.payload_digest {
        return Err(RuntimeError::Integrity("event payload digest mismatch".into()));
    }
    let body = EventBody {
        event_id: &event.event_id, job_id: &event.job_id, sequence: event.sequence,
        event_type: &event.event_type, occurred_at_ms: event.occurred_at_ms,
        actor: &event.actor, contract_hash: &event.contract_hash,
        previous_hash: &event.previous_hash, payload_digest: &event.payload_digest,
    };
    let canonical = serde_json::to_vec(&body)?;
    let expected_hash = digest(&canonical);
    if expected_hash != event.event_hash { return Err(RuntimeError::Integrity("event hash mismatch".into())); }
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| RuntimeError::Crypto)?;
    mac.update(expected_hash.as_bytes());
    let signature = hex::decode(&event.signature).map_err(|_| RuntimeError::Integrity("invalid signature encoding".into()))?;
    mac.verify_slice(&signature).map_err(|_| RuntimeError::Integrity("event signature mismatch".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_event_detects_mutation() {
        let key = [7_u8; 32];
        let mut event = sign_event(&key, "e1", "j1", 1, "CREATED", 10, "runtime", "abc", None, b"{}").unwrap();
        verify_event(&key, &event).unwrap();
        event.actor = "attacker".into();
        assert!(verify_event(&key, &event).is_err());
    }

    #[test]
    fn signed_event_detects_payload_tampering() {
        let key = [3_u8; 32];
        let mut event = sign_event(&key, "e2", "j1", 2, "STATE_TRANSITION", 11,
            "runtime", "abc", Some("previous".into()), br#"{\"to\":\"QUEUED\"}"#).unwrap();
        verify_event(&key, &event).unwrap();
        event.payload_hex = hex::encode(br#"{\"to\":\"COMMITTED\"}"#);
        assert!(verify_event(&key, &event).is_err());
    }


    #[test]
    fn streaming_payload_digest_handles_large_payloads_and_rejects_invalid_hex() {
        let payload = vec![0xa5; 8193];
        let encoded = hex::encode(&payload);
        assert_eq!(digest_hex_payload(&encoded).unwrap(), digest(&payload));
        assert!(digest_hex_payload("abc").is_err());
        assert!(digest_hex_payload("0g").is_err());
    }

    #[test]
    fn short_signing_key_is_rejected() {
        assert!(sign_event(&[1; 16], "e", "j", 1, "X", 1, "runtime", "h", None, b"").is_err());
    }
}
