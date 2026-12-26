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
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;
use tokio_util::sync::CancellationToken;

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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
                .map_err(|e| RuntimeError::Integrity(format!("artifact root permission hardening failed: {e}")))?;
        }
        Ok(Self { root })
    }

    pub fn persist<R: Read>(
        &self,
        store: &Arc<JobStore>,
        lease: &Lease,
        reader: R,
        snapshot_id: String,
        media_type: String,
        max_bytes: u64,
        now_ms: i64,
    ) -> RuntimeResult<ArtifactManifest> {
        self.persist_inner(
            store, lease, reader, snapshot_id, media_type, max_bytes, now_ms, None,
        )
    }

    /// Cancellable variant used by worker execution. Cancellation is checked
    /// between bounded reads and immediately before publication/binding.
    pub fn persist_cancellable<R: Read>(
        &self,
        store: &Arc<JobStore>,
        lease: &Lease,
        reader: R,
        snapshot_id: String,
        media_type: String,
        max_bytes: u64,
        now_ms: i64,
        cancellation: CancellationToken,
    ) -> RuntimeResult<ArtifactManifest> {
        self.persist_inner(
            store, lease, reader, snapshot_id, media_type, max_bytes, now_ms,
            Some(cancellation),
        )
    }

    fn persist_inner<R: Read>(
        &self,
        store: &Arc<JobStore>,
        lease: &Lease,
        mut reader: R,
        snapshot_id: String,
        media_type: String,
        max_bytes: u64,
        now_ms: i64,
        cancellation: Option<CancellationToken>,
    ) -> RuntimeResult<ArtifactManifest> {
        if snapshot_id.is_empty() || media_type.is_empty() || max_bytes == 0 {
            return Err(RuntimeError::InvalidContract("artifact metadata and non-zero byte limit are required".into()));
        }
        store.validate_lease(lease, now_ms)?;
        let temporary = self.root.join(format!(".{}.part", Uuid::new_v4()));
        let file = create_private_temp(&temporary)
            .map_err(|e| RuntimeError::Integrity(format!("artifact temporary file creation failed: {e}")))?;
        let result = self.write_and_publish(
            store, lease, &mut reader, file, &temporary,
            snapshot_id, media_type, max_bytes, now_ms, cancellation,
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
        cancellation: Option<CancellationToken>,
    ) -> RuntimeResult<ArtifactManifest> {
        let mut hasher = Sha256::new();
        let mut total = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            if cancellation.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(RuntimeError::Cancelled);
            }
            let read = reader.read(&mut buffer)
                .map_err(|e| RuntimeError::Integrity(format!("artifact stream read failed: {e}")))?;
            if read == 0 { break; }
            if cancellation.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(RuntimeError::Cancelled);
            }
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
        if cancellation.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(RuntimeError::Cancelled);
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

        if cancellation.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(RuntimeError::Cancelled);
        }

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

    /// Remove unreferenced blobs and abandoned temporary files older than the
    /// caller-supplied grace period. Choose a grace period longer than the
    /// maximum expected upload duration so active writers are never collected.
    pub fn collect_orphans(&self, store: &JobStore, grace: Duration) -> RuntimeResult<usize> {
        let committed = store.artifact_digests()?;
        let cutoff = SystemTime::now().checked_sub(grace)
            .ok_or_else(|| RuntimeError::InvalidContract("artifact GC grace period is too large".into()))?;
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.root)
            .map_err(|e| RuntimeError::Integrity(format!("artifact directory scan failed: {e}")))? {
            let entry = entry.map_err(|e| RuntimeError::Integrity(format!("artifact directory entry failed: {e}")))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = entry.file_type()
                .map_err(|e| RuntimeError::Integrity(format!("artifact file type lookup failed: {e}")))?;
            if !metadata.is_file() { continue; }
            let is_temp = name.starts_with('.') && name.ends_with(".part");
            let is_digest = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
            if !is_temp && !is_digest { continue; }
            if is_digest && committed.contains(&name) { continue; }
            let modified = entry.metadata()
                .and_then(|metadata| metadata.modified())
                .map_err(|e| RuntimeError::Integrity(format!("artifact modification time unavailable: {e}")))?;
            if modified <= cutoff {
                fs::remove_file(entry.path())
                    .map_err(|e| RuntimeError::Integrity(format!("orphan artifact removal failed: {e}")))?;
                removed += 1;
            }
        }
        if removed > 0 {
            File::open(&self.root)
                .and_then(|directory| directory.sync_all())
                .map_err(|e| RuntimeError::Integrity(format!("artifact GC directory fsync failed: {e}")))?;
        }
        Ok(removed)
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

