"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { createNeonExecutionStore } = require("./neon-store.cjs");

function fakePool(responses = []) {
  const calls = [];
  const next = () => responses.shift() || { rows: [], rowCount: 0 };
  const client = {
    async query(sql, params) { calls.push({ sql, params }); return next(); },
    release() { calls.push({ release: true }); }
  };
  return {
    calls,
    async query(sql, params) { calls.push({ sql, params }); return next(); },
    async connect() { return client; }
  };
}

test("creates run, initial planning job and event in one transaction", async () => {
  const pool = fakePool([
    { rows: [] },
    { rows: [] },
    { rows: [] },
    { rows: [{ id: "run-1", status: "active" }] },
    { rows: [] },
    { rows: [] }
  ]);
  const store = createNeonExecutionStore({ pool });
  const result = await store.createRun({
    ownerId: "owner", projectId: "project", repositoryUrl: "https://github.com/acme/repo.git",
    baseBranch: "main", objective: "Implement feature", idempotencyKey: "request-1"
  });
  assert.equal(result.id, "run-1");
  assert.equal(result.duplicate, false);
  assert.equal(pool.calls[0].sql, "BEGIN");
  assert.match(pool.calls[2].sql, /INSERT INTO axiom_cloud\.jobs/);
  assert.match(pool.calls[3].sql, /INSERT INTO axiom_cloud\.run_events/);
  assert.equal(pool.calls.at(-2).sql, "COMMIT");
  assert.deepEqual(pool.calls.at(-1), { release: true });
});

test("rolls back run creation when initial job insert fails", async () => {
  const pool = fakePool([
    { rows: [] },
    { rows: [] },
    { rows: [] },
    { rows: [{ id: "run-1" }] },
    Object.assign(new Error("insert failed"), { code: "XX000" })
  ]);
  const store = createNeonExecutionStore({ pool });
  await assert.rejects(() => store.createRun({
    ownerId: "owner", projectId: "project", repositoryUrl: "https://github.com/acme/repo.git",
    baseBranch: "main", objective: "Implement feature", idempotencyKey: "request-1"
  }), /insert failed/);
  assert.ok(pool.calls.some(call => call.sql === "ROLLBACK"));
  assert.ok(!pool.calls.some(call => call.sql === "COMMIT"));
});

test("returns null when no job is available and uses bounded lease arguments", async () => {
  const pool = fakePool([{ rows: [] }]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.claimNextJob("worker-a", 60), null);
  assert.deepEqual(pool.calls[0].params, ["worker-a", 60]);
});

test("uses fenced tokens for heartbeat and completion", async () => {
  const pool = fakePool([{ rows: [{ renewed: true }] }, { rows: [{ accepted: false }] }]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.heartbeat("job-1", "lease-old", 90), true);
  assert.equal(await store.finish("job-1", "lease-old", "succeeded", { summary: "done" }), false);
  assert.deepEqual(pool.calls[0].params, ["job-1", "lease-old", 90]);
  assert.equal(pool.calls[1].params[1], "lease-old");
});

test("validates bounded run inputs before issuing SQL", async () => {
  const pool = fakePool([]);
  const store = createNeonExecutionStore({ pool });
  await assert.rejects(() => store.createRun({
    ownerId: "owner", projectId: "project", repositoryUrl: "repo", baseBranch: "main",
    objective: "objective", idempotencyKey: "key", maxIterations: 501
  }), /maxIterations/);
  assert.equal(pool.calls.length, 0);
});

test("pause and resume are owner-scoped transactions with durable events", async () => {
  const pool = fakePool([
    { rows: [{ id: "run-1" }], rowCount: 1 }, { rows: [], rowCount: 1 },
    { rows: [{ id: "run-1" }], rowCount: 1 }, { rows: [], rowCount: 1 }
  ]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.pauseRun("run-1", "owner"), true);
  assert.equal(await store.resumeRun("run-1", "owner"), true);
  const sql = pool.calls.filter(call => call.sql).map(call => call.sql);
  assert.equal(sql.filter(statement => statement === "BEGIN").length, 2);
  assert.equal(sql.filter(statement => statement === "COMMIT").length, 2);
  assert.match(sql[1], /status='paused'/);
  assert.match(sql[2], /run\.paused/);
  assert.match(sql[5], /status='active'/);
  assert.match(sql[6], /run\.resumed/);
});

