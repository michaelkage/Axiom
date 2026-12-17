"use strict";

const path = require("node:path");
const { createNeonExecutionStore, createNeonPoolFromEnvironment } = require("./neon-store.cjs");
const { createCloudWorker } = require("./cloud-worker.cjs");

async function main() {
  const handlerPath = process.env.AXIOM_JOB_HANDLER_MODULE;
  if (!handlerPath) throw new Error("AXIOM_JOB_HANDLER_MODULE must point to a server-side job handler module.");
  const resolvedHandlerPath = path.resolve(handlerPath);
  const loaded = require(resolvedHandlerPath);
  const handleJob = typeof loaded === "function" ? loaded : loaded.handleJob;
  if (typeof handleJob !== "function") throw new TypeError("AXIOM_JOB_HANDLER_MODULE must export a function or { handleJob }.");

  const pool = createNeonPoolFromEnvironment();
  await pool.query("SELECT 1");
  const schema = await pool.query("SELECT to_regclass('axiom_cloud.jobs') AS jobs_table");
  if (!schema.rows[0]?.jobs_table) {
    await pool.end();
    throw new Error("Axiom cloud execution schema is missing. Apply cloud/migrations/0001_execution_ledger.sql before starting workers.");
  }
  const store = createNeonExecutionStore({ pool, ownsPool: true });
  const worker = createCloudWorker({
    store,
    handleJob,
    workerId: process.env.AXIOM_CLOUD_WORKER_ID,
    leaseSeconds: process.env.AXIOM_CLOUD_LEASE_SECONDS,
    heartbeatMs: process.env.AXIOM_CLOUD_HEARTBEAT_MS,
    pollMs: process.env.AXIOM_CLOUD_POLL_MS,
    concurrency: process.env.AXIOM_CLOUD_CONCURRENCY,
    onEvent(event) {
      // Never log prompts, job input, provider responses or credentials here.
      process.stdout.write(JSON.stringify({ at: new Date().toISOString(), ...event }) + "\n");
    }
  });

  await worker.start();
  process.stdout.write(JSON.stringify({
    type: "cloud_worker.started",
    workerId: worker.workerId,
    concurrency: process.env.AXIOM_CLOUD_CONCURRENCY || 1
  }) + "\n");

  let shuttingDown = false;
  const shutdown = async signal => {
    if (shuttingDown) return;
    shuttingDown = true;
    process.stdout.write(JSON.stringify({ type: "cloud_worker.stopping", signal }) + "\n");
    try {
      await worker.stop({ abortActive: true });
    } finally {
      await store.close();
    }
  };
  process.once("SIGTERM", () => { void shutdown("SIGTERM").catch(error => { process.stderr.write(String(error?.stack || error) + "\n"); process.exitCode = 1; }); });
  process.once("SIGINT", () => { void shutdown("SIGINT").catch(error => { process.stderr.write(String(error?.stack || error) + "\n"); process.exitCode = 1; }); });
}

main().catch(error => {
  process.stderr.write("Axiom cloud worker failed to start: " + String(error?.stack || error) + "\n");
  process.exitCode = 1;
});
