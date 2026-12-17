"use strict";

const { spawn } = require("node:child_process");

function loadSigningKey(env = process.env) {
  const encoded = env.AXIOM_RUNTIME_SIGNING_KEY_BASE64;
  if (typeof encoded !== "string" || !encoded.trim()) {
    throw new Error("AXIOM_RUNTIME_SIGNING_KEY_BASE64 is required.");
  }
  const bytes = Buffer.from(encoded, "base64");
  if (bytes.length < 32 || bytes.toString("base64") !== encoded) {
    throw new Error("AXIOM_RUNTIME_SIGNING_KEY_BASE64 must be canonical base64 containing at least 32 bytes.");
  }
  delete env.AXIOM_RUNTIME_SIGNING_KEY_BASE64;
  env.AXIOM_RUNTIME_SIGNING_KEY_HEX = bytes.toString("hex");
}

function main() {
  loadSigningKey();
  const child = spawn(process.execPath, [require.resolve("./cloud-api-server.cjs")], {
    stdio: "inherit",
    env: process.env,
    windowsHide: true,
  });
  let stopping = false;
  const forward = signal => {
    if (stopping) return;
    stopping = true;
    if (child.exitCode === null && child.signalCode === null) child.kill(signal);
  };
  process.once("SIGINT", () => forward("SIGINT"));
  process.once("SIGTERM", () => forward("SIGTERM"));
  child.once("error", () => {
    process.stderr.write("Axiom cloud API process could not be started.\\n");
    process.exitCode = 1;
  });
  child.once("exit", (code, signal) => {
    process.exitCode = Number.isInteger(code) ? code : signal ? 1 : 0;
  });
}

if (require.main === module) {
  try {
    main();
  } catch (error) {
    process.stderr.write(String(error.message || error).slice(0, 300) + "\\n");
    process.exitCode = 1;
  }
}

module.exports = { loadSigningKey };