test("pause and resume reject wrong owners and terminal or stopped runs", async () => {
  const pool = fakePool([
    { rows: [], rowCount: 0 },
    { rows: [], rowCount: 0 }
  ]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.pauseRun("run-1", "intruder"), false);
  assert.equal(await store.resumeRun("run-1", "intruder"), false);
  assert.equal(pool.calls.filter(call => call.sql === "COMMIT").length, 2);
  assert.equal(pool.calls.filter(call => /INSERT INTO axiom_cloud\.run_events/.test(call.sql || "")).length, 0);
});

test("stop atomically cancels queued and leased work, fences leases and records event", async () => {
  const pool = fakePool([
    { rows: [{ id: "run-1" }], rowCount: 1 },
    { rows: [], rowCount: 2 },
    { rows: [], rowCount: 3 },
    { rows: [], rowCount: 1 }
  ]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.requestStop("run-1", "owner"), true);
  const sql = pool.calls.filter(call => call.sql).map(call => call.sql);
  assert.equal(sql[0], "BEGIN");
  assert.match(sql[1], /stop_requested=true,status='cancelled'/);
  assert.match(sql[2], /job_attempts a SET status='cancelled'/);
  assert.match(sql[3], /jobs SET status='cancelled'/);
  assert.match(sql[4], /run\.stop_requested/);
  assert.equal(sql[5], "COMMIT");
});

test("stop is owner-scoped and does not emit an event when ownership check fails", async () => {
  const pool = fakePool([{ rows: [], rowCount: 0 }]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.requestStop("run-1", "intruder"), false);
  assert.equal(pool.calls.filter(call => /INSERT INTO axiom_cloud\.run_events/.test(call.sql || "")).length, 0);
  assert.ok(pool.calls.some(call => call.sql === "COMMIT"));
});

test("third identical verification failure blocks the run and fences queued and active work", async () => {
  const run = { id: "run-1", status: "active", stop_requested: false, session_number: 1, session_iteration_count: 0, session_iteration_limit: 15, consecutive_failure_count: 0, last_failure_fingerprint: null, blocked_reason: null };
  const responses = [];
  for (let i = 1; i <= 3; i++) {
    responses.push({ rows: [] }); // BEGIN
    responses.push({ rows: [{ ...run, session_iteration_count: i - 1, consecutive_failure_count: i - 1, last_failure_fingerprint: i === 1 ? null : "test:unit:failure-a" }] });
    responses.push({ rows: [] }); // existing result lookup
    responses.push({ rows: [{ id: "iteration-" + i }], rowCount: 1 });
    responses.push({ rows: [], rowCount: 1 }); // run counter update
    responses.push({ rows: [], rowCount: 1 }); // event
    if (i === 3) {
      responses.push({ rows: [], rowCount: 1 }); // cancel active attempts
      responses.push({ rows: [], rowCount: 2 }); // fence active and queued jobs
    }
  }
  const pool = fakePool(responses);
  const store = createNeonExecutionStore({ pool });
  assert.equal((await store.recordIterationResult({ runId: "run-1", iterationNumber: 1, passed: false, failureFingerprint: "test:unit:failure-a", evidence: { testExitCode: 1 } })).consecutiveFailureCount, 1);
  assert.equal((await store.recordIterationResult({ runId: "run-1", iterationNumber: 2, passed: false, failureFingerprint: "test:unit:failure-a", evidence: { testExitCode: 1 } })).consecutiveFailureCount, 2);
  const third = await store.recordIterationResult({ runId: "run-1", iterationNumber: 3, passed: false, failureFingerprint: "test:unit:failure-a", evidence: { testExitCode: 1 } });
  assert.equal(third.failureBreaker, true);
  assert.equal(third.status, "blocked");
  assert.equal(third.blockedReason, "repeated_failure_breaker");
  assert.ok(pool.calls.some(call => /job_attempts a SET status='cancelled'/.test(call.sql || "")));
  assert.ok(pool.calls.some(call => /jobs SET status='blocked'.*status IN \('queued','leased','running','reviewing'\)/.test(call.sql || "")));
});

