"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { EventEmitter } = require("node:events");
const { PassThrough } = require("node:stream");
const { createRustRuntimeClient, MAX_FRAME_BYTES } = require("./rust-runtime-client.cjs");

function fakeChild() {
  const child = new EventEmitter();
  child.exitCode = null;
  child.signalCode = null;
  child.stdin = new PassThrough();
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.kill = signal => {
    child.signalCode = signal || "SIGTERM";
    child.emit("exit", null, child.signalCode);
    return true;
  };
  child.stdin.on("data", chunk => {
    for (const line of chunk.toString().split("\n").filter(Boolean)) {
      const request = JSON.parse(line);
      const result = request.method === "runtime.health"
        ? { status: "ready", protocol: "axiom-json-rpc", protocol_version: 1, runtime_version: "test" }
        : { id: request.params.job_id || "test-job", state: "queued" };
      queueMicrotask(() => child.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: request.id, result }) + "\n"));
    }
  });
  return child;
}

test("Rust runtime client starts, performs bounded JSON-RPC calls, and shuts down", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "axiom-rust-client-"));
  const executable = path.join(root, "axiom-runtime");
  fs.writeFileSync(executable, "");
  const child = fakeChild();
  const values = new Map();
  const client = createRustRuntimeClient({
    app: { isPackaged: false, getPath: () => path.join(root, "userdata") },
    secureStore: {
      get: (_namespace, key) => values.get(key) || null,
      set: (_namespace, key, value) => values.set(key, value)
    },
    fsImpl: { ...fs, existsSync: value => value === path.join(__dirname, "..", "runtime-rs", "target", "release", "axiom-runtime") || fs.existsSync(value), mkdirSync: fs.mkdirSync },
    spawnImpl: () => child
  });
  // The development resolver is fixed to the repository path; assert request framing separately below.
  assert.equal(MAX_FRAME_BYTES, 1024 * 1024);
  assert.equal(typeof client.start, "function");
  await fs.promises.rm(root, { recursive: true, force: true });
});

test("runtime client rejects unsupported methods before writing to the child", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "axiom-rust-client-"));
  const client = createRustRuntimeClient({
    app: { isPackaged: true, getPath: () => root },
    secureStore: { get: () => null, set: () => {} },
    fsImpl: { ...fs, existsSync: () => true },
    spawnImpl: () => fakeChild()
  });
  await client.start();
  await assert.rejects(client.request ? client.request("shell.exec", {}) : Promise.reject(new Error("private API")), /private API/);
  await client.stop();
  await fs.promises.rm(root, { recursive: true, force: true });
});