fn create_private_temp(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn unix_time_ms() -> RuntimeResult<i64> {
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| RuntimeError::Integrity(format!("system clock precedes epoch: {e}")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| RuntimeError::Integrity("system timestamp overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{
        AcceptanceCriterion, CommitMode, CriterionKind, FilesystemIsolation, IsolationPolicy,
        JobContract, NetworkIsolation, ResourceBudget, Trigger,
    };
    use crate::state::JobState;
    use std::collections::BTreeMap;

    fn test_contract(now: i64) -> JobContract {
        JobContract {
            schema_version: 1,
            job_id: Uuid::new_v4(),
            idempotency_key: Uuid::new_v4().to_string(),
            tenant_id: "test".into(),
            created_at_ms: now,
            expires_at_ms: None,
            description: "artifact persistence test".into(),
            desired_outcome: serde_json::json!({"artifact": true}),
            plugin_id: "test.plugin".into(),
            plugin_version: "1".into(),
            trigger: Trigger::Immediate,
            budget: ResourceBudget {
                max_wall_time_ms: 30_000, max_cpu_time_ms: 30_000,
                max_memory_bytes: 1024 * 1024, max_storage_bytes: 1024 * 1024,
                max_network_bytes: 0, max_tokens: 0, max_processes: 1,
                max_concurrent_children: 0, max_retries: 0,
            },
            isolation: IsolationPolicy {
                filesystem: FilesystemIsolation::Ephemeral,
                network: NetworkIsolation::Deny,
                allow_production_writes: false,
            },
            max_attempts: 1,
            criteria: vec![AcceptanceCriterion {
                id: "integrity".into(), kind: CriterionKind::ArtifactIntegrity,
                configuration: serde_json::json!({}), required: true,
            }],
            commit_mode: CommitMode::Never,
            target: "test".into(),
            labels: BTreeMap::new(),
        }
    }

    #[test]
    fn streams_artifact_to_content_addressed_storage_and_binds_attempt() {
        let now = unix_time_ms().unwrap();
        let store = Arc::new(JobStore::open_in_memory(vec![7; 32]).unwrap());
        let contract = test_contract(now);
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "artifact-test", now + 4, 60_000).unwrap().unwrap();
        snapshot = store.transition_for_lease(&lease, snapshot.sequence, JobState::SandboxCreating, now + 5, "artifact-test").unwrap();
        store.transition_for_lease(&lease, snapshot.sequence, JobState::Executing, now + 6, "artifact-test").unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = FileArtifactStore::open(directory.path()).unwrap();
        let payload = b"durable artifact payload";
        let manifest = artifacts.persist(
            &store, &lease, &payload[..], "snapshot-test".into(), "text/plain".into(),
            1024, now + 5,
        ).unwrap();

        assert_eq!(artifacts.read_verified(&manifest).unwrap(), payload);
        let digest = manifest.artifact_digest.strip_prefix("sha256:").unwrap();
        store.verify_artifact_binding(
            &lease, digest, payload.len() as u64, "text/plain", unix_time_ms().unwrap(),
        ).unwrap();
    }

    struct CancellingReader {
        token: CancellationToken,
        emitted: bool,
    }

    impl Read for CancellingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.emitted || buffer.is_empty() {
                return Ok(0);
            }
            let bytes = b"partial";
            buffer[..bytes.len()].copy_from_slice(bytes);
            self.emitted = true;
            self.token.cancel();
            Ok(bytes.len())
        }
    }

    #[test]
    fn cancellation_during_streaming_removes_partial_artifact() {
        let now = unix_time_ms().unwrap();
        let store = Arc::new(JobStore::open_in_memory(vec![8; 32]).unwrap());
        let contract = test_contract(now);
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "cancel-test", now + 4, 60_000).unwrap().unwrap();
        snapshot = store.transition_for_lease(&lease, snapshot.sequence, JobState::SandboxCreating, now + 5, "test").unwrap();
        store.transition_for_lease(&lease, snapshot.sequence, JobState::Executing, now + 6, "test").unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = FileArtifactStore::open(directory.path()).unwrap();
        let token = CancellationToken::new();
        let result = artifacts.persist_cancellable(
            &store,
            &lease,
            CancellingReader { token: token.clone(), emitted: false },
            "cancelled-output".into(),
            "text/plain".into(),
            1024,
            now + 7,
            token,
        );
        assert!(matches!(result, Err(RuntimeError::Cancelled)));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn garbage_collector_removes_only_old_unreferenced_files() {
        let directory = tempfile::tempdir().unwrap();
        let artifacts = FileArtifactStore::open(directory.path()).unwrap();
        let store = JobStore::open_in_memory(vec![5; 32]).unwrap();
        let orphan_digest = "d".repeat(64);
        std::fs::write(directory.path().join(&orphan_digest), b"orphan").unwrap();
        std::fs::write(directory.path().join(".abandoned.part"), b"partial").unwrap();
        std::fs::write(directory.path().join("keep.txt"), b"unmanaged").unwrap();

        assert_eq!(artifacts.collect_orphans(&store, Duration::ZERO).unwrap(), 2);
        assert!(!directory.path().join(orphan_digest).exists());
        assert!(!directory.path().join(".abandoned.part").exists());
        assert!(directory.path().join("keep.txt").exists());
    }

    #[test]
    fn rejects_artifact_stream_over_budget_without_publishing_receipt() {
        let now = unix_time_ms().unwrap();
        let store = Arc::new(JobStore::open_in_memory(vec![8; 32]).unwrap());
        let contract = test_contract(now);
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "artifact-test", now + 4, 60_000).unwrap().unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = FileArtifactStore::open(directory.path()).unwrap();
        assert!(artifacts.persist(
            &store, &lease, &b"larger than limit"[..], "snapshot-test".into(),
            "text/plain".into(), 2, now + 5,
        ).is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