test("passing verification resets the identical-failure streak", async () => {
  const pool = fakePool([
    { rows: [] }, // BEGIN
    { rows: [{ id: "run-1", status: "active", stop_requested: false, session_number: 1, session_iteration_count: 2, session_iteration_limit: 15, consecutive_failure_count: 2, last_failure_fingerprint: "failure-x" }] },
    { rows: [] }, // existing result lookup
    { rows: [{ id: "iteration-3" }], rowCount: 1 },
    { rows: [], rowCount: 1 },
    { rows: [], rowCount: 1 }
  ]);
  const store = createNeonExecutionStore({ pool });
  const result = await store.recordIterationResult({ runId: "run-1", iterationNumber: 3, passed: true, evidence: { testExitCode: 0 } });
  assert.equal(result.consecutiveFailureCount, 0);
  assert.equal(result.status, "active");
  assert.equal(pool.calls[4].params[3], 0);
  assert.equal(pool.calls[4].params[4], null);
});

test("iteration result replay is idempotent even after the run pauses", async () => {
  const pool = fakePool([
    { rows: [] }, // BEGIN
    { rows: [{ id: "run-1", status: "paused", stop_requested: false, session_number: 1 }] },
    { rows: [{ id: "result-1", outcome: "passed" }] }
  ]);
  const store = createNeonExecutionStore({ pool });
  const result = await store.recordIterationResult({ runId: "run-1", iterationNumber: 15, passed: true, evidence: { testExitCode: 0 } });
  assert.equal(result.duplicate, true);
  assert.equal(result.status, "paused");
});

test("Continue starts a fresh 15-iteration session without resetting lifetime totals", async () => {
  const pool = fakePool([
    { rows: [] }, // BEGIN
    { rows: [{ id: "run-1", session_number: 2 }], rowCount: 1 },
    { rows: [], rowCount: 1 }
  ]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.continueRun("run-1", "owner"), true);
  assert.match(pool.calls[1].sql, /session_number=session_number\+1,session_iteration_count=0/);
  assert.match(pool.calls[1].sql, /blocked_reason='session_iteration_limit'/);
  assert.match(pool.calls[2].sql, /run\.continued/);
});

test("ordinary resume cannot bypass session or lifetime iteration limits", async () => {
  const pool = fakePool([{ rows: [], rowCount: 0 }]);
  const store = createNeonExecutionStore({ pool });
  assert.equal(await store.resumeRun("run-1", "owner"), false);
  assert.match(pool.calls[1].sql, /blocked_reason IS NULL/);
  assert.doesNotMatch(pool.calls[1].sql, /IS DISTINCT FROM/);
});


test("lifetime iteration ceiling pauses permanently across Continue sessions and fences work", async () => {
  const pool = fakePool([
    { rows: [] }, // BEGIN
    { rows: [{ id: "run-1", status: "active", stop_requested: false, max_iterations: 2, iteration_count: 1, session_number: 2, session_iteration_count: 0, session_iteration_limit: 15, consecutive_failure_count: 0, last_failure_fingerprint: null, blocked_reason: null }] },
    { rows: [] }, // existing result lookup
    { rows: [{ id: "iteration-1" }], rowCount: 1 },
    { rows: [], rowCount: 1 }, // counters
    { rows: [], rowCount: 1 }, // event
    { rows: [], rowCount: 1 }, // cancel active attempts
    { rows: [], rowCount: 2 }, // block queued and active jobs
    { rows: [] }, // BEGIN for Continue
    { rows: [], rowCount: 0 } // lifetime limit is not Continue-eligible
  ]);
  const store = createNeonExecutionStore({ pool });
  const result = await store.recordIterationResult({
    runId: "run-1", iterationNumber: 1, passed: true, evidence: { testExitCode: 0 }
  });
  assert.equal(result.accepted, true);
  assert.equal(result.status, "paused");
  assert.equal(result.blockedReason, "lifetime_iteration_limit");
  assert.equal(result.lifetimeIterationCount, 2);
  assert.equal(result.lifetimeLimitReached, true);
  assert.match(pool.calls[5].params[2], /run\.lifetime_limit_reached/);
  assert.match(pool.calls[6].sql, /job_attempts a SET status='cancelled'/);
  assert.deepEqual(pool.calls[6].params, ["run-1", "lifetime_iteration_limit", "Run paused after reaching its configured lifetime iteration limit"]);
  assert.match(pool.calls[7].sql, /jobs SET status='blocked'/);
  assert.equal(await store.continueRun("run-1", "owner"), false);
  assert.match(pool.calls[9].sql, /blocked_reason='session_iteration_limit'/);
});
