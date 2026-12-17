"use strict";

const { createCloudApi } = require("./cloud-api.cjs");

async function main() {
  const api = createCloudApi();
  const address = await api.start();
  process.stdout.write("Axiom Cloud API listening on " + address.address + ":" + address.port + "\n");
  let stopping = false;
  const stop = async () => {
    if (stopping) return;
    stopping = true;
    await api.stop();
  };
  process.once("SIGINT", () => { void stop(); });
  process.once("SIGTERM", () => { void stop(); });
}

main().catch(() => {
  process.stderr.write("Axiom Cloud API failed to start. Check service configuration and coordinator health.\n");
  process.exitCode = 1;
});
