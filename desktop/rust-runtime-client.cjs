"use strict";

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const { StringDecoder } = require("node:string_decoder");
const { randomUUID } = require("node:crypto");

const MAX_FRAME_BYTES = 1024 * 1024;
const MAX_PENDING_REQUESTS = 64;
const DEFAULT_TIMEOUT_MS = 10_000;

function createRustRuntimeClient({
  app,
  secureStore,
  spawnImpl = spawn,
  fsImpl = fs,
  onDiagnostic = () => {},
  timeoutMs = DEFAULT_TIMEOUT_MS
}) {
  if (!app || !secureStore) throw new TypeError("Electron app and secure credential storage are required.");
  let child = null;
  let stdoutBuffer = "";
  let stdoutDecoder = new StringDecoder("utf8");
  let nextId = 0;
  let stopping = false;
  const pending = new Map();
  let ready = false;

  function executablePath() {
    const name = process.platform === "win32" ? "axiom-runtime.exe" : "axiom-runtime";
    const candidates = app.isPackaged
      ? [path.join(process.resourcesPath, "axiom-runtime", name)]
      : [path.join(__dirname, "..", "runtime-rs", "target", "release", name)];
    return candidates.find(candidate => fsImpl.existsSync(candidate)) || candidates[0];
  }

  function settleAll(error) {
    for (const entry of pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(error);
    }
    pending.clear();
  }

  function failProcess(error) {
    ready = false;
    settleAll(error instanceof Error ? error : new Error(String(error)));
    child = null;
  }

  function handleFrame(line) {
    if (!line.trim()) return;
    let message;
    try { message = JSON.parse(line); }
    catch {
      onDiagnostic("Rust runtime emitted a non-JSON stdout frame; protocol stream is no longer trusted.");
      failProcess(new Error("Rust runtime protocol response was invalid."));
      if (child && child.exitCode === null) child.kill();
      return;
    }
    if (!message || !Object.hasOwn(message, "id")) return;
    const entry = pending.get(String(message.id));
    if (!entry) {
      onDiagnostic("Rust runtime returned an unknown or expired request ID.");
      return;
    }
    pending.delete(String(message.id));
    clearTimeout(entry.timer);
    if (message.error) {
      const error = new Error(typeof message.error.message === "string" ? message.error.message : "Rust runtime request failed.");
      error.code = message.error.code;
      entry.reject(error);
    } else {
      entry.resolve(message.result);
    }
  }

  function consumeStdout(chunk) {
    stdoutBuffer += stdoutDecoder.write(chunk);
    if (Buffer.byteLength(stdoutBuffer, "utf8") > MAX_FRAME_BYTES && !stdoutBuffer.includes("\n")) {
      onDiagnostic("Rust runtime response exceeded the 1 MiB protocol frame limit.");
      failProcess(new Error("Rust runtime response exceeded the protocol frame limit."));
      if (child && child.exitCode === null) child.kill();
      return;
    }
    let newline;
    while ((newline = stdoutBuffer.indexOf("\n")) !== -1) {
      const frame = stdoutBuffer.slice(0, newline);
      stdoutBuffer = stdoutBuffer.slice(newline + 1);
      if (Buffer.byteLength(frame, "utf8") > MAX_FRAME_BYTES) {
        failProcess(new Error("Rust runtime response exceeded the protocol frame limit."));
        if (child && child.exitCode === null) child.kill();
        return;
      }
      handleFrame(frame);
    }
  }

  async function start() {
    if (ready && child && child.exitCode === null) return request("runtime.health", {});
    if (child && child.exitCode === null) throw new Error("Rust runtime startup is already in progress.");
    const executable = executablePath();
    if (!fsImpl.existsSync(executable)) {
      throw new Error("The Rust execution runtime is not installed in this build. Build runtime-rs with Cargo and package its release binary.");
    }

    const dataRoot = path.join(app.getPath("userData"), "execution-runtime");
    fsImpl.mkdirSync(dataRoot, { recursive: true, mode: 0o700 });
    let signingKey = secureStore.get("execution-runtime", "signing-key");
    if (!signingKey) {
      signingKey = require("node:crypto").randomBytes(32).toString("hex");
      secureStore.set("execution-runtime", "signing-key", signingKey);
    }
    if (typeof signingKey !== "string" || !/^[a-f0-9]{64,}$/i.test(signingKey) || signingKey.length % 2 !== 0) {
      throw new Error("The protected Rust runtime signing key is invalid.");
    }

    stopping = false;
    stdoutBuffer = "";
    const childEnvironment = {};
    for (const name of ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR", "HOME", "LANG", "LC_ALL"]) {
      if (typeof process.env[name] === "string") childEnvironment[name] = process.env[name];
    }
    childEnvironment.AXIOM_RUNTIME_DB_PATH = path.join(dataRoot, "jobs.sqlite3");
    childEnvironment.AXIOM_RUNTIME_SIGNING_KEY_HEX = signingKey;
    const processHandle = spawnImpl(executable, ["serve", "--stdio"], {
      cwd: dataRoot,
      windowsHide: true,
      shell: false,
      stdio: ["pipe", "pipe", "pipe"],
      env: childEnvironment
    });
    child = processHandle;
    processHandle.stdout.on("data", consumeStdout);
    processHandle.stderr.on("data", chunk => onDiagnostic(chunk.toString("utf8").trim().slice(0, 2000)));
    processHandle.on("error", error => {
      onDiagnostic("Rust runtime process error: " + error.message);
      failProcess(error);
    });
    processHandle.on("exit", (code, signal) => {
      const wasStopping = stopping;
      failProcess(new Error("Rust runtime exited (code=" + code + ", signal=" + (signal || "none") + ")."));
      if (!wasStopping) onDiagnostic("Rust runtime exited unexpectedly.");
    });

    try {
      const health = await request("runtime.health", {});
      if (!health || health.status !== "ready" || health.protocol !== "axiom-json-rpc" || health.protocol_version !== 1) {
        throw new Error("Rust runtime returned an incompatible health response.");
      }
      ready = true;
      return health;
    } catch (error) {
      await stop();
      throw error;
    }
  }

  function request(method, params) {
    if (!child || child.exitCode !== null || child.stdin.destroyed) return Promise.reject(new Error("Rust runtime is not running."));
    if (typeof method !== "string" || !/^(runtime\.health|job\.submit|job\.get)$/.test(method)) {
      return Promise.reject(new Error("Unsupported Rust runtime method."));
    }
    if (pending.size >= MAX_PENDING_REQUESTS) return Promise.reject(new Error("Rust runtime request queue is full."));
    const id = String(++nextId);
    const frame = JSON.stringify({ jsonrpc: "2.0", id, method, params: params || {} }) + "\n";
    if (Buffer.byteLength(frame, "utf8") > MAX_FRAME_BYTES) return Promise.reject(new Error("Rust runtime request exceeds the protocol frame limit."));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error("Rust runtime request timed out."));
      }, timeoutMs);
      pending.set(id, { resolve, reject, timer });
      child.stdin.write(frame, "utf8", error => {
        if (!error) return;
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        clearTimeout(entry.timer);
        reject(error);
      });
    });
  }

  async function stop() {
    stopping = true;
    ready = false;
    const processHandle = child;
    if (!processHandle) return;
    settleAll(new Error("Rust runtime is shutting down."));
    child = null;
    if (processHandle.exitCode !== null || processHandle.signalCode !== null) return;
    await new Promise(resolve => {
      let finished = false;
      const finish = () => { if (!finished) { finished = true; clearTimeout(timer); resolve(); } };
      const timer = setTimeout(() => {
        try { processHandle.kill("SIGKILL"); } catch {}
        finish();
      }, 3000);
      processHandle.once("exit", finish);
      try { processHandle.stdin.end(); } catch { try { processHandle.kill(); } catch {} }
    });
  }

  return Object.freeze({
    start,
    stop,
    health: () => request("runtime.health", {}),
    submit: contract => request("job.submit", { contract }),
    get: jobId => request("job.get", { job_id: jobId }),
    isReady: () => ready && !!child && child.exitCode === null
  });
}

module.exports = { createRustRuntimeClient, MAX_FRAME_BYTES, MAX_PENDING_REQUESTS };
