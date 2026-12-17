"use strict";

const { spawn } = require("node:child_process");

const MAX_FRAME_BYTES = 1024 * 1024;
const MAX_PENDING = 64;

function createCloudCoordinatorClient(options = {}) {
  const mode = options.mode || process.env.AXIOM_CLOUD_MODE;
  if (mode !== "api" && mode !== "worker") throw new Error("Cloud coordinator mode must be api or worker.");
  const executable = options.executable || process.env.AXIOM_CLOUD_COORDINATOR_BIN || "axiom-cloud-coordinator";
  const databaseUrl = options.databaseUrl || process.env.AXIOM_CLOUD_DATABASE_URL;
  const signingKey = options.signingKey || process.env.AXIOM_RUNTIME_SIGNING_KEY_HEX;
  const keyId = options.keyId || process.env.AXIOM_RUNTIME_KEY_ID;
  const workerId = options.workerId || process.env.AXIOM_WORKER_ID;
  if (typeof databaseUrl !== "string" || !databaseUrl.trim()) throw new Error("AXIOM_CLOUD_DATABASE_URL is required.");
  if (typeof signingKey !== "string" || !/^(?:[a-fA-F0-9]{2}){32,}$/.test(signingKey)) {
    throw new Error("AXIOM_RUNTIME_SIGNING_KEY_HEX must contain at least 32 bytes of hexadecimal key material.");
  }
  if (typeof keyId !== "string" || !keyId.trim() || Buffer.byteLength(keyId) > 128) {
    throw new Error("AXIOM_RUNTIME_KEY_ID is required and must be at most 128 bytes.");
  }
  if (mode === "worker" && (typeof workerId !== "string" || !workerId.trim() || Buffer.byteLength(workerId) > 128)) {
    throw new Error("AXIOM_WORKER_ID is required for worker mode.");
  }

  let child = null;
  let nextId = 1;
  let buffer = Buffer.alloc(0);
  let closed = false;
  const pending = new Map();

  function failAll(error) {
    for (const entry of pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(error);
    }
    pending.clear();
  }

  function handleLine(line) {
    let response;
    try { response = JSON.parse(line.toString("utf8")); }
    catch {
      failAll(new Error("Cloud coordinator returned an invalid protocol frame."));
      return;
    }
    if (!response || response.jsonrpc !== "2.0" || !Number.isSafeInteger(response.id)) {
      failAll(new Error("Cloud coordinator returned an invalid protocol response."));
      return;
    }
    const entry = pending.get(response.id);
    if (!entry) return;
    pending.delete(response.id);
    clearTimeout(entry.timer);
    if (response.error) {
      const error = new Error(typeof response.error.message === "string" ? response.error.message : "Cloud coordinator request failed.");
      error.code = response.error.code;
      entry.reject(error);
    } else {
      entry.resolve(response.result);
    }
  }

  function onStdout(chunk) {
    buffer = buffer.length ? Buffer.concat([buffer, chunk]) : chunk;
    if (buffer.length > MAX_FRAME_BYTES && !buffer.includes(10)) {
      failAll(new Error("Cloud coordinator response exceeded the 1 MiB frame limit."));
      child?.kill("SIGTERM");
      return;
    }
    let newline;
    while ((newline = buffer.indexOf(10)) >= 0) {
      if (newline > MAX_FRAME_BYTES) {
        failAll(new Error("Cloud coordinator response exceeded the 1 MiB frame limit."));
        child?.kill("SIGTERM");
        return;
      }
      handleLine(buffer.subarray(0, newline));
      buffer = buffer.subarray(newline + 1);
    }
    if (buffer.length > MAX_FRAME_BYTES) {
      failAll(new Error("Cloud coordinator response exceeded the 1 MiB frame limit."));
      child?.kill("SIGTERM");
    }
  }

  function start() {
    if (child) return Promise.resolve();
    if (closed) return Promise.reject(new Error("Cloud coordinator client is closed."));
    const env = {
      PATH: process.env.PATH || "",
      HOME: process.env.HOME || "",
      USERPROFILE: process.env.USERPROFILE || "",
      SYSTEMROOT: process.env.SYSTEMROOT || "",
      TEMP: process.env.TEMP || "",
      TMP: process.env.TMP || "",
      AXIOM_CLOUD_MODE: mode,
      AXIOM_CLOUD_DATABASE_URL: databaseUrl,
      AXIOM_RUNTIME_SIGNING_KEY_HEX: signingKey,
      AXIOM_RUNTIME_KEY_ID: keyId,
    };
    if (mode === "worker") env.AXIOM_WORKER_ID = workerId;
    child = spawn(executable, ["serve", "--stdio"], {
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
      env,
    });
    child.stdout.on("data", onStdout);
    child.stderr.on("data", () => {
      // Never forward child diagnostics: database URLs and provider metadata are sensitive.
    });
    child.once("error", error => {
      failAll(new Error("Could not start the Axiom cloud coordinator: " + error.message));
    });
    child.once("exit", (code, signal) => {
      child = null;
      failAll(new Error("Axiom cloud coordinator exited (" + String(code) + "/" + String(signal) + ")."));
    });
    return call("runtime.health", {}).then(result => {
      if (result?.status !== "ready" || result?.mode !== mode) throw new Error("Cloud coordinator health handshake failed.");
    });
  }

  function call(method, params = {}) {
    if (!child || closed) return Promise.reject(new Error("Cloud coordinator is not running."));
    if (pending.size >= MAX_PENDING) return Promise.reject(new Error("Cloud coordinator request capacity reached."));
    const id = nextId++;
    const payload = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n", "utf8");
    if (payload.length > MAX_FRAME_BYTES) return Promise.reject(new Error("Cloud coordinator request exceeds the 1 MiB frame limit."));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error("Cloud coordinator request timed out."));
      }, options.requestTimeoutMs || 15000);
      timer.unref?.();
      pending.set(id, { resolve, reject, timer });
      child.stdin.write(payload, error => {
        if (!error) return;
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        clearTimeout(entry.timer);
        entry.reject(new Error("Could not send request to the cloud coordinator."));
      });
    });
  }

  async function close() {
    if (closed) return;
    closed = true;
    const processHandle = child;
    child = null;
    failAll(new Error("Cloud coordinator client closed."));
    if (!processHandle) return;
    processHandle.stdin.end();
    const timer = setTimeout(() => processHandle.kill("SIGTERM"), 2000);
    timer.unref?.();
  }

  return { mode, start, call, close };
}

module.exports = { createCloudCoordinatorClient, MAX_FRAME_BYTES, MAX_PENDING };
