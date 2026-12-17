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
  assert.match(sql[4], /status='active'/);
  assert.match(sql[5], /run\.resumed/);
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
