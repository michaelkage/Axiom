use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use uuid::Uuid;

use crate::{
    contract::JobContract,
    error::{RuntimeError, RuntimeResult},
    ledger::{sign_event, verify_event, LedgerEvent},
    state::JobState,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub job_id: Uuid,
    pub state: JobState,
    pub contract_hash: String,
    pub sequence: u64,
    pub current_attempt: Option<Uuid>,
}

#[derive(Clone, Debug)]
pub struct Lease {
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub lease_id: Uuid,
    pub worker_id: String,
    pub fencing_token: u64,
    pub expires_at_ms: i64,
}

pub struct JobStore {
    connection: Mutex<Connection>,
    signing_key: Vec<u8>,
}

impl JobStore {
    pub fn open(path: impl AsRef<std::path::Path>, signing_key: Vec<u8>) -> RuntimeResult<Self> {
        if signing_key.len() < 32 { return Err(RuntimeError::Crypto); }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self { connection: Mutex::new(connection), signing_key };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory(signing_key: Vec<u8>) -> RuntimeResult<Self> {
        if signing_key.len() < 32 { return Err(RuntimeError::Crypto); }
        let connection = Connection::open_in_memory()?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { connection: Mutex::new(connection), signing_key };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> RuntimeResult<()> {
        self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                job_id TEXT PRIMARY KEY, idempotency_key TEXT NOT NULL UNIQUE,
                contract_json TEXT NOT NULL, contract_hash TEXT NOT NULL,
                state TEXT NOT NULL, sequence INTEGER NOT NULL, current_attempt TEXT,
                created_at_ms INTEGER NOT NULL, expires_at_ms INTEGER
            );
            CREATE TABLE IF NOT EXISTS events (
                job_id TEXT NOT NULL REFERENCES jobs(job_id), sequence INTEGER NOT NULL,
                event_json TEXT NOT NULL, PRIMARY KEY(job_id, sequence)
            );
            CREATE TABLE IF NOT EXISTS leases (
                job_id TEXT PRIMARY KEY REFERENCES jobs(job_id), attempt_id TEXT NOT NULL,
                lease_id TEXT NOT NULL, worker_id TEXT NOT NULL,
                fencing_token INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS artifacts (
                digest TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL,
                media_type TEXT NOT NULL, created_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS artifact_bindings (
                job_id TEXT NOT NULL REFERENCES jobs(job_id),
                attempt_id TEXT NOT NULL,
                fencing_token INTEGER NOT NULL,
                digest TEXT NOT NULL REFERENCES artifacts(digest),
                media_type TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                PRIMARY KEY(job_id, attempt_id, digest)
            );
            CREATE INDEX IF NOT EXISTS artifact_bindings_job_idx ON artifact_bindings(job_id, created_at_ms);"
        )?;
        Ok(())
    }

    pub fn submit(&self, contract: &JobContract) -> RuntimeResult<JobSnapshot> {
        let contract_hash = contract.digest()?;
        let contract_json = String::from_utf8(contract.canonical_bytes()?).map_err(|e| RuntimeError::Integrity(e.to_string()))?;
        let mut connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((existing_id, existing_hash)) = tx.query_row(
            "SELECT job_id,contract_hash FROM jobs WHERE idempotency_key=?1",
            params![contract.idempotency_key], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        ).optional()? {
            if existing_hash != contract_hash { return Err(RuntimeError::IdempotencyConflict); }
            let (state, sequence, attempt) = tx.query_row(
                "SELECT state,sequence,current_attempt FROM jobs WHERE job_id=?1",
                params![existing_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, Option<String>>(2)?))
            )?;
            tx.commit()?;
            return Ok(JobSnapshot {
                job_id: Uuid::parse_str(&existing_id).map_err(|e| RuntimeError::Integrity(e.to_string()))?,
                state: parse_state(&state)?, contract_hash, sequence,
                current_attempt: attempt.and_then(|v| Uuid::parse_str(&v).ok()),
            });
        }
        tx.execute(
            "INSERT INTO jobs(job_id,idempotency_key,contract_json,contract_hash,state,sequence,created_at_ms,expires_at_ms)
             VALUES(?1,?2,?3,?4,'RECEIVED',0,?5,?6)",
            params![contract.job_id.to_string(), contract.idempotency_key, contract_json, contract_hash,
                contract.created_at_ms, contract.expires_at_ms],
        )?;
        let event = self.make_event(contract.job_id, 1, "JOB_RECEIVED", contract.created_at_ms, "runtime", &contract_hash, None, b"{}")?;
        tx.execute("INSERT INTO events(job_id,sequence,event_json) VALUES(?1,1,?2)",
            params![contract.job_id.to_string(), serde_json::to_string(&event)?])?;
        tx.execute("UPDATE jobs SET sequence=1 WHERE job_id=?1", params![contract.job_id.to_string()])?;
        tx.commit()?;
        Ok(JobSnapshot { job_id: contract.job_id, state: JobState::Received, contract_hash, sequence: 1, current_attempt: None })
    }

    pub fn get(&self, job_id: Uuid) -> RuntimeResult<Option<JobSnapshot>> {
        let connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let row = connection.query_row(
            "SELECT state,contract_hash,sequence,current_attempt FROM jobs WHERE job_id=?1",
            params![job_id.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u64>(2)?, row.get::<_, Option<String>>(3)?))
        ).optional()?;
        row.map(|(state, contract_hash, sequence, attempt)| Ok(JobSnapshot {
            job_id, state: parse_state(&state)?, contract_hash, sequence,
            current_attempt: attempt.and_then(|v| Uuid::parse_str(&v).ok())
        })).transpose()
    }

