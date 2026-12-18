"use strict";
const crypto = require("node:crypto");

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { Pool } = require("pg");
const { createNeonExecutionStore } = require("./neon-store.cjs");

const connectionString = process.env.AXIOM_TEST_DATABASE_URL;

test("Neon ledger migration and execution lifecycle work on real PostgreSQL", {
  skip: !connectionString
}, async () => {
  const pool = new Pool({ connectionString, max: 5 });
  const store = createNeonExecutionStore({ pool });
  try {
    const migration = fs.readFileSync(
      path.join(__dirname, "..", "cloud", "migrations", "0001_execution_ledger.sql"),
      "utf8"
    );
    await pool.query(migration);
    await pool.query(
      "TRUNCATE axiom_cloud.review_decisions, axiom_cloud.checkpoints, axiom_cloud.run_events, axiom_cloud.job_attempts, axiom_cloud.jobs, axiom_cloud.runs RESTART IDENTITY CASCADE"
    );

    const input = {
      ownerId: "integration-owner",
      projectId: "integration-project",
      repositoryUrl: "https://github.com/example/repository.git",
      baseBranch: "main",
      objective: "Exercise durable execution lifecycle",
      idempotencyKey: "integration-run-1",
      maxIterations: 5
    };
    const run = await store.createRun(input);
    assert.equal(run.duplicate, false);
    const duplicate = await store.createRun(input);
    assert.equal(duplicate.id, run.id);
    assert.equal(duplicate.duplicate, true);

    // Ownership checks are exercised against PostgreSQL, not only mocked SQL.
    assert.equal(await store.pauseRun(run.id, "wrong-owner"), false);
    assert.equal(await store.resumeRun(run.id, "wrong-owner"), false);
    assert.equal(await store.requestStop(run.id, "wrong-owner"), false);
    const unauthorizedEvents = await pool.query(
      "SELECT count(*)::int AS count FROM axiom_cloud.run_events WHERE run_id=$1 AND event_type IN ('run.paused','run.resumed','run.stop_requested')",
      [run.id]
    );
    assert.equal(unauthorizedEvents.rows[0].count, 0);

    const first = await store.claimNextJob("integration-worker-a", 60);
    assert.ok(first);
    assert.equal(first.run_id, run.id);
    assert.equal(first.status, "leased");

    assert.equal(await store.pauseRun(run.id, input.ownerId), true);
    const pausedState = await pool.query("SELECT status FROM axiom_cloud.runs WHERE id=$1", [run.id]);
    assert.equal(pausedState.rows[0].status, "paused");
    assert.equal(await store.claimNextJob("integration-worker-b", 60), null);
    assert.equal(await store.resumeRun(run.id, input.ownerId), true);
    assert.equal(await store.heartbeat(first.id, first.lease_token, 60), true);
    assert.equal(await store.finish(first.id, first.lease_token, "succeeded", { summary: "integration passed" }), true);
    assert.equal(await store.finish(first.id, first.lease_token, "succeeded", { summary: "stale retry" }), false);

    const recoveryRun = await store.createRun({ ...input, idempotencyKey: "integration-run-recovery" });
    const expired = await store.claimNextJob("integration-worker-expired", 60);
    assert.ok(expired);
    assert.equal(expired.run_id, recoveryRun.id);
    await pool.query(
      "UPDATE axiom_cloud.jobs SET lease_expires_at=now()-interval '1 second' WHERE id=$1",
      [expired.id]
    );
    const reclaimed = await store.claimNextJob("integration-worker-reclaimed", 60);
    assert.ok(reclaimed);
    assert.equal(reclaimed.id, expired.id);
    assert.notEqual(reclaimed.lease_token, expired.lease_token);
    assert.equal(await store.heartbeat(expired.id, expired.lease_token, 60), false);
    assert.equal(await store.finish(expired.id, expired.lease_token, "succeeded", { summary: "stale" }), false);
    assert.equal(await store.finish(reclaimed.id, reclaimed.lease_token, "succeeded", { summary: "recovered" }), true);

    const concurrentA = await store.createRun({ ...input, idempotencyKey: "integration-concurrent-a" });
    const concurrentB = await store.createRun({ ...input, idempotencyKey: "integration-concurrent-b" });
    const claims = await Promise.all([
      store.claimNextJob("integration-concurrent-worker-a", 60),
      store.claimNextJob("integration-concurrent-worker-b", 60)
    ]);
    assert.ok(claims[0] && claims[1]);
    assert.notEqual(claims[0].id, claims[1].id);
    assert.deepEqual(new Set(claims.map(item => item.run_id)), new Set([concurrentA.id, concurrentB.id]));
    assert.equal(await store.finish(claims[0].id, claims[0].lease_token, "succeeded", { summary: "claimed once" }), true);
    assert.equal(await store.finish(claims[1].id, claims[1].lease_token, "succeeded", { summary: "claimed once" }), true);

    const stopRun = await store.createRun({ ...input, idempotencyKey: "integration-run-stop" });
    const stopJob = await store.claimNextJob("integration-worker-stop", 60);
    assert.ok(stopJob);
    assert.equal(stopJob.run_id, stopRun.id);
    assert.equal(await store.requestStop(stopRun.id, "wrong-owner"), false);
    assert.equal(await store.heartbeat(stopJob.id, stopJob.lease_token, 60), true);
    assert.equal(await store.requestStop(stopRun.id, input.ownerId), true);
    assert.equal(await store.heartbeat(stopJob.id, stopJob.lease_token, 60), false);
    assert.equal(await store.finish(stopJob.id, stopJob.lease_token, "succeeded", { summary: "must be fenced" }), false);

    const stopped = await pool.query(
      "SELECT status, stop_requested FROM axiom_cloud.runs WHERE id=$1",
      [stopRun.id]
    );
    assert.equal(stopped.rows[0].status, "cancelled");
    assert.equal(stopped.rows[0].stop_requested, true);
    const cancelled = await pool.query(
      "SELECT status, lease_token FROM axiom_cloud.jobs WHERE id=$1",
      [stopJob.id]
    );
    assert.equal(cancelled.rows[0].status, "cancelled");
    assert.equal(cancelled.rows[0].lease_token, null);
  } finally {
    await pool.end();
  }
});


