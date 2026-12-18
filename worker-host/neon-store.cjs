"use strict";

const crypto = require("node:crypto");

function requiredString(value, label, max = 4096) {
  if (typeof value !== "string" || !value.trim() || Buffer.byteLength(value) > max) {
    throw new TypeError(label + " must be a non-empty string no larger than " + max + " bytes.");
  }
  return value;
}

function createNeonExecutionStore(options = {}) {
  const pool = options.pool;
  if (!pool || typeof pool.query !== "function" || typeof pool.connect !== "function") {
    throw new TypeError("A PostgreSQL-compatible pool is required.");
  }

  async function transaction(work) {
    const client = await pool.connect();
    try {
      await client.query("BEGIN");
      const result = await work(client);
      await client.query("COMMIT");
      return result;
    } catch (error) {
      try { await client.query("ROLLBACK"); } catch {}
      throw error;
    } finally {
      client.release();
    }
  }

  return {
    async createRun(input) {
      const ownerId = requiredString(input.ownerId, "ownerId", 256);
      const projectId = requiredString(input.projectId, "projectId", 256);
      const repositoryUrl = requiredString(input.repositoryUrl, "repositoryUrl", 2048);
      const baseBranch = requiredString(input.baseBranch, "baseBranch", 200);
      const objective = requiredString(input.objective, "objective", 32768);
      const idempotencyKey = requiredString(input.idempotencyKey, "idempotencyKey", 128);
      const maxIterations = Number.isInteger(input.maxIterations) ? input.maxIterations : 25;
      if (maxIterations < 1 || maxIterations > 500) throw new RangeError("maxIterations must be between 1 and 500.");
      const maxCostMicrousd = Number.isSafeInteger(input.maxCostMicrousd) ? input.maxCostMicrousd : 0;
      if (maxCostMicrousd < 0) throw new RangeError("maxCostMicrousd cannot be negative.");
      return transaction(async client => {
        await client.query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))", [ownerId + ":" + idempotencyKey]);
        const existing = await client.query(
          "SELECT id, status, created_at FROM axiom_cloud.runs WHERE owner_id = $1 AND metadata->>'idempotency_key' = $2 LIMIT 1",
          [ownerId, idempotencyKey]
        );
        if (existing.rows[0]) return { ...existing.rows[0], duplicate: true };
        const inserted = await client.query(
          "INSERT INTO axiom_cloud.runs(owner_id, project_id, repository_url, base_branch, objective, status, max_iterations, max_cost_microusd, metadata) VALUES ($1,$2,$3,$4,$5,'active',$6,$7,jsonb_build_object('idempotency_key',$8)) RETURNING id, status, created_at",
          [ownerId, projectId, repositoryUrl, baseBranch, objective, maxIterations, maxCostMicrousd, idempotencyKey]
        );
        const run = inserted.rows[0];
        await client.query(
          "INSERT INTO axiom_cloud.jobs(run_id,idempotency_key,kind,status,iteration,task_key,title,prompt,input) VALUES ($1,$2,'plan','queued',0,'initial-plan','Plan objective',$3,$4::jsonb)",
          [run.id, "initial-plan:" + idempotencyKey, objective, JSON.stringify({ repositoryUrl, baseBranch, projectId })]
        );
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,'run.created',$3::jsonb)",
          [run.id, crypto.randomUUID(), JSON.stringify({ projectId, maxIterations })]
        );
        return { ...run, duplicate: false };
      });
    },

    async claimNextJob(workerId, leaseSeconds = 90) {
      requiredString(workerId, "workerId", 200);
      const result = await pool.query(
        "SELECT * FROM axiom_cloud.claim_next_job($1,$2)",
        [workerId, leaseSeconds]
      );
      return result.rows[0] || null;
    },

    async markRunning(jobId, leaseToken) {
      const result = await pool.query(
        "UPDATE axiom_cloud.jobs SET status='running',updated_at=now() WHERE id=$1 AND lease_token=$2 AND status='leased' AND lease_expires_at>now() RETURNING id",
        [jobId, leaseToken]
      );
      return result.rowCount === 1;
    },

    async heartbeat(jobId, leaseToken, leaseSeconds = 90) {
      const result = await pool.query(
        "SELECT axiom_cloud.heartbeat_job($1,$2,$3) AS renewed",
        [jobId, leaseToken, leaseSeconds]
      );
      return result.rows[0]?.renewed === true;
    },

    async finish(jobId, leaseToken, status, result = null, error = null) {
      const response = await pool.query(
        "SELECT axiom_cloud.finish_job($1,$2,$3,$4::jsonb,$5::jsonb) AS accepted",
        [jobId, leaseToken, status, result === null ? null : JSON.stringify(result), error === null ? null : JSON.stringify(error)]
      );
      return response.rows[0]?.accepted === true;
    },

    async recordIterationResult(input) {
      const runId = requiredString(input.runId, "runId", 128);
      const iterationNumber = input.iterationNumber;
      if (!Number.isInteger(iterationNumber) || iterationNumber < 1 || iterationNumber > 15) {
        throw new RangeError("iterationNumber must be between 1 and 15.");
      }
      if (typeof input.passed !== "boolean") throw new TypeError("passed must be an explicit boolean.");
      const passed = input.passed;
      const fingerprint = passed ? null : requiredString(input.failureFingerprint, "failureFingerprint", 256);
      const evidence = input.evidence && typeof input.evidence === "object" && !Array.isArray(input.evidence) ? input.evidence : {};
      if (!Number.isInteger(evidence.testExitCode)) {
        throw new TypeError("evidence.testExitCode must contain the observed test or build process exit code.");
      }
      if ((passed && evidence.testExitCode !== 0) || (!passed && evidence.testExitCode === 0)) {
        throw new Error("The verification outcome must agree with the observed process exit code.");
      }
      return transaction(async client => {
        const locked = await client.query(
          "SELECT id,status,stop_requested,max_iterations,iteration_count,session_number,session_iteration_count,session_iteration_limit,consecutive_failure_count,last_failure_fingerprint,blocked_reason FROM axiom_cloud.runs WHERE id=$1 FOR UPDATE",
          [runId]
        );
        const run = locked.rows[0];
        if (!run) return { accepted: false, reason: "run_not_found" };
        const prior = await client.query(
          "SELECT id,outcome FROM axiom_cloud.iteration_results WHERE run_id=$1 AND session_number=$2 AND iteration_number=$3",
          [runId, run.session_number, iterationNumber]
        );
        if (prior.rows[0]) return { accepted: false, duplicate: true, status: run.status, outcome: prior.rows[0].outcome };
        if (run.status !== "active" || run.stop_requested) return { accepted: false, reason: "run_not_active", status: run.status };
        const expectedIteration = Number(run.session_iteration_count) + 1;
        if (iterationNumber !== expectedIteration) {
          throw new Error("Iteration result must be recorded exactly once and in order; expected " + expectedIteration + ".");
        }
        const inserted = await client.query(
          "INSERT INTO axiom_cloud.iteration_results(run_id,session_number,iteration_number,outcome,failure_fingerprint,evidence) VALUES ($1,$2,$3,$4,$5,$6::jsonb) ON CONFLICT(run_id,session_number,iteration_number) DO NOTHING RETURNING id",
          [runId, run.session_number, iterationNumber, passed ? "passed" : "failed", fingerprint, JSON.stringify(evidence)]
        );
        if (inserted.rowCount !== 1) return { accepted: false, duplicate: true, status: run.status };
        const sameFailure = !passed && run.last_failure_fingerprint === fingerprint;
        const failureCount = passed ? 0 : (sameFailure ? Number(run.consecutive_failure_count) + 1 : 1);
        const failureBreaker = !passed && failureCount >= 3;
        const sessionCount = Number(run.session_iteration_count) + 1;
        const lifetimeCount = Number(run.iteration_count) + 1;
        const lifetimeLimitReached = lifetimeCount >= Number(run.max_iterations);
        const sessionLimitReached = sessionCount >= Number(run.session_iteration_limit);
        const nextStatus = failureBreaker ? "blocked" : lifetimeLimitReached || sessionLimitReached ? "paused" : "active";
        const blockedReason = failureBreaker ? "repeated_failure_breaker" : lifetimeLimitReached ? "lifetime_iteration_limit" : sessionLimitReached ? "session_iteration_limit" : null;
        await client.query(
          "UPDATE axiom_cloud.runs SET session_iteration_count=$2,iteration_count=$3,consecutive_failure_count=$4,last_failure_fingerprint=$5,status=$6,blocked_reason=$7,updated_at=now() WHERE id=$1",
          [runId, sessionCount, lifetimeCount, failureCount, passed ? null : fingerprint, nextStatus, blockedReason]
        );
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,$3,$4::jsonb)",
          [runId, crypto.randomUUID(), failureBreaker ? "run.repeated_failure_breaker" : lifetimeLimitReached ? "run.lifetime_limit_reached" : sessionLimitReached ? "run.session_limit_reached" : "run.iteration_recorded",
            JSON.stringify({ sessionNumber: run.session_number, iterationNumber, outcome: passed ? "passed" : "failed", consecutiveFailureCount: failureCount, failureFingerprint: fingerprint, status: nextStatus, lifetimeIterationCount: lifetimeCount, maxIterations: Number(run.max_iterations), evidence })]
        );
        if (failureBreaker || lifetimeLimitReached) {
          const haltCode = failureBreaker ? "repeated_failure_breaker" : "lifetime_iteration_limit";
          const haltMessage = failureBreaker ? "Run blocked after three consecutive identical verification failures" : "Run paused after reaching its configured lifetime iteration limit";
          await client.query(
            "UPDATE axiom_cloud.job_attempts a SET status='cancelled',finished_at=now(),error=jsonb_build_object('code',$2,'message',$3) FROM axiom_cloud.jobs j WHERE a.job_id=j.id AND j.run_id=$1 AND j.status IN ('leased','running','reviewing') AND a.lease_token=j.lease_token AND a.status='running'",
            [runId, haltCode, haltMessage]
          );
          await client.query(
            "UPDATE axiom_cloud.jobs SET status='blocked',finished_at=now(),updated_at=now(),lease_owner=NULL,lease_token=NULL,lease_expires_at=NULL,heartbeat_at=NULL,error=jsonb_build_object('code',$2,'message',$3) WHERE run_id=$1 AND status IN ('queued','leased','running','reviewing')",
            [runId, haltCode, failureBreaker ? "Three consecutive verification iterations failed with the same fingerprint" : "Configured lifetime iteration limit reached"]
          );
        }
        return { accepted: true, status: nextStatus, blockedReason, sessionNumber: Number(run.session_number), sessionIterationCount: sessionCount, lifetimeIterationCount: lifetimeCount, lifetimeLimitReached, sessionLimitReached, consecutiveFailureCount: failureCount, failureBreaker };
      });
    },

    async continueRun(runId, ownerId) {
      requiredString(ownerId, "ownerId", 256);
      return transaction(async client => {
        const result = await client.query(
          "UPDATE axiom_cloud.runs SET status='active',session_number=session_number+1,session_iteration_count=0,blocked_reason=NULL,updated_at=now() WHERE id=$1 AND owner_id=$2 AND status='paused' AND stop_requested=false AND blocked_reason='session_iteration_limit' RETURNING id,session_number",
          [runId, ownerId]
        );
        if (result.rowCount !== 1) return false;
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,'run.continued',$3::jsonb)",
          [runId, crypto.randomUUID(), JSON.stringify({ sessionNumber: result.rows[0].session_number, sessionIterationLimit: 15 })]
        );
        return true;
      });
    },

    async appendEvent(runId, eventType, payload = {}, jobId = null, eventId = crypto.randomUUID()) {
      requiredString(eventType, "eventType", 120);
      const result = await pool.query(
        "INSERT INTO axiom_cloud.run_events(run_id,job_id,event_id,event_type,payload) VALUES ($1,$2,$3,$4,$5::jsonb) ON CONFLICT(run_id,event_id) DO NOTHING RETURNING sequence",
        [runId, jobId, eventId, eventType, JSON.stringify(payload)]
      );
      return result.rows[0]?.sequence ?? null;
    },

    async saveCheckpoint(input) {
      const result = await pool.query(
        "INSERT INTO axiom_cloud.checkpoints(run_id,job_id,iteration,checkpoint_type,repository_commit,branch_name,workspace_ref,state) VALUES ($1,$2,$3,$4,$5,$6,$7,$8::jsonb) RETURNING id,created_at",
        [input.runId, input.jobId || null, input.iteration, requiredString(input.checkpointType, "checkpointType", 80), input.repositoryCommit || null, input.branchName || null, input.workspaceRef || null, JSON.stringify(input.state || {})]
      );
      return result.rows[0];
    },

    async pauseRun(runId, ownerId) {
      return transaction(async client => {
        const result = await client.query(
          "UPDATE axiom_cloud.runs SET status='paused',updated_at=now() WHERE id=$1 AND owner_id=$2 AND status='active' AND stop_requested=false RETURNING id",
          [runId, ownerId]
        );
        if (result.rowCount !== 1) return false;
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,'run.paused','{}'::jsonb)",
          [runId, crypto.randomUUID()]
        );
        return true;
      });
    },

    async resumeRun(runId, ownerId) {
      return transaction(async client => {
        const result = await client.query(
          "UPDATE axiom_cloud.runs SET status='active',updated_at=now() WHERE id=$1 AND owner_id=$2 AND status='paused' AND stop_requested=false AND blocked_reason IS DISTINCT FROM 'session_iteration_limit' RETURNING id",
          [runId, ownerId]
        );
        if (result.rowCount !== 1) return false;
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,'run.resumed','{}'::jsonb)",
          [runId, crypto.randomUUID()]
        );
        return true;
      });
    },

    async requestStop(runId, ownerId) {
      return transaction(async client => {
        const result = await client.query(
          "UPDATE axiom_cloud.runs SET stop_requested=true,status='cancelled',updated_at=now(),completed_at=now() WHERE id=$1 AND owner_id=$2 AND status NOT IN ('completed','failed','cancelled') RETURNING id",
          [runId, ownerId]
        );
        if (result.rowCount !== 1) return false;

        // Cancel attempts before clearing job lease tokens: this preserves an auditable
        // terminal attempt record while immediately fencing every in-flight worker.
        await client.query(
          "UPDATE axiom_cloud.job_attempts a SET status='cancelled',finished_at=now(),error=jsonb_build_object('code','run_cancelled','message','Run was stopped by its owner') FROM axiom_cloud.jobs j WHERE a.job_id=j.id AND j.run_id=$1 AND j.status IN ('leased','running','reviewing') AND a.lease_token=j.lease_token AND a.status='running'",
          [runId]
        );
        await client.query(
          "UPDATE axiom_cloud.jobs SET status='cancelled',finished_at=now(),updated_at=now(),lease_owner=NULL,lease_token=NULL,lease_expires_at=NULL,heartbeat_at=NULL,error=jsonb_build_object('code','run_cancelled','message','Run was stopped by its owner') WHERE run_id=$1 AND status IN ('queued','leased','running','reviewing')",
          [runId]
        );
        await client.query(
          "INSERT INTO axiom_cloud.run_events(run_id,event_id,event_type,payload) VALUES ($1,$2,'run.stop_requested','{}'::jsonb)",
          [runId, crypto.randomUUID()]
        );
        return true;
      });
    },

    async close() {
      if (options.ownsPool && typeof pool.end === "function") await pool.end();
    }
  };
}

function createNeonPoolFromEnvironment(env = process.env) {
  const connectionString = env.NEON_DATABASE_URL;
  if (typeof connectionString !== "string" || !connectionString.trim()) {
    throw new Error("NEON_DATABASE_URL is required for the Neon execution store.");
  }
  const { Pool } = require("pg");
  return new Pool({
    connectionString,
    max: Number.isInteger(Number(env.NEON_POOL_MAX)) ? Math.max(1, Math.min(20, Number(env.NEON_POOL_MAX))) : 5,
    idleTimeoutMillis: 30000,
    connectionTimeoutMillis: 10000,
    allowExitOnIdle: false,
    ssl: env.NEON_SSL_REJECT_UNAUTHORIZED === "false"
      ? { rejectUnauthorized: false }
      : { rejectUnauthorized: true }
  });
}

module.exports = { createNeonExecutionStore, createNeonPoolFromEnvironment };