    pub fn transition(&self, job_id: Uuid, expected_sequence: u64, next: JobState, at_ms: i64, actor: &str) -> RuntimeResult<JobSnapshot> {
        let mut connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (state_text, sequence, contract_hash, attempt): (String, u64, String, Option<String>) = tx.query_row(
            "SELECT state,sequence,contract_hash,current_attempt FROM jobs WHERE job_id=?1", params![job_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        ).optional()?.ok_or(RuntimeError::JobNotFound)?;
        if sequence != expected_sequence { return Err(RuntimeError::Integrity("stale job sequence".into())); }
        let current = parse_state(&state_text)?;
        if !current.can_transition_to(next) {
            return Err(RuntimeError::InvalidTransition { from: state_text, to: next.as_str().into() });
        }
        let previous = self.last_event_hash(&tx, job_id)?;
        let next_sequence = sequence + 1;
        let payload = serde_json::to_vec(&serde_json::json!({"from": current, "to": next}))?;
        let event = self.make_event(job_id, next_sequence, "STATE_TRANSITION", at_ms, actor, &contract_hash, previous, &payload)?;
        tx.execute("UPDATE jobs SET state=?1,sequence=?2 WHERE job_id=?3 AND sequence=?4",
            params![next.as_str(), next_sequence, job_id.to_string(), sequence])?;
        tx.execute("INSERT INTO events(job_id,sequence,event_json) VALUES(?1,?2,?3)",
            params![job_id.to_string(), next_sequence, serde_json::to_string(&event)?])?;
        tx.commit()?;
        Ok(JobSnapshot { job_id, state: next, contract_hash, sequence: next_sequence,
            current_attempt: attempt.and_then(|v| Uuid::parse_str(&v).ok()) })
    }

    pub fn acquire_lease(&self, job_id: Uuid, worker_id: &str, now_ms: i64, ttl_ms: u64) -> RuntimeResult<Option<Lease>> {
        if ttl_ms == 0 || worker_id.is_empty() { return Err(RuntimeError::InvalidContract("invalid lease request".into())); }
        let mut connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (state, expires_at): (String, Option<i64>) = tx.query_row(
            "SELECT state,expires_at_ms FROM jobs WHERE job_id=?1", params![job_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?))
        ).optional()?.ok_or(RuntimeError::JobNotFound)?;
        if expires_at.is_some_and(|expiry| expiry <= now_ms) {
            return Err(RuntimeError::InvalidContract("job has expired".into()));
        }
        if !matches!(parse_state(&state)?, JobState::Admitted | JobState::SandboxCreating | JobState::RetryWait) {
            return Err(RuntimeError::InvalidTransition { from: state, to: "LEASE_ACQUIRE".into() });
        }
        let old: Option<(i64, u64)> = tx.query_row(
            "SELECT expires_at_ms,fencing_token FROM leases WHERE job_id=?1", params![job_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?))
        ).optional()?;
        if old.as_ref().is_some_and(|(expiry, _)| *expiry > now_ms) { tx.commit()?; return Ok(None); }
        let token = match old {
            Some((_, token)) => token.checked_add(1).ok_or_else(|| RuntimeError::Integrity("fencing token exhausted".into()))?,
            None => 1,
        };
        let attempt_id = Uuid::new_v4();
        let lease_id = Uuid::new_v4();
        let requested_expiry = now_ms.saturating_add(i64::try_from(ttl_ms).unwrap_or(i64::MAX));
        let expires_at_ms = expires_at.map_or(requested_expiry, |job_expiry| requested_expiry.min(job_expiry));
        if expires_at_ms <= now_ms {
            return Err(RuntimeError::InvalidContract("job expires before lease can be acquired".into()));
        }
        tx.execute(
            "INSERT INTO leases(job_id,attempt_id,lease_id,worker_id,fencing_token,expires_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(job_id) DO UPDATE SET attempt_id=excluded.attempt_id,lease_id=excluded.lease_id,
             worker_id=excluded.worker_id,fencing_token=excluded.fencing_token,expires_at_ms=excluded.expires_at_ms",
            params![job_id.to_string(), attempt_id.to_string(), lease_id.to_string(), worker_id, token, expires_at_ms],
        )?;
        tx.execute("UPDATE jobs SET current_attempt=?1 WHERE job_id=?2",
            params![attempt_id.to_string(), job_id.to_string()])?;
        tx.commit()?;
        Ok(Some(Lease { job_id, attempt_id, lease_id, worker_id: worker_id.into(), fencing_token: token, expires_at_ms }))
    }

    pub fn renew_lease(&self, lease: &Lease, now_ms: i64, ttl_ms: u64) -> RuntimeResult<Lease> {
        if ttl_ms == 0 { return Err(RuntimeError::InvalidContract("lease ttl must be non-zero".into())); }
        let connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let job_expiry: Option<i64> = connection.query_row(
            "SELECT expires_at_ms FROM jobs WHERE job_id=?1",
            params![lease.job_id.to_string()],
            |row| row.get(0),
        ).optional()?.ok_or(RuntimeError::JobNotFound)?;
        if job_expiry.is_some_and(|expiry| expiry <= now_ms) {
            return Err(RuntimeError::LeaseLost);
        }
        let requested_expiry = now_ms.saturating_add(i64::try_from(ttl_ms).unwrap_or(i64::MAX));
        let expires = job_expiry.map_or(requested_expiry, |expiry| requested_expiry.min(expiry));
        if expires <= now_ms {
            return Err(RuntimeError::LeaseLost);
        }
        let changed = connection.execute(
            "UPDATE leases SET expires_at_ms=?1
             WHERE job_id=?2 AND attempt_id=?3 AND lease_id=?4 AND worker_id=?5
               AND fencing_token=?6 AND expires_at_ms>?7",
            params![expires, lease.job_id.to_string(), lease.attempt_id.to_string(),
                lease.lease_id.to_string(), lease.worker_id, lease.fencing_token, now_ms],
        )?;
        if changed != 1 { return Err(RuntimeError::LeaseLost); }
        Ok(Lease { expires_at_ms: expires, ..lease.clone() })
    }

    /// Checks that a lease is the current, unexpired owner of the job.
    /// Call this at every privileged mutation boundary, not just before work starts.
    pub fn validate_lease(&self, lease: &Lease, now_ms: i64) -> RuntimeResult<()> {
        let connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let valid: bool = connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM leases
                WHERE job_id=?1 AND attempt_id=?2 AND lease_id=?3 AND worker_id=?4
                  AND fencing_token=?5 AND expires_at_ms>?6
                  AND EXISTS (SELECT 1 FROM jobs WHERE jobs.job_id=leases.job_id
                              AND (jobs.expires_at_ms IS NULL OR jobs.expires_at_ms>?6))
             )",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(),
                lease.lease_id.to_string(), lease.worker_id, lease.fencing_token, now_ms],
            |row| row.get(0),
        )?;
        if valid { Ok(()) } else { Err(RuntimeError::LeaseLost) }
    }

    /// Releases only the exact lease supplied. A stale worker cannot release
    /// a newer worker's lease because all ownership fields participate in the predicate.
    pub fn release_lease(&self, lease: &Lease, now_ms: i64) -> RuntimeResult<()> {
        let connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let changed = connection.execute(
            "UPDATE leases SET expires_at_ms=MIN(expires_at_ms, ?6)
             WHERE job_id=?1 AND attempt_id=?2 AND lease_id=?3 AND worker_id=?4
               AND fencing_token=?5",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(),
                lease.lease_id.to_string(), lease.worker_id, lease.fencing_token, now_ms],
        )?;
        if changed == 1 { Ok(()) } else { Err(RuntimeError::LeaseLost) }
    }

    /// Fenced state transition. Ownership, expiry, current attempt and sequence
    /// are checked in the same IMMEDIATE transaction as the state mutation.
    pub fn transition_for_lease(
        &self, lease: &Lease, expected_sequence: u64, next: JobState,
        now_ms: i64, actor: &str,
    ) -> RuntimeResult<JobSnapshot> {
        let mut connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (state_text, sequence, contract_hash, attempt): (String, u64, String, Option<String>) =
            tx.query_row(
                "SELECT state,sequence,contract_hash,current_attempt FROM jobs WHERE job_id=?1",
                params![lease.job_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).optional()?.ok_or(RuntimeError::JobNotFound)?;
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM leases l JOIN jobs j ON j.job_id=l.job_id
             WHERE l.job_id=?1 AND l.attempt_id=?2 AND l.lease_id=?3 AND l.worker_id=?4
               AND l.fencing_token=?5 AND l.expires_at_ms>?6
               AND j.current_attempt=?2 AND (j.expires_at_ms IS NULL OR j.expires_at_ms>?6))",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(), lease.lease_id.to_string(),
                lease.worker_id, lease.fencing_token, now_ms],
            |row| row.get(0),
        )?;
        if !owned { return Err(RuntimeError::LeaseLost); }
        if sequence != expected_sequence {
            return Err(RuntimeError::Integrity("stale job sequence".into()));
        }
        let current = parse_state(&state_text)?;
        if !current.can_transition_to(next) {
            return Err(RuntimeError::InvalidTransition { from: state_text, to: next.as_str().into() });
        }
        let previous = self.last_event_hash(&tx, lease.job_id)?;
        let next_sequence = sequence.checked_add(1)
            .ok_or_else(|| RuntimeError::Integrity("job event sequence exhausted".into()))?;
        let payload = serde_json::to_vec(&serde_json::json!({"from": current, "to": next,
            "attempt_id": lease.attempt_id, "fencing_token": lease.fencing_token}))?;
        let event = self.make_event(lease.job_id, next_sequence, "FENCED_STATE_TRANSITION",
            now_ms, actor, &contract_hash, previous, &payload)?;
        let changed = tx.execute(
            "UPDATE jobs SET state=?1,sequence=?2 WHERE job_id=?3 AND sequence=?4 AND current_attempt=?5",
            params![next.as_str(), next_sequence, lease.job_id.to_string(), sequence, lease.attempt_id.to_string()],
        )?;
        if changed != 1 { return Err(RuntimeError::Integrity("concurrent fenced state transition".into())); }
        tx.execute("INSERT INTO events(job_id,sequence,event_json) VALUES(?1,?2,?3)",
            params![lease.job_id.to_string(), next_sequence, serde_json::to_string(&event)?])?;
        tx.commit()?;
        Ok(JobSnapshot {
            job_id: lease.job_id, state: next, contract_hash, sequence: next_sequence,
            current_attempt: attempt.and_then(|value| Uuid::parse_str(&value).ok()),
        })
    }

    /// Atomically binds a previously persisted content-addressed artifact to the
    /// exact live attempt. A fenced worker cannot publish metadata for a newer attempt.
    pub fn register_artifact(
        &self, lease: &Lease, digest: &str, size_bytes: u64, media_type: &str, now_ms: i64,
    ) -> RuntimeResult<()> {
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            || media_type.is_empty() || size_bytes > i64::MAX as u64 {
            return Err(RuntimeError::InvalidContract("invalid artifact metadata".into()));
        }
        let mut connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM leases l JOIN jobs j ON j.job_id=l.job_id
             WHERE l.job_id=?1 AND l.attempt_id=?2 AND l.lease_id=?3 AND l.worker_id=?4
               AND l.fencing_token=?5 AND l.expires_at_ms>?6
               AND (j.expires_at_ms IS NULL OR j.expires_at_ms>?6)
               AND j.current_attempt=?2 AND j.state='EXECUTING')",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(), lease.lease_id.to_string(),
                lease.worker_id, lease.fencing_token, now_ms],
            |row| row.get(0),
        )?;
        if !valid { return Err(RuntimeError::LeaseLost); }
        tx.execute(
            "INSERT OR IGNORE INTO artifacts(digest,size_bytes,media_type,created_at_ms)
             VALUES(?1,?2,?3,?4)",
            params![digest, size_bytes as i64, media_type, now_ms],
        )?;
        let stored_size: i64 = tx.query_row(
            "SELECT size_bytes FROM artifacts WHERE digest=?1",
            params![digest], |row| row.get(0),
        )?;
        if stored_size != size_bytes as i64 {
            return Err(RuntimeError::Integrity("content-addressed artifact size conflict".into()));
        }
        tx.execute(
            "INSERT OR IGNORE INTO artifact_bindings(job_id,attempt_id,fencing_token,digest,media_type,created_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(),
                lease.fencing_token, digest, media_type, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Verify that an output receipt was durably persisted and bound to this
    /// still-current lease. The digest is the raw 64-character SHA-256 hex value.
    pub fn verify_artifact_binding(
        &self, lease: &Lease, digest: &str, size_bytes: u64, media_type: &str, now_ms: i64,
    ) -> RuntimeResult<()> {
        if size_bytes > i64::MAX as u64 {
            return Err(RuntimeError::InvalidContract("artifact size exceeds SQLite integer range".into()));
        }
        let connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let valid: bool = connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM artifact_bindings b
                JOIN artifacts a ON a.digest=b.digest
                JOIN leases l ON l.job_id=b.job_id
                JOIN jobs j ON j.job_id=b.job_id
                WHERE b.job_id=?1 AND b.attempt_id=?2 AND b.fencing_token=?3
                  AND b.digest=?4 AND a.size_bytes=?5 AND b.media_type=?6
                  AND l.lease_id=?7 AND l.worker_id=?8 AND l.fencing_token=?3
                  AND l.expires_at_ms>?9 AND j.current_attempt=?2 AND j.state='EXECUTING'
                  AND (j.expires_at_ms IS NULL OR j.expires_at_ms>?9)
            )",
            params![lease.job_id.to_string(), lease.attempt_id.to_string(), lease.fencing_token,
                digest, size_bytes as i64, media_type, lease.lease_id.to_string(),
                lease.worker_id, now_ms],
            |row| row.get(0),
        )?;
        if valid { Ok(()) } else { Err(RuntimeError::LeaseLost) }
    }

    /// List content digests committed in the same transaction as their attempt
    /// bindings. Files absent from this set are safe candidates for delayed GC.
    pub fn artifact_digests(&self) -> RuntimeResult<std::collections::HashSet<String>> {
        let connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let mut statement = connection.prepare("SELECT digest FROM artifacts ORDER BY digest")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut digests = std::collections::HashSet::new();
        for row in rows { digests.insert(row?); }
        Ok(digests)
    }

    /// Recover attempts whose persisted lease expired while the process was down.
    /// Rows are retained so the next acquisition increments the fencing token.
    pub fn recover_expired_leases(&self, now_ms: i64) -> RuntimeResult<Vec<Lease>> {
        let mut connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut statement = tx.prepare(
            "SELECT l.job_id,l.attempt_id,l.lease_id,l.worker_id,l.fencing_token,l.expires_at_ms,
                    j.state,j.contract_hash,j.sequence,j.contract_json,j.expires_at_ms
             FROM leases l JOIN jobs j ON j.job_id=l.job_id
             WHERE l.expires_at_ms<=?1 AND j.state IN ('SANDBOX_CREATING','EXECUTING')"
        )?;
        let rows = statement.query_map(params![now_ms], |r| Ok((
            r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,String>(3)?, r.get::<_,u64>(4)?, r.get::<_,i64>(5)?,
            r.get::<_,String>(6)?, r.get::<_,String>(7)?, r.get::<_,u64>(8)?,
            r.get::<_,String>(9)?, r.get::<_,Option<i64>>(10)?
        )))?;
        let mut candidates = Vec::new();
        for row in rows { candidates.push(row?); }
        drop(statement);

        let mut expired = Vec::new();
        for (job, attempt, lease_id, worker, fence, expiry, state, contract_hash, sequence, contract_json, job_expiry) in candidates {
            let contract: JobContract = serde_json::from_str(&contract_json)?;
            let recovery_state = if job_expiry.is_some_and(|expiry| expiry <= now_ms) {
                JobState::Expired
            } else if fence >= u64::from(contract.max_attempts) {
                JobState::Quarantined
            } else {
                JobState::RetryWait
            };
            let job_id = Uuid::parse_str(&job).map_err(|e| RuntimeError::Integrity(e.to_string()))?;
            let lease = Lease {
                job_id,
                attempt_id: Uuid::parse_str(&attempt).map_err(|e| RuntimeError::Integrity(e.to_string()))?,
                lease_id: Uuid::parse_str(&lease_id).map_err(|e| RuntimeError::Integrity(e.to_string()))?,
                worker_id: worker, fencing_token: fence, expires_at_ms: expiry,
            };
            let previous = self.last_event_hash(&tx, job_id)?;
            let next_sequence = sequence.checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("job event sequence exhausted".into()))?;
            let payload = serde_json::to_vec(&serde_json::json!({
                "from": state, "to": recovery_state, "reason": "LEASE_EXPIRED",
                "attempt_id": lease.attempt_id, "fencing_token": fence,
                "max_attempts": contract.max_attempts
            }))?;
            let event = self.make_event(job_id, next_sequence, "ATTEMPT_RECOVERED", now_ms,
                "recovery", &contract_hash, previous, &payload)?;
            tx.execute(
                "UPDATE jobs SET state=?1,sequence=?2,current_attempt=NULL
                 WHERE job_id=?3 AND sequence=?4 AND state IN ('SANDBOX_CREATING','EXECUTING')",
                params![recovery_state.as_str(), next_sequence, job_id.to_string(), sequence],
            )?;
            tx.execute("INSERT INTO events(job_id,sequence,event_json) VALUES(?1,?2,?3)",
                params![job_id.to_string(), next_sequence, serde_json::to_string(&event)?])?;
            expired.push(lease);
        }
        tx.commit()?;
        Ok(expired)
    }

    pub fn verify_ledger(&self, job_id: Uuid) -> RuntimeResult<()> {
        let connection = self.connection.lock().map_err(|_| RuntimeError::Integrity("storage mutex poisoned".into()))?;
        let (expected_contract, recorded_sequence): (String, u64) = connection.query_row(
            "SELECT contract_hash,sequence FROM jobs WHERE job_id=?1",
            params![job_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?))
        ).optional()?.ok_or(RuntimeError::JobNotFound)?;
        let mut statement = connection.prepare("SELECT event_json FROM events WHERE job_id=?1 ORDER BY sequence ASC")?;
        let rows = statement.query_map(params![job_id.to_string()], |row| row.get::<_, String>(0))?;
        let mut expected_sequence = 1_u64;
        let mut previous: Option<String> = None;
        for row in rows {
            let event: LedgerEvent = serde_json::from_str(&row?)?;
            verify_event(&self.signing_key, &event)?;
            if event.job_id != job_id.to_string()
                || event.contract_hash != expected_contract
                || event.sequence != expected_sequence
                || event.previous_hash != previous
            {
                return Err(RuntimeError::Integrity("ledger identity, contract, sequence or hash-chain mismatch".into()));
            }
            previous = Some(event.event_hash);
            expected_sequence += 1;
        }
        let verified_count = expected_sequence - 1;
        if verified_count != recorded_sequence {
            return Err(RuntimeError::Integrity(format!(
                "ledger suffix missing or sequence mismatch: verified {verified_count}, recorded {recorded_sequence}"
            )));
        }
        Ok(())
    }

    fn last_event_hash(&self, tx: &rusqlite::Transaction<'_>, job_id: Uuid) -> RuntimeResult<Option<String>> {
        let raw: Option<String> = tx.query_row(
            "SELECT event_json FROM events WHERE job_id=?1 ORDER BY sequence DESC LIMIT 1",
            params![job_id.to_string()], |row| row.get(0)
        ).optional()?;
        raw.map(|v| Ok(serde_json::from_str::<LedgerEvent>(&v)?.event_hash)).transpose()
    }

    fn make_event(&self, job_id: Uuid, sequence: u64, event_type: &str, at_ms: i64, actor: &str,
        contract_hash: &str, previous: Option<String>, payload: &[u8]) -> RuntimeResult<LedgerEvent> {
        sign_event(&self.signing_key, &Uuid::new_v4().to_string(), &job_id.to_string(), sequence,
            event_type, at_ms, actor, contract_hash, previous, payload)
    }
}

