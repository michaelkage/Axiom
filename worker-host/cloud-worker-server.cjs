"use strict";

const { createCloudWorker } = require("./cloud-worker.cjs");

async function main() {
  const worker = createCloudWorker();
  const started = await worker.start();
  process.stderr.write("Axiom cloud worker started as " + started.workerId + ".\n");
  let stopping = false;
  const stop = async () => {
    if (stopping) return;
    stopping = true;
    await worker.stop();
  };
  process.once("SIGINT", () => { void stop(); });
  process.once("SIGTERM", () => { void stop(); });
}

main().catch(() => {
  process.stderr.write("Axiom cloud worker failed to start. Check durable disk, OmniRoute and coordinator configuration.\n");
  process.exitCode = 1;
});
