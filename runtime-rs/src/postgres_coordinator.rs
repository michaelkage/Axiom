use native_tls::TlsConnector;
use postgres::{config::SslMode, types::Json, Client, Config};
use postgres_native_tls::MakeTlsConnector;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    str::FromStr,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

use crate::{
    contract::JobContract,
    error::{RuntimeError, RuntimeResult},
    ledger::{sign_event, verify_event, digest, LedgerEvent},
    state::JobState,
    store::{JobSnapshot, Lease},
};

const MIN_LEASE_TTL_MS: u64 = 1_000;
const MAX_LEASE_TTL_MS: u64 = 300_000;
const MAX_WORKER_ID_BYTES: usize = 128;
const MAX_SUMMARY_BYTES: usize = 8_192;
const MAX_OBJECT_URI_BYTES: usize = 2_048;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudClaim {
    pub job_id: Uuid,
    pub attempt_id: Uuid,
    pub attempt_number: u32,
    pub contract: JobContract,
    pub contract_hash: String,
    pub lease: Lease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AttemptResultStatus {
    ExecutionSucceeded,
    ExecutionFailed,
    Cancelled,
}

impl AttemptResultStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::ExecutionSucceeded => "EXECUTION_SUCCEEDED",
            Self::ExecutionFailed => "EXECUTION_FAILED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

/// Neon/PostgreSQL is the only source of truth for distributed cloud jobs.
/// This adapter deliberately does not fall back to the local SQLite JobStore.
pub struct PostgresCoordinator {
    client: Mutex<Client>,
    signing_key: Vec<u8>,
    key_id: String,
}

impl PostgresCoordinator {
    pub fn connect(database_url: &str, signing_key: Vec<u8>, key_id: String) -> RuntimeResult<Self> {
        if database_url.trim().is_empty() {
            return Err(RuntimeError::InvalidContract("cloud DATABASE_URL is required".into()));
        }
        if signing_key.len() < 32 {
            return Err(RuntimeError::Crypto);
        }
        if key_id.trim().is_empty() || key_id.len() > 128 {
            return Err(RuntimeError::InvalidContract("ledger key id must contain 1..=128 bytes".into()));
        }

        let mut config = Config::from_str(database_url)
            .map_err(|_| RuntimeError::Integrity("invalid PostgreSQL connection configuration".into()))?;
        config.ssl_mode(SslMode::Require);
        config.connect_timeout(Duration::from_secs(10));
        config.application_name("axiom-runtime");
        config.options("-c statement_timeout=15000 -c lock_timeout=5000");
        let tls = TlsConnector::builder()
            .build()
            .map_err(|error| RuntimeError::Integrity(format!("could not initialize PostgreSQL TLS: {error}")))?;
        let client = config.connect(MakeTlsConnector::new(tls))?;
        Ok(Self { client: Mutex::new(client), signing_key, key_id })
    }

    /// Submit a signed contract through the append-only database ledger.
    /// The tenant is taken from the validated contract, never from a separate
    /// request field that could disagree with it.
    pub fn submit(&self, contract: &JobContract) -> RuntimeResult<JobSnapshot> {
        let contract_bytes = contract.canonical_bytes()?;
        let contract_hash = digest(&contract_bytes);
        let contract_json: Value = serde_json::from_slice(&contract_bytes)?;
        let event_id = Uuid::new_v4();
        let event_payload = br#"{"source":"axiom-cloud-runtime","version":1}"#;
        let payload_json: Value = serde_json::from_slice(event_payload)?;
        let event = sign_event(
            &self.signing_key,
            &event_id.to_string(),
            &contract.job_id.to_string(),
            1,
            "JOB_RECEIVED",
            contract.created_at_ms,
            "runtime",
            &contract_hash,
            None,
            event_payload,
        )?;
        let signature = hex::decode(&event.signature)
            .map_err(|_| RuntimeError::Integrity("generated ledger signature is invalid".into()))?;
        let occurred_at = system_time_from_millis(contract.created_at_ms)?;
        let expires_at = contract.expires_at_ms.map(system_time_from_millis).transpose()?;
        let contract_json = Json(contract_json);
        let payload_json = Json(payload_json);
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;

        client.query_one(
            "SELECT job_id, sequence, created FROM axiom_submit_job(\
             $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
            &[
                &contract.job_id,
                &contract.tenant_id,
                &contract.idempotency_key,
                &contract_json,
                &contract_hash,
                &expires_at,
                &event_id,
                &payload_json,
                &&event_payload[..],
                &event.payload_digest,
                &event.event_hash,
                &signature,
                &self.key_id,
                &occurred_at,
            ],
        )?;

        snapshot_for_tenant(&mut client, contract.job_id, &contract.tenant_id)
    }

    /// Advances a server-authorized contract through the admission states.
    /// Callers must complete tenant, repository, network and resource policy
    /// checks before invoking this trusted API-only operation.
    pub fn admit_job(&self, tenant_id: &str, job_id: Uuid, occurred_at_ms: i64) -> RuntimeResult<JobSnapshot> {
        if tenant_id.is_empty() || tenant_id.len() > 128 {
            return Err(RuntimeError::InvalidContract("invalid tenant scope".into()));
        }
        self.verify_ledger(tenant_id, job_id)?;
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let mut transaction = client.transaction()?;
        let row = transaction.query_opt(
            "SELECT contract_json,contract_hash,state,sequence,job_expired FROM axiom_lock_job_for_update($1,$2)",
            &[&job_id,&tenant_id],
        )?.ok_or(RuntimeError::JobNotFound)?;
        let contract_json: Value = row.get(0);
        let contract_hash: String = row.get::<_,String>(1).trim().to_owned();
        let mut state = parse_job_state(&row.get::<_,String>(2))?;
        let mut sequence: i64 = row.get(3);
        let job_expired: bool = row.get(4);
        if job_expired { return Err(RuntimeError::InvalidContract("job expired before admission".into())); }
        let contract: JobContract = serde_json::from_value(contract_json)?;
        if contract.tenant_id != tenant_id || contract.job_id != job_id || contract.digest()? != contract_hash {
            return Err(RuntimeError::Integrity("admission contract identity or digest mismatch".into()));
        }

        loop {
            let (next_state,event_type,payload) = match state {
                JobState::Received => (
                    JobState::Validating,
                    "JOB_VALIDATION_STARTED",
                    json!({"policy_version":"axiom-cloud-admission-v1"}),
                ),
                JobState::Validating => (
                    JobState::Queued,
                    "JOB_VALIDATED",
                    json!({"contract_hash":contract_hash}),
                ),
                JobState::Queued => (
                    JobState::Admitted,
                    "JOB_ADMITTED",
                    json!({"dispatch":"database-worker-queue"}),
                ),
                JobState::Admitted => break,
                _ => return Err(RuntimeError::InvalidTransition {
                    from: state.as_str().into(),
                    to: "ADMITTED".into(),
                }),
            };
            let previous_hash: Option<String> = if sequence == 0 {
                None
            } else {
                let previous: String = transaction.query_one(
                    "SELECT event_hash FROM axiom_job_events WHERE job_id=$1 AND sequence=$2",
                    &[&job_id,&sequence],
                )?.get(0);
                Some(previous.trim().to_owned())
            };
            let payload_bytes = serde_json::to_vec(&payload)?;
            let next_sequence = sequence.checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("job event sequence exhausted".into()))?;
            let event_id = Uuid::new_v4();
            let event = sign_event(
                &self.signing_key,
                &event_id.to_string(),
                &job_id.to_string(),
                u64::try_from(next_sequence)
                    .map_err(|_| RuntimeError::Integrity("invalid next event sequence".into()))?,
                event_type,
                occurred_at_ms,
                "axiom-admission-service",
                &contract_hash,
                previous_hash.clone(),
                &payload_bytes,
            )?;
            let signature = hex::decode(&event.signature)
                .map_err(|_| RuntimeError::Integrity("generated ledger signature is invalid".into()))?;
            let payload_json = Json(payload);
            let occurred_at = system_time_from_millis(occurred_at_ms)?;
            transaction.query_one(
                "SELECT axiom_append_event($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
                &[
                    &job_id,
                    &event_id,
                    &event_type,
                    &"axiom-admission-service",
                    &Option::<Uuid>::None,
                    &contract_hash,
                    &previous_hash,
                    &payload_json,
                    &payload_bytes,
                    &event.payload_digest,
                    &event.event_hash,
                    &signature,
                    &self.key_id,
                    &occurred_at,
                    &next_state.as_str(),
                ],
            )?;
            sequence = next_sequence;
            state = next_state;
        }
        transaction.commit()?;
        snapshot_for_tenant(&mut client,job_id,tenant_id)
    }

    /// Reconciles failed or lease-expired attempts. This trusted API/scheduler
    /// operation verifies the ledger, marks crashed attempts interrupted, and
    /// moves eligible jobs through RETRY_WAIT before re-admission.
    pub fn reconcile_expired_attempts(&self, limit: usize) -> RuntimeResult<usize> {
        if !(1..=100).contains(&limit) {
            return Err(RuntimeError::InvalidContract("reconciliation batch must be 1..=100".into()));
        }
        let candidates = {
            let mut client = self.client.lock()
                .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
            client.query(
                "SELECT job.job_id,job.tenant_id \
                 FROM axiom_jobs AS job \
                 JOIN axiom_job_attempts AS attempt ON attempt.job_id=job.job_id AND attempt.attempt_id=job.current_attempt_id \
                 LEFT JOIN axiom_worker_leases AS lease ON lease.job_id=job.job_id \
                 WHERE job.state IN ('SANDBOX_CREATING','EXECUTING') \
                   AND (attempt.finished_at IS NOT NULL OR lease.job_id IS NULL OR lease.expires_at<=clock_timestamp()) \
                 ORDER BY job.created_at ASC,job.job_id ASC LIMIT $1",
                &[&(limit as i64)],
            )?
        };

        let mut recovered = 0usize;
        for candidate in candidates {
            let job_id: Uuid = candidate.get(0);
            let tenant_id: String = candidate.get(1);
            self.verify_ledger(&tenant_id,job_id)?;

            let mut client = self.client.lock()
                .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
            let mut transaction = client.transaction()?;
            let job = transaction.query_opt(
                "SELECT contract_json,contract_hash,state,sequence,job_expired,current_attempt_id \
                 FROM axiom_lock_job_for_update($1,$2)",
                &[&job_id,&tenant_id],
            )?;
            let Some(job) = job else {
                transaction.rollback()?;
                continue;
            };
            let contract_json: Value = job.get(0);
            let contract_hash: String = job.get::<_,String>(1).trim().to_owned();
            let state = parse_job_state(&job.get::<_,String>(2))?;
            let mut sequence: i64 = job.get(3);
            let job_expired: bool = job.get(4);
            let attempt_id: Uuid = job.get(5);
            if !matches!(state,JobState::SandboxCreating | JobState::Executing) {
                transaction.rollback()?;
                continue;
            }

            let lease = transaction.query_opt(
                "SELECT attempt_id,lease_active FROM axiom_lock_recovery_lease($1)",
                &[&job_id],
            )?;
            if let Some(ref lease_row) = lease {
                let lease_attempt: Uuid = lease_row.get(0);
                let lease_active: bool = lease_row.get(1);
                if lease_attempt != attempt_id {
                    return Err(RuntimeError::Integrity("current job attempt does not match its lease".into()));
                }
                if lease_active {
                    transaction.rollback()?;
                    continue;
                }
            }

            let attempt = transaction.query_opt(
                "SELECT attempt_number,status,finished_at FROM axiom_lock_recovery_attempt($1,$2)",
                &[&job_id,&attempt_id],
            )?.ok_or_else(|| RuntimeError::Integrity("current job attempt record is missing".into()))?;
            let attempt_number: i32 = attempt.get(0);
            let attempt_status: String = attempt.get(1);
            let finished_at: Option<SystemTime> = attempt.get(2);
            if finished_at.is_none() {
                let interrupted: bool = transaction.query_one(
                    "SELECT axiom_mark_expired_attempt_interrupted($1,$2)",
                    &[&job_id,&attempt_id],
                )?.get(0);
                if !interrupted {
                    return Err(RuntimeError::Integrity("expired attempt was not marked interrupted".into()));
                }
            } else if attempt_status != "EXECUTION_FAILED" && attempt_status != "INTERRUPTED" {
                return Err(RuntimeError::Integrity("unexpected terminal attempt state during recovery".into()));
            }

            let max_attempts = contract_json.get("max_attempts").and_then(Value::as_u64).unwrap_or(3);
            let database_now_ms: i64 = transaction.query_one(
                "SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint",
                &[],
            )?.get(0);
            let retry_exhausted = u64::try_from(attempt_number).unwrap_or(u64::MAX) >= max_attempts;
            let previous: String = transaction.query_one(
                "SELECT event_hash FROM axiom_job_events WHERE job_id=$1 AND sequence=$2",
                &[&job_id,&sequence],
            )?.get(0);
            let mut previous_hash = Some(previous.trim().to_owned());
            append_trusted_event(
                &mut transaction,&self.signing_key,&self.key_id,job_id,Some(attempt_id),
                &contract_hash,&mut sequence,&mut previous_hash,
                "WORKER_ATTEMPT_RECONCILED","axiom-recovery-service",
                json!({"attempt_number":attempt_number,"previous_status":attempt_status,"reason":if finished_at.is_some() {"execution_failed"} else {"lease_expired"}}),
                JobState::RetryWait,database_now_ms,
            )?;

            let (event_type,next_state,payload) = if job_expired {
                ("JOB_EXPIRED",JobState::Expired,json!({"reason":"job_deadline_expired"}))
            } else if retry_exhausted {
                ("JOB_RETRY_EXHAUSTED",JobState::Quarantined,json!({"attempt_number":attempt_number,"max_attempts":max_attempts}))
            } else {
                ("JOB_REQUEUED",JobState::Admitted,json!({"next_attempt":i64::from(attempt_number)+1}))
            };
            append_trusted_event(
                &mut transaction,&self.signing_key,&self.key_id,job_id,Some(attempt_id),
                &contract_hash,&mut sequence,&mut previous_hash,
                event_type,"axiom-recovery-service",payload,next_state,database_now_ms,
            )?;
            transaction.commit()?;
            recovered += 1;
        }
        Ok(recovered)
    }

    pub fn get(&self, tenant_id: &str, job_id: Uuid) -> RuntimeResult<Option<JobSnapshot>> {
        if tenant_id.is_empty() || tenant_id.len() > 128 {
            return Err(RuntimeError::InvalidContract("invalid tenant scope".into()));
        }
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let row = client.query_opt(
            "SELECT state, contract_hash, sequence, current_attempt_id \
             FROM axiom_jobs WHERE job_id=$1 AND tenant_id=$2",
            &[&job_id, &tenant_id],
        )?;
        row.map(|row| {
            let state: String = row.get(0);
            let contract_hash: String = row.get(1);
            let sequence: i64 = row.get(2);
            let attempt: Option<Uuid> = row.get(3);
            Ok(JobSnapshot {
                job_id,
                state: parse_job_state(&state)?,
                contract_hash: contract_hash.trim().to_owned(),
                sequence: u64::try_from(sequence)
                    .map_err(|_| RuntimeError::Integrity("negative job sequence".into()))?,
                current_attempt: attempt,
            })
        }).transpose()
    }


    /// Revalidates the complete tenant-scoped append-only event chain before
    /// a verifier or promotion service relies on its history.
    pub fn verify_ledger(&self, tenant_id: &str, job_id: Uuid) -> RuntimeResult<()> {
        if tenant_id.is_empty() || tenant_id.len() > 128 {
            return Err(RuntimeError::InvalidContract("invalid tenant scope".into()));
        }
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let job = client.query_opt(
            "SELECT contract_hash,sequence FROM axiom_jobs WHERE job_id=$1 AND tenant_id=$2",
            &[&job_id,&tenant_id],
        )?.ok_or(RuntimeError::JobNotFound)?;
        let expected_contract: String = job.get::<_,String>(0).trim().to_owned();
        let recorded_sequence: i64 = job.get(1);
        let mut rows = client.query(
            "SELECT event_id,sequence,event_type,actor,contract_hash,previous_hash,payload_digest,\
                    encode(payload_bytes,'hex'),event_hash,encode(signature,'hex'),\
                    (extract(epoch FROM occurred_at)*1000)::bigint \
             FROM axiom_job_events WHERE job_id=$1 ORDER BY sequence ASC",
            &[&job_id],
        )?;
        let mut expected_sequence = 1_i64;
        let mut previous: Option<String> = None;
        for row in rows.drain(..) {
            let event_id: Uuid = row.get(0);
            let sequence: i64 = row.get(1);
            let event_type: String = row.get(2);
            let actor: String = row.get(3);
            let contract_hash: String = row.get::<_,String>(4).trim().to_owned();
            let previous_hash: Option<String> = row.get::<_,Option<String>>(5)
                .map(|value| value.trim().to_owned());
            let payload_digest: String = row.get::<_,String>(6).trim().to_owned();
            let payload_hex: String = row.get(7);
            let event_hash: String = row.get::<_,String>(8).trim().to_owned();
            let signature: String = row.get(9);
            let occurred_at_ms: i64 = row.get(10);
            if sequence != expected_sequence
                || contract_hash != expected_contract
                || previous_hash != previous
            {
                return Err(RuntimeError::Integrity("PostgreSQL event sequence or predecessor mismatch".into()));
            }
            let event = LedgerEvent {
                event_id: event_id.to_string(),
                job_id: job_id.to_string(),
                sequence: u64::try_from(sequence)
                    .map_err(|_| RuntimeError::Integrity("negative ledger sequence".into()))?,
                event_type,
                occurred_at_ms,
                actor,
                contract_hash,
                previous_hash: previous_hash.clone(),
                payload_digest,
                payload_hex,
                event_hash: event_hash.clone(),
                signature,
            };
            verify_event(&self.signing_key,&event)?;
            previous=Some(event_hash);
            expected_sequence=expected_sequence.checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("ledger sequence exhausted".into()))?;
        }
        if expected_sequence-1 != recorded_sequence {
            return Err(RuntimeError::Integrity("job sequence does not match the durable event ledger".into()));
        }
        Ok(())
    }

    /// Returns a bounded, tenant-scoped page from the signed event ledger.
    /// The entire chain is verified in one repeatable-read snapshot before any
    /// event is exposed, so clients never receive an unverified progress record.
    pub fn list_events(
        &self,
        tenant_id: &str,
        job_id: Uuid,
        after_sequence: u64,
        limit: usize,
    ) -> RuntimeResult<Vec<LedgerEvent>> {
        if tenant_id.is_empty() || tenant_id.len() > 128 || !(1..=100).contains(&limit) {
            return Err(RuntimeError::InvalidContract("invalid event query scope or page size".into()));
        }
        let after = i64::try_from(after_sequence)
            .map_err(|_| RuntimeError::InvalidContract("event cursor is out of range".into()))?;
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let mut transaction = client.build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .start()?;
        let job = transaction.query_opt(
            "SELECT contract_hash,sequence FROM axiom_jobs WHERE job_id=$1 AND tenant_id=$2",
            &[&job_id,&tenant_id],
        )?.ok_or(RuntimeError::JobNotFound)?;
        let expected_contract: String = job.get::<_,String>(0).trim().to_owned();
        let recorded_sequence: i64 = job.get(1);
        let rows = transaction.query(
            "SELECT event_id,sequence,event_type,actor,contract_hash,previous_hash,payload_digest,\
                    encode(payload_bytes,'hex'),event_hash,encode(signature,'hex'),\
                    (extract(epoch FROM occurred_at)*1000)::bigint \
             FROM axiom_job_events WHERE job_id=$1 ORDER BY sequence ASC",
            &[&job_id],
        )?;
        if rows.len() > 4096 {
            return Err(RuntimeError::Integrity("job event ledger exceeds the verification safety limit".into()));
        }
        let mut expected_sequence = 1_i64;
        let mut previous: Option<String> = None;
        let mut page = Vec::with_capacity(limit);
        let mut page_payload_bytes = 0usize;
        for row in rows {
            let event_id: Uuid = row.get(0);
            let sequence: i64 = row.get(1);
            let event_type: String = row.get(2);
            let actor: String = row.get(3);
            let contract_hash: String = row.get::<_,String>(4).trim().to_owned();
            let previous_hash: Option<String> = row.get::<_,Option<String>>(5)
                .map(|value| value.trim().to_owned());
            let payload_digest: String = row.get::<_,String>(6).trim().to_owned();
            let payload_hex: String = row.get(7);
            let event_hash: String = row.get::<_,String>(8).trim().to_owned();
            let signature: String = row.get(9);
            let occurred_at_ms: i64 = row.get(10);
            if sequence != expected_sequence || contract_hash != expected_contract || previous_hash != previous {
                return Err(RuntimeError::Integrity("PostgreSQL event sequence or predecessor mismatch".into()));
            }
            let event = LedgerEvent {
                event_id: event_id.to_string(),
                job_id: job_id.to_string(),
                sequence: u64::try_from(sequence)
                    .map_err(|_| RuntimeError::Integrity("negative ledger sequence".into()))?,
                event_type,
                occurred_at_ms,
                actor,
                contract_hash,
                previous_hash: previous_hash.clone(),
                payload_digest,
                payload_hex,
                event_hash: event_hash.clone(),
                signature,
            };
            verify_event(&self.signing_key,&event)?;
            let event_payload_bytes = event.payload_hex.len() / 2;
            if sequence > after
                && page.len() < limit
                && page_payload_bytes.saturating_add(event_payload_bytes) <= 256 * 1024
            {
                page_payload_bytes += event_payload_bytes;
                page.push(event);
            }
            previous = Some(event_hash);
            expected_sequence = expected_sequence.checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("ledger sequence exhausted".into()))?;
        }
        if expected_sequence - 1 != recorded_sequence {
            return Err(RuntimeError::Integrity("job sequence does not match the durable event ledger".into()));
        }
        transaction.commit()?;
        Ok(page)
    }

    /// Claims at most one job. Worker identity is supplied by the trusted
    /// worker process, never forwarded from an untrusted API request.
    pub fn claim_next(&self, worker_id: &str, lease_ttl_ms: u64) -> RuntimeResult<Option<CloudClaim>> {
        validate_worker(worker_id)?;
        validate_ttl(lease_ttl_ms)?;
        let ttl = i64::try_from(lease_ttl_ms)
            .map_err(|_| RuntimeError::InvalidContract("lease ttl is out of range".into()))?;
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let row = client.query_opt(
            "SELECT claimed_job_id, attempt_id, lease_id, attempt_number, contract_json, \
                    contract_hash, fencing_token, lease_expires_at \
             FROM axiom_claim_next_job($1,$2)",
            &[&worker_id, &ttl],
        )?;
        let Some(row) = row else { return Ok(None); };

        let job_id: Uuid = row.get(0);
        let attempt_id: Uuid = row.get(1);
        let lease_id: Uuid = row.get(2);
        let attempt_number: i32 = row.get(3);
        let contract_json: Value = row.get(4);
        let contract_hash: String = row.get(5);
        let fencing_token: i64 = row.get(6);
        let expires_at: SystemTime = row.get(7);

        let contract: JobContract = serde_json::from_value(contract_json)?;
        let calculated_hash = contract.digest()?;
        let stored_hash = contract_hash.trim().to_owned();
        if contract.job_id != job_id || calculated_hash != stored_hash {
            return Err(RuntimeError::Integrity("claimed contract identity or digest mismatch".into()));
        }
        let attempt_number = u32::try_from(attempt_number)
            .map_err(|_| RuntimeError::Integrity("invalid attempt number".into()))?;
        let fencing_token = u64::try_from(fencing_token)
            .map_err(|_| RuntimeError::Integrity("invalid fencing token".into()))?;
        let lease = Lease {
            job_id,
            attempt_id,
            lease_id,
            worker_id: worker_id.to_owned(),
            fencing_token,
            expires_at_ms: millis_from_system_time(expires_at)?,
        };
        Ok(Some(CloudClaim { job_id, attempt_id, attempt_number, contract, contract_hash: stored_hash, lease }))
    }

    /// Appends a worker-originated lifecycle event while the database verifies
    /// the exact lease and ledger predecessor. Workers cannot verify, approve,
    /// commit, push, or deploy jobs through this capability.
    pub fn append_worker_event(
        &self,
        lease: &Lease,
        event_type: &str,
        next_state: JobState,
        payload: &Value,
        occurred_at_ms: i64,
    ) -> RuntimeResult<u64> {
        validate_worker(&lease.worker_id)?;
        if event_type.is_empty()
            || event_type.len() > 128
            || event_type.chars().any(char::is_control)
            || !matches!(next_state, JobState::SandboxCreating | JobState::Executing | JobState::OutputSealed)
        {
            return Err(RuntimeError::InvalidContract("worker lifecycle event is not permitted".into()));
        }
        let payload_bytes = serde_json::to_vec(payload)?;
        if payload_bytes.len() > 65_536 {
            return Err(RuntimeError::InvalidContract("worker event payload exceeds 64 KiB".into()));
        }

        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let context = client.query_one(
            "SELECT contract_hash,sequence,previous_hash FROM axiom_worker_event_context($1,$2,$3,$4,$5)",
            &[
                &lease.job_id,
                &lease.attempt_id,
                &lease.lease_id,
                &lease.worker_id,
                &i64::try_from(lease.fencing_token)
                    .map_err(|_| RuntimeError::Integrity("fencing token exceeds PostgreSQL BIGINT".into()))?,
            ],
        )?;
        let contract_hash: String = context.get::<_,String>(0).trim().to_owned();
        let sequence: i64 = context.get(1);
        let next_sequence = sequence.checked_add(1)
            .ok_or_else(|| RuntimeError::Integrity("job event sequence exhausted".into()))?;
        let previous_hash: Option<String> = context.get::<_,Option<String>>(2)
            .map(|value| value.trim().to_owned());

        let event_id = Uuid::new_v4();
        let event = sign_event(
            &self.signing_key,
            &event_id.to_string(),
            &lease.job_id.to_string(),
            u64::try_from(next_sequence)
                .map_err(|_| RuntimeError::Integrity("invalid next event sequence".into()))?,
            event_type,
            occurred_at_ms,
            &lease.worker_id,
            &contract_hash,
            previous_hash.clone(),
            &payload_bytes,
        )?;
        let signature = hex::decode(&event.signature)
            .map_err(|_| RuntimeError::Integrity("generated ledger signature is invalid".into()))?;
        let payload_json = Json(payload.clone());
        let occurred_at = system_time_from_millis(occurred_at_ms)?;
        let fencing_token = i64::try_from(lease.fencing_token)
            .map_err(|_| RuntimeError::Integrity("fencing token exceeds PostgreSQL BIGINT".into()))?;

        let recorded_sequence: i64 = client.query_one(
            "SELECT axiom_append_worker_event($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
            &[
                &lease.job_id,
                &lease.attempt_id,
                &lease.lease_id,
                &lease.worker_id,
                &fencing_token,
                &previous_hash,
                &event_id,
                &event_type,
                &payload_json,
                &payload_bytes,
                &event.payload_digest,
                &event.event_hash,
                &signature,
                &self.key_id,
                &occurred_at,
                &next_state.as_str(),
            ],
        )?.get(0);
        if recorded_sequence != next_sequence {
            return Err(RuntimeError::Integrity("database returned an unexpected ledger sequence".into()));
        }
        u64::try_from(recorded_sequence)
            .map_err(|_| RuntimeError::Integrity("negative ledger sequence".into()))
    }

    pub fn heartbeat(
        &self,
        lease: &Lease,
        lease_ttl_ms: u64,
        provisioning: bool,
        workspace_uri: Option<&str>,
        checkpoint_uri: Option<&str>,
    ) -> RuntimeResult<Lease> {
        validate_worker(&lease.worker_id)?;
        validate_ttl(lease_ttl_ms)?;
        validate_object_uri(workspace_uri)?;
        validate_object_uri(checkpoint_uri)?;
        let ttl = i64::try_from(lease_ttl_ms)
            .map_err(|_| RuntimeError::InvalidContract("lease ttl is out of range".into()))?;
        let status = if provisioning { "PROVISIONING" } else { "RUNNING" };
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let expires_at: SystemTime = client.query_one(
            "SELECT axiom_heartbeat_attempt($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[
                &lease.job_id,
                &lease.attempt_id,
                &lease.lease_id,
                &lease.worker_id,
                &i64::try_from(lease.fencing_token)
                    .map_err(|_| RuntimeError::Integrity("fencing token exceeds PostgreSQL BIGINT".into()))?,
                &ttl,
                &status,
                &workspace_uri,
                &checkpoint_uri,
            ],
        )?.get(0);
        Ok(Lease { expires_at_ms: millis_from_system_time(expires_at)?, ..lease.clone() })
    }

    /// Atomically reserves output tokens against the job-wide budget. Reservations
    /// survive worker crashes and retries because they are summed across attempts.
    pub fn reserve_model_tokens(&self, lease: &Lease, requested_tokens: u32) -> RuntimeResult<u32> {
        validate_worker(&lease.worker_id)?;
        if !(1..=8192).contains(&requested_tokens) {
            return Err(RuntimeError::InvalidContract("model token reservation must be 1..=8192".into()));
        }
        let fencing_token = i64::try_from(lease.fencing_token)
            .map_err(|_| RuntimeError::Integrity("fencing token exceeds PostgreSQL BIGINT".into()))?;
        let requested = i64::from(requested_tokens);
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let allowed: i64 = client.query_one(
            "SELECT axiom_reserve_model_tokens($1,$2,$3,$4,$5,$6)",
            &[
                &lease.job_id,&lease.attempt_id,&lease.lease_id,&lease.worker_id,
                &fencing_token,&requested,
            ],
        )?.get(0);
        u32::try_from(allowed)
            .map_err(|_| RuntimeError::Integrity("database returned an invalid model token reservation".into()))
    }

    /// Records the executor's result only. This does not verify output, advance
    /// the job to VERIFYING, approve changes, commit, push, or deploy.
    pub fn record_result(
        &self,
        lease: &Lease,
        status: AttemptResultStatus,
        exit_code: Option<i32>,
        summary: Option<&str>,
        checkpoint_uri: Option<&str>,
    ) -> RuntimeResult<()> {
        validate_worker(&lease.worker_id)?;
        validate_object_uri(checkpoint_uri)?;
        if summary.is_some_and(|value| value.as_bytes().len() > MAX_SUMMARY_BYTES) {
            return Err(RuntimeError::InvalidContract("attempt summary exceeds 8 KiB".into()));
        }
        let fencing_token = i64::try_from(lease.fencing_token)
            .map_err(|_| RuntimeError::Integrity("fencing token exceeds PostgreSQL BIGINT".into()))?;
        let mut client = self.client.lock()
            .map_err(|_| RuntimeError::Integrity("PostgreSQL coordinator mutex poisoned".into()))?;
        let recorded: bool = client.query_one(
            "SELECT axiom_record_attempt_result($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[
                &lease.job_id,
                &lease.attempt_id,
                &lease.lease_id,
                &lease.worker_id,
                &fencing_token,
                &status.as_str(),
                &exit_code,
                &summary,
                &checkpoint_uri,
            ],
        )?.get(0);
        if recorded { Ok(()) } else {
            Err(RuntimeError::Integrity("database did not record attempt result".into()))
        }
    }
}