fn parse_state(value: &str) -> RuntimeResult<JobState> {
    serde_json::from_str(&format!("\"{value}\""))
        .map_err(|_| RuntimeError::Integrity(format!("unknown job state {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::*;
    use std::collections::BTreeMap;

    fn contract() -> JobContract {
        JobContract {
            schema_version: 1, job_id: Uuid::new_v4(), idempotency_key: "same-key".into(), tenant_id: "local".into(),
            created_at_ms: 100, expires_at_ms: None, description: "test job".into(), desired_outcome: serde_json::json!({"ok":true}),
            plugin_id: "test.plugin".into(), plugin_version: "1.0.0".into(), trigger: Trigger::Immediate,
            budget: ResourceBudget { max_wall_time_ms: 1000, max_cpu_time_ms: 1000, max_memory_bytes: 1024, max_storage_bytes: 1024, max_network_bytes: 0, max_tokens: 0, max_processes: 1, max_concurrent_children: 0, max_retries: 0 },
            isolation: IsolationPolicy { filesystem: FilesystemIsolation::Ephemeral, network: NetworkIsolation::Deny, allow_production_writes: false },
            max_attempts: 1, criteria: vec![AcceptanceCriterion { id: "integrity".into(), kind: CriterionKind::ArtifactIntegrity, configuration: serde_json::json!({}), required: true }],
            commit_mode: CommitMode::Never, target: "local".into(), labels: BTreeMap::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_database_symlink_substitution() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.sqlite");
        let link = dir.path().join("linked.sqlite");
        std::fs::write(&target, b"not a database").unwrap();
        symlink(&target, &link).unwrap();
        assert!(JobStore::open(&link, vec![9; 32]).is_err());
    }

    #[test]
    fn submit_is_idempotent_and_ledger_verifies() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let first = store.submit(&job).unwrap();
        let second = store.submit(&job).unwrap();
        assert_eq!(first.job_id, second.job_id);
        assert_eq!(first.sequence, second.sequence);
        store.verify_ledger(job.job_id).unwrap();
    }

    #[test]
    fn idempotency_key_cannot_alias_different_contracts() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        store.submit(&job).unwrap();
        let mut changed = job.clone();
        changed.job_id = Uuid::new_v4();
        changed.description = "different".into();
        assert!(matches!(store.submit(&changed), Err(RuntimeError::IdempotencyConflict)));
    }

    #[test]
    fn stale_sequence_cannot_overwrite_state() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let snapshot = store.submit(&job).unwrap();
        let next = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        assert!(store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").is_err());
        assert_eq!(next.state, JobState::Validating);
    }

    #[test]
    fn stale_worker_cannot_validate_or_release_new_lease() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 10).unwrap().unwrap();
        store.validate_lease(&first, 105).unwrap();
        let second = store.acquire_lease(job.job_id, "worker-b", 115, 10).unwrap().unwrap();
        assert!(matches!(store.validate_lease(&first, 116), Err(RuntimeError::LeaseLost)));
        assert!(matches!(store.release_lease(&first, 116), Err(RuntimeError::LeaseLost)));
        store.validate_lease(&second, 116).unwrap();
        store.release_lease(&second, 116).unwrap();
        assert!(matches!(store.validate_lease(&second, 117), Err(RuntimeError::LeaseLost)));
    }

    #[test]
    fn fenced_transition_rejects_stale_attempt_after_reacquisition() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 10).unwrap().unwrap();
        let second = store.acquire_lease(job.job_id, "worker-b", 115, 100).unwrap().unwrap();

        assert!(matches!(
            store.transition_for_lease(&first, 4, JobState::SandboxCreating, 116, "worker-a"),
            Err(RuntimeError::LeaseLost)
        ));
        let transitioned = store.transition_for_lease(
            &second, 4, JobState::SandboxCreating, 116, "worker-b",
        ).unwrap();
        assert_eq!(transitioned.state, JobState::SandboxCreating);
        assert_eq!(transitioned.current_attempt, Some(second.attempt_id));
        store.verify_ledger(job.job_id).unwrap();
    }

    #[test]
    fn expired_execution_lease_recovers_to_retry_wait_and_advances_fence() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let mut job = contract();
        job.max_attempts = 2;
        job.budget.max_retries = 1;
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 10).unwrap().unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::SandboxCreating, 105, "worker-a").unwrap();
        store.transition(job.job_id, snapshot.sequence, JobState::Executing, 106, "worker-a").unwrap();

        let recovered = store.recover_expired_leases(115).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].fencing_token, first.fencing_token);
        let snapshot = store.get(job.job_id).unwrap().unwrap();
        assert_eq!(snapshot.state, JobState::RetryWait);
        assert_eq!(snapshot.current_attempt, None);
        assert!(matches!(store.validate_lease(&first, 116), Err(RuntimeError::LeaseLost)));

        let next = store.acquire_lease(job.job_id, "worker-b", 116, 100).unwrap().unwrap();
        assert!(next.fencing_token > first.fencing_token);
        store.verify_ledger(job.job_id).unwrap();
    }

    #[test]
    fn crash_recovery_expires_jobs_past_their_contract_deadline() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let mut job = contract();
        job.expires_at_ms = Some(110);
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let _lease = store.acquire_lease(job.job_id, "worker-a", 104, 10_000).unwrap().unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::SandboxCreating, 105, "worker-a").unwrap();
        store.transition(job.job_id, snapshot.sequence, JobState::Executing, 106, "worker-a").unwrap();

        store.recover_expired_leases(110).unwrap();
        assert_eq!(store.get(job.job_id).unwrap().unwrap().state, JobState::Expired);
        store.verify_ledger(job.job_id).unwrap();
    }

    #[test]
    fn artifact_binding_requires_current_unexpired_fenced_attempt() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let mut job = contract();
        job.max_attempts = 2;
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 10).unwrap().unwrap();
        snapshot = store.transition_for_lease(&first, snapshot.sequence, JobState::SandboxCreating, 105, "worker-a").unwrap();
        store.transition_for_lease(&first, snapshot.sequence, JobState::Executing, 106, "worker-a").unwrap();
        store.register_artifact(&first, &"a".repeat(64), 12, "text/plain", 107).unwrap();
        store.recover_expired_leases(115).unwrap();
        let second = store.acquire_lease(job.job_id, "worker-b", 115, 100).unwrap().unwrap();
        let current = store.get(job.job_id).unwrap().unwrap();
        let creating = store.transition_for_lease(&second, current.sequence, JobState::SandboxCreating, 116, "worker-b").unwrap();
        store.transition_for_lease(&second, creating.sequence, JobState::Executing, 117, "worker-b").unwrap();
        assert!(matches!(store.register_artifact(&first, &"b".repeat(64), 12, "text/plain", 118), Err(RuntimeError::LeaseLost)));
        store.register_artifact(&second, &"c".repeat(64), 12, "text/plain", 118).unwrap();
    }
    #[test]
    fn ledger_verification_detects_deleted_suffix() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let snapshot = store.submit(&job).unwrap();
        store.verify_ledger(job.job_id).unwrap();
        let connection = store.connection.lock().unwrap();
        connection.execute(
            "DELETE FROM events WHERE job_id=?1 AND sequence=?2",
            params![job.job_id.to_string(), snapshot.sequence],
        ).unwrap();
        drop(connection);
        assert!(matches!(store.verify_ledger(job.job_id), Err(RuntimeError::Integrity(_))));
    }


    #[test]
    fn lease_never_outlives_job_and_expired_lease_can_be_cleaned_up() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let mut job = contract();
        job.expires_at_ms = Some(110);
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();

        let lease = store.acquire_lease(job.job_id, "worker-a", 104, 10_000).unwrap().unwrap();
        assert_eq!(lease.expires_at_ms, 110);
        store.validate_lease(&lease, 109).unwrap();
        assert!(matches!(store.validate_lease(&lease, 110), Err(RuntimeError::LeaseLost)));
        assert!(matches!(store.renew_lease(&lease, 110, 10), Err(RuntimeError::LeaseLost)));
        store.release_lease(&lease, 110).unwrap();
    }

    #[test]
    fn voluntary_release_preserves_monotonic_fencing_counter() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 1_000).unwrap().unwrap();
        store.release_lease(&first, 105).unwrap();
        assert!(matches!(store.validate_lease(&first, 105), Err(RuntimeError::LeaseLost)));
        let second = store.acquire_lease(job.job_id, "worker-b", 106, 1_000).unwrap().unwrap();
        assert!(second.fencing_token > first.fencing_token);
        store.validate_lease(&second, 107).unwrap();
    }

    #[test]
    fn expired_lease_is_replaced_with_higher_fence() {
        let store = JobStore::open_in_memory(vec![9; 32]).unwrap();
        let job = contract();
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, 101, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, 102, "runtime").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, 103, "scheduler").unwrap();
        let first = store.acquire_lease(job.job_id, "worker-a", 104, 10).unwrap().unwrap();
        let second = store.acquire_lease(job.job_id, "worker-b", 115, 10).unwrap().unwrap();
        assert!(second.fencing_token > first.fencing_token);
        assert!(matches!(store.renew_lease(&first, 116, 10), Err(RuntimeError::LeaseLost)));
    }
}
