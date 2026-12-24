//! Durable, content-addressed artifact persistence.
//!
//! Files are written to a private temporary file, hashed while streaming, fsynced,
//! atomically renamed, then bound to the current SQLite lease/fencing token.
//! A database failure can leave an unreferenced blob; it cannot publish a stale
//! attempt binding. A later garbage collector may safely remove unreferenced blobs.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{artifacts::ArtifactManifest, store::{JobStore, Lease}, RuntimeError, RuntimeResult};

pub struct FileArtifactStore {
    root: PathBuf,
}

impl FileArtifactStore {
    pub fn open(root: impl AsRef<Path>) -> RuntimeResult<Self> {
        fs::create_dir_all(root.as_ref())
            .map_err(|e| RuntimeError::Integrity(format!("artifact root creation failed: {e}")))?;
        let root = fs::canonicalize(root.as_ref())
            .map_err(|e| RuntimeError::Integrity(format!("artifact root resolution failed: {e}")))?;
        if !root.is_dir() {
            return Err(RuntimeError::InvalidContract("artifact root must be a directory".into()));
        }
        Ok(Self { root })
    }

    pub fn persist<R: Read>(
        &self,
        store: &Arc<JobStore>,
        lease: &Lease,
        mut reader: R,
        snapshot_id: String,
        media_type: String,
        max_bytes: u64,
        now_ms: i64,
    ) -> RuntimeResult<ArtifactManifest> {
        if snapshot_id.is_empty() || media_type.is_empty() || max_bytes == 0 {
            return Err(RuntimeError::InvalidContract("artifact metadata and non-zero byte limit are required".into()));
        }
        store.validate_lease(lease, now_ms)?;
        let temporary = self.root.join(format!(".{}.part", Uuid::new_v4()));
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
            .map_err(|e| RuntimeError::Integrity(format!("artifact temporary file creation failed: {e}")))?;
        let result = self.write_and_publish(
            store, lease, &mut reader, file, &temporary,
            snapshot_id, media_type, max_bytes, now_ms,
        );
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn write_and_publish<R: Read>(
        &self,
        store: &Arc<JobStore>,
        lease: &Lease,
        reader: &mut R,
        mut file: File,
        temporary: &Path,
        snapshot_id: String,
        media_type: String,
        max_bytes: u64,
        now_ms: i64,
    ) -> RuntimeResult<ArtifactManifest> {
        let mut hasher = Sha256::new();
        let mut total = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer)
                .map_err(|e| RuntimeError::Integrity(format!("artifact stream read failed: {e}")))?;
            if read == 0 { break; }
            total = total.checked_add(read as u64)
                .ok_or_else(|| RuntimeError::Integrity("artifact size overflow".into()))?;
            if total > max_bytes {
                return Err(RuntimeError::InvalidContract("artifact exceeds execution storage budget".into()));
            }
            store.validate_lease(lease, unix_time_ms()?)?;
            file.write_all(&buffer[..read])
                .map_err(|e| RuntimeError::Integrity(format!("artifact write failed: {e}")))?;
            hasher.update(&buffer[..read]);
        }
        file.sync_all().map_err(|e| RuntimeError::Integrity(format!("artifact fsync failed: {e}")))?;
        drop(file);
        let hex_digest = hex::encode(hasher.finalize());
        let final_path = self.root.join(&hex_digest);
        match fs::rename(temporary, &final_path) {
            Ok(()) => {}
            Err(error) if final_path.exists() => {
                // Content-addressed destination already exists. Verify its exact
                // bytes before discarding this newly written copy.
                let existing = fs::read(&final_path)
                    .map_err(|e| RuntimeError::Integrity(format!("existing artifact read failed: {e}")))?;
                if hex::encode(Sha256::digest(&existing)) != hex_digest {
                    return Err(RuntimeError::Integrity("content-addressed artifact collision".into()));
                }
                fs::remove_file(temporary)
                    .map_err(|e| RuntimeError::Integrity(format!("temporary artifact cleanup failed: {e}")))?;
                let _ = error;
            }
            Err(error) => return Err(RuntimeError::Integrity(format!("artifact atomic publish failed: {error}"))),
        }
        File::open(&self.root)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| RuntimeError::Integrity(format!("artifact directory fsync failed: {e}")))?;

        // Recheck ownership after filesystem publication. A lease lost during
        // the final fsync leaves only an unreferenced immutable blob.
        let committed_at = unix_time_ms()?;
        store.register_artifact(lease, &hex_digest, total, &media_type, committed_at)?;
        Ok(ArtifactManifest {
            schema_version: 1,
            artifact_digest: format!("sha256:{hex_digest}"),
            job_id: lease.job_id,
            attempt_id: lease.attempt_id,
            snapshot_id,
            media_type,
            size_bytes: total,
            created_at_ms: now_ms,
        })
    }

    pub fn read_verified(&self, manifest: &ArtifactManifest) -> RuntimeResult<Vec<u8>> {
        if manifest.schema_version != 1 || !manifest.artifact_digest.starts_with("sha256:") {
            return Err(RuntimeError::Integrity("unsupported artifact manifest".into()));
        }
        let digest = &manifest.artifact_digest[7..];
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RuntimeError::Integrity("invalid artifact digest".into()));
        }
        let bytes = fs::read(self.root.join(digest))
            .map_err(|e| RuntimeError::Integrity(format!("artifact read failed: {e}")))?;
        crate::artifacts::verify_artifact(manifest, &bytes)?;
        Ok(bytes)
    }
}

fn unix_time_ms() -> RuntimeResult<i64> {
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| RuntimeError::Integrity(format!("system clock precedes epoch: {e}")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| RuntimeError::Integrity("system timestamp overflow".into()))
}