test("session cap, Continue and repeated-failure breaker persist in PostgreSQL", {
  skip: !connectionString
}, async () => {
  const pool = new Pool({ connectionString, max: 5 });
  const store = createNeonExecutionStore({ pool });
  try {
    const migrationRoot = path.join(__dirname, "..", "cloud", "migrations");
    await pool.query(fs.readFileSync(path.join(migrationRoot, "0001_execution_ledger.sql"), "utf8"));
    await pool.query(fs.readFileSync(path.join(migrationRoot, "0002_session_safety_circuit_breakers.sql"), "utf8"));

    const base = {
      ownerId: "safety-integration-owner",
      projectId: "safety-integration-project",
      repositoryUrl: "https://github.com/example/repository.git",
      baseBranch: "main",
      objective: "Verify session safety",
      maxIterations: 100
    };

    const sessionRun = await store.createRun({ ...base, idempotencyKey: "session-limit-" + crypto.randomUUID() });
    for (let iteration = 1; iteration <= 15; iteration++) {
      const result = await store.recordIterationResult({
        runId: sessionRun.id, iterationNumber: iteration, passed: true,
        evidence: { testExitCode: 0, reviewerAccepted: true }
      });
      assert.equal(result.accepted, true);
      assert.equal(result.sessionIterationCount, iteration);
      if (iteration === 1) {
        const replay = await store.recordIterationResult({
          runId: sessionRun.id, iterationNumber: 1, passed: true,
          evidence: { testExitCode: 0, reviewerAccepted: true }
        });
        assert.equal(replay.duplicate, true);
      }
    }
    const capped = await pool.query(
      "SELECT status,session_number,session_iteration_count,iteration_count,blocked_reason FROM axiom_cloud.runs WHERE id=$1",
      [sessionRun.id]
    );
    assert.deepEqual(capped.rows[0], {
      status: "paused", session_number: 1, session_iteration_count: 15,
      iteration_count: 15, blocked_reason: "session_iteration_limit"
    });
    assert.equal(await store.continueRun(sessionRun.id, base.ownerId), true);
    const continued = await pool.query(
      "SELECT status,session_number,session_iteration_count,iteration_count FROM axiom_cloud.runs WHERE id=$1",
      [sessionRun.id]
    );
    assert.deepEqual(continued.rows[0], {
      status: "active", session_number: 2, session_iteration_count: 0, iteration_count: 15
    });
    // Clear the session's unused planning job so the breaker test claims only its own work.
    assert.equal(await store.requestStop(sessionRun.id, base.ownerId), true);

    const lifetimeRun = await store.createRun({
      ...base, maxIterations: 2, idempotencyKey: "lifetime-limit-" + crypto.randomUUID()
    });
    const lifetimeJob = await store.claimNextJob("safety-lifetime-worker", 60);
    assert.ok(lifetimeJob);
    assert.equal(lifetimeJob.run_id, lifetimeRun.id);
    for (let iteration = 1; iteration <= 2; iteration++) {
      const result = await store.recordIterationResult({
        runId: lifetimeRun.id, iterationNumber: iteration, passed: true,
        evidence: { testExitCode: 0, reviewerAccepted: true }
      });
      assert.equal(result.accepted, true);
    }
    const lifetimeCapped = await pool.query(
      "SELECT status,session_number,session_iteration_count,iteration_count,max_iterations,blocked_reason FROM axiom_cloud.runs WHERE id=$1",
      [lifetimeRun.id]
    );
    assert.deepEqual(lifetimeCapped.rows[0], {
      status: "paused", session_number: 1, session_iteration_count: 2,
      iteration_count: 2, max_iterations: 2, blocked_reason: "lifetime_iteration_limit"
    });
    assert.equal(await store.continueRun(lifetimeRun.id, base.ownerId), false);
    // Ordinary resume must not bypass the lifetime ceiling either.
    assert.equal(await store.resumeRun(lifetimeRun.id, base.ownerId), false);
    assert.equal(await store.heartbeat(lifetimeJob.id, lifetimeJob.lease_token, 60), false);
    const lifetimeFenced = await pool.query(
      "SELECT status,lease_token FROM axiom_cloud.jobs WHERE id=$1",
      [lifetimeJob.id]
    );
    assert.equal(lifetimeFenced.rows[0].status, "blocked");
    assert.equal(lifetimeFenced.rows[0].lease_token, null);

    const breakerRun = await store.createRun({ ...base, idempotencyKey: "failure-breaker-" + crypto.randomUUID() });
    const activeJob = await store.claimNextJob("safety-breaker-worker", 60);
    assert.ok(activeJob);
    assert.equal(activeJob.run_id, breakerRun.id);
    for (let iteration = 1; iteration <= 3; iteration++) {
      const result = await store.recordIterationResult({
        runId: breakerRun.id, iterationNumber: iteration, passed: false,
        failureFingerprint: "tests:unit:assertion-failed:stable-hash",
        evidence: { testExitCode: 1, failedTestIds: ["unit/example.test.js::rejects-invalid-input"] }
      });
      assert.equal(result.consecutiveFailureCount, iteration);
    }
    const blocked = await pool.query(
      "SELECT status,consecutive_failure_count,last_failure_fingerprint,blocked_reason FROM axiom_cloud.runs WHERE id=$1",
      [breakerRun.id]
    );
    assert.deepEqual(blocked.rows[0], {
      status: "blocked", consecutive_failure_count: 3,
      last_failure_fingerprint: "tests:unit:assertion-failed:stable-hash",
      blocked_reason: "repeated_failure_breaker"
    });
    const queued = await pool.query(
      "SELECT status FROM axiom_cloud.jobs WHERE run_id=$1",
      [breakerRun.id]
    );
    assert.equal(queued.rows[0].status, "blocked");
    assert.equal(await store.heartbeat(activeJob.id, activeJob.lease_token, 60), false);
    const fenced = await pool.query(
      "SELECT status,lease_token FROM axiom_cloud.jobs WHERE id=$1",
      [activeJob.id]
    );
    assert.equal(fenced.rows[0].status, "blocked");
    assert.equal(fenced.rows[0].lease_token, null);
    const attempt = await pool.query(
      "SELECT status FROM axiom_cloud.job_attempts WHERE lease_token=$1",
      [activeJob.lease_token]
    );
    assert.equal(attempt.rows[0].status, "cancelled");
    const rejectedContinue = await store.continueRun(breakerRun.id, base.ownerId);
    assert.equal(rejectedContinue, false);
  } finally {
    await pool.end();
  }
});