fn snapshot_for_tenant(client: &mut Client, job_id: Uuid, tenant_id: &str) -> RuntimeResult<JobSnapshot> {
    let row = client.query_one(
        "SELECT state, contract_hash, sequence, current_attempt_id \
         FROM axiom_jobs WHERE job_id=$1 AND tenant_id=$2",
        &[&job_id, &tenant_id],
    )?;
    let state: String = row.get(0);
    let contract_hash: String = row.get(1);
    let sequence: i64 = row.get(2);
    let attempt: Option<Uuid> = row.get(3);
    Ok(JobSnapshot {
        job_id,
        state: parse_job_state(&state)?,
        contract_hash: contract_hash.trim().to_owned(),
        sequence: u64::try_from(sequence)
            .map_err(|_| RuntimeError::Integrity("negative job sequence".into()))?,
        current_attempt: attempt,
    })
}

fn parse_job_state(value: &str) -> RuntimeResult<JobState> {
    match value {
        "RECEIVED" => Ok(JobState::Received),
        "VALIDATING" => Ok(JobState::Validating),
        "QUEUED" => Ok(JobState::Queued),
        "WAITING_FOR_TRIGGER" => Ok(JobState::WaitingForTrigger),
        "ADMITTED" => Ok(JobState::Admitted),
        "SANDBOX_CREATING" => Ok(JobState::SandboxCreating),
        "EXECUTING" => Ok(JobState::Executing),
        "OUTPUT_SEALED" => Ok(JobState::OutputSealed),
        "VERIFYING" => Ok(JobState::Verifying),
        "REPAIR_PENDING" => Ok(JobState::RepairPending),
        "AWAITING_APPROVAL" => Ok(JobState::AwaitingApproval),
        "READY_TO_COMMIT" => Ok(JobState::ReadyToCommit),
        "COMMITTING" => Ok(JobState::Committing),
        "COMMITTED" => Ok(JobState::Committed),
        "QUARANTINED" => Ok(JobState::Quarantined),
        "PAUSED" => Ok(JobState::Paused),
        "CANCEL_REQUESTED" => Ok(JobState::CancelRequested),
        "RETRY_WAIT" => Ok(JobState::RetryWait),
        "EXPIRED" => Ok(JobState::Expired),
        "ROLLING_BACK" => Ok(JobState::RollingBack),
        "ROLLED_BACK" => Ok(JobState::RolledBack),
        _ => Err(RuntimeError::Integrity("database contains an unknown job state".into())),
    }
}

