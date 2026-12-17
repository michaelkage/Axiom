"use strict";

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

    const first = await store.claimNextJob("integration-worker-a", 60);
    assert.ok(first);
    assert.equal(first.run_id, run.id);
    assert.equal(first.status, "leased");

    assert.equal(await store.pauseRun(run.id, input.ownerId), true);
    assert.equal(await store.claimNextJob("integration-worker-b", 60), null);
    assert.equal(await store.resumeRun(run.id, input.ownerId), true);
    assert.equal(await store.heartbeat(first.id, first.lease_token, 60), true);
    assert.equal(await store.finish(first.id, first.lease_token, "succeeded", { summary: "integration passed" }), true);
    assert.equal(await store.finish(first.id, first.lease_token, "succeeded", { summary: "stale retry" }), false);

    const stopRun = await store.createRun({ ...input, idempotencyKey: "integration-run-stop" });
    const stopJob = await store.claimNextJob("integration-worker-stop", 60);
    assert.ok(stopJob);
    assert.equal(stopJob.run_id, stopRun.id);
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
