use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{RuntimeError, RuntimeResult};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactManifest {
    pub schema_version: u32,
    pub artifact_digest: String,
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub snapshot_id: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub created_at_ms: i64,
}

pub fn seal_artifact(job_id: Uuid, attempt_id: Uuid, snapshot_id: String, media_type: String,
    bytes: &[u8], created_at_ms: i64) -> RuntimeResult<ArtifactManifest> {
    if snapshot_id.is_empty() || media_type.is_empty() { return Err(RuntimeError::InvalidContract("artifact snapshot and media type are required".into())); }
    Ok(ArtifactManifest {
        schema_version: 1,
        artifact_digest: format!("sha256:{}", hex::encode(Sha256::digest(bytes))),
        job_id, attempt_id, snapshot_id, media_type,
        size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX), created_at_ms,
    })
}

pub fn verify_artifact(manifest: &ArtifactManifest, bytes: &[u8]) -> RuntimeResult<()> {
    if manifest.schema_version != 1 || manifest.size_bytes != bytes.len() as u64 {
        return Err(RuntimeError::Integrity("artifact manifest metadata mismatch".into()));
    }
    let actual = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    if actual != manifest.artifact_digest { return Err(RuntimeError::Integrity("artifact digest mismatch".into())); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artifact_is_content_addressed() {
        let job = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let manifest = seal_artifact(job, attempt, "snapshot-1".into(), "text/plain".into(), b"sealed", 1).unwrap();
        verify_artifact(&manifest, b"sealed").unwrap();
        assert!(verify_artifact(&manifest, b"changed").is_err());
    }
}