fn validate_worker(worker_id: &str) -> RuntimeResult<()> {
    if worker_id.is_empty()
        || worker_id.len() > MAX_WORKER_ID_BYTES
        || worker_id.chars().any(char::is_control)
    {
        return Err(RuntimeError::InvalidContract("worker id must contain 1..=128 safe bytes".into()));
    }
    Ok(())
}

fn validate_ttl(ttl_ms: u64) -> RuntimeResult<()> {
    if !(MIN_LEASE_TTL_MS..=MAX_LEASE_TTL_MS).contains(&ttl_ms) {
        return Err(RuntimeError::InvalidContract("lease ttl must be between 1 and 300 seconds".into()));
    }
    Ok(())
}

fn validate_object_uri(uri: Option<&str>) -> RuntimeResult<()> {
    let Some(uri) = uri else { return Ok(()); };
    let allowed_scheme = ["s3://", "gs://", "az://", "r2://", "renderdisk://"]
        .iter().any(|scheme| uri.starts_with(scheme));
    if !allowed_scheme
        || uri.len() > MAX_OBJECT_URI_BYTES
        || uri.contains('?')
        || uri.contains('#')
        || uri.contains('@')
        || uri.chars().any(char::is_whitespace)
    {
        return Err(RuntimeError::InvalidContract("workspace and checkpoint references must be bounded opaque object-storage URIs without embedded credentials".into()));
    }
    Ok(())
}

fn append_trusted_event(
    transaction: &mut postgres::Transaction<'_>,
    signing_key: &[u8],
    key_id: &str,
    job_id: Uuid,
    attempt_id: Option<Uuid>,
    contract_hash: &str,
    sequence: &mut i64,
    previous_hash: &mut Option<String>,
    event_type: &str,
    actor: &str,
    payload: Value,
    next_state: JobState,
    occurred_at_ms: i64,
) -> RuntimeResult<()> {
    let payload_bytes = serde_json::to_vec(&payload)?;
    let predecessor = (*previous_hash).clone();
    let next_sequence = sequence.checked_add(1)
        .ok_or_else(|| RuntimeError::Integrity("job event sequence exhausted".into()))?;
    let event_id = Uuid::new_v4();
    let event = sign_event(
        signing_key,
        &event_id.to_string(),
        &job_id.to_string(),
        u64::try_from(next_sequence)
            .map_err(|_| RuntimeError::Integrity("invalid next event sequence".into()))?,
        event_type,
        occurred_at_ms,
        actor,
        contract_hash,
        predecessor.clone(),
        &payload_bytes,
    )?;
    let signature = hex::decode(&event.signature)
        .map_err(|_| RuntimeError::Integrity("generated ledger signature is invalid".into()))?;
    let payload_json = Json(payload);
    let occurred_at = system_time_from_millis(occurred_at_ms)?;
    transaction.query_one(
        "SELECT axiom_append_event($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
        &[
            &job_id,&event_id,&event_type,&actor,&attempt_id,&contract_hash,
            &predecessor,&payload_json,&payload_bytes,&event.payload_digest,
            &event.event_hash,&signature,&key_id,&occurred_at,&next_state.as_str(),
        ],
    )?;
    *sequence = next_sequence;
    *previous_hash = Some(event.event_hash);
    Ok(())
}

fn system_time_from_millis(value: i64) -> RuntimeResult<SystemTime> {
    if value >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_millis(value as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_millis(value.unsigned_abs()))
    }.ok_or_else(|| RuntimeError::InvalidContract("timestamp is outside the supported range".into()))
}

fn millis_from_system_time(value: SystemTime) -> RuntimeResult<i64> {
    let millis = match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_millis())
            .map_err(|_| RuntimeError::Integrity("database timestamp is outside the supported range".into()))?,
        Err(error) => -i128::try_from(error.duration().as_millis())
            .map_err(|_| RuntimeError::Integrity("database timestamp is outside the supported range".into()))?,
    };
    i64::try_from(millis)
        .map_err(|_| RuntimeError::Integrity("database timestamp is outside the supported range".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_worker_limits_are_strict_and_bounded() {
        assert!(validate_worker("render-worker-1").is_ok());
        assert!(validate_worker("").is_err());
        assert!(validate_worker(&"x".repeat(129)).is_err());
        assert!(validate_ttl(1_000).is_ok());
        assert!(validate_ttl(300_000).is_ok());
        assert!(validate_ttl(999).is_err());
        assert!(validate_ttl(300_001).is_err());
    }

    #[test]
    fn object_references_cannot_embed_credentials_or_signed_queries() {
        assert!(validate_object_uri(Some("s3://axiom/jobs/123/checkpoint")).is_ok());
        assert!(validate_object_uri(Some("renderdisk://workspaces/job/attempt")).is_ok());
        assert!(validate_object_uri(Some("s3://user:secret@bucket/object")).is_err());
        assert!(validate_object_uri(Some("https://bucket/object?token=secret")).is_err());
        assert!(validate_object_uri(Some("/tmp/workspace")).is_err());
    }

    #[test]
    fn timestamps_round_trip_at_millisecond_precision() {
        for timestamp in [0, 1, 1_700_000_000_123, -1_000] {
            let encoded = system_time_from_millis(timestamp).unwrap();
            assert_eq!(millis_from_system_time(encoded).unwrap(), timestamp);
        }
    }
}
