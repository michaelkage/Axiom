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
    child.exitCode = 0;
    child.emit("exit", 0, child.signalCode);
    return true;
  };
  child.stdin.on("finish", () => { child.exitCode = 0; child.emit("exit", 0, null); });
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

test("Rust runtime client performs health, submit, get and graceful shutdown", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "axiom-rust-client-"));
  const resourceRoot = path.join(root, "resources");
  fs.mkdirSync(path.join(resourceRoot, "axiom-runtime"), { recursive: true });
  fs.writeFileSync(path.join(resourceRoot, "axiom-runtime", "axiom-runtime"), "");
  const child = fakeChild();
  const values = new Map();
  const client = createRustRuntimeClient({
    app: { isPackaged: true, getPath: () => path.join(root, "userdata") },
    secureStore: {
      get: (_namespace, key) => values.get(key) || null,
      set: (_namespace, key, value) => values.set(key, value)
    },
    fsImpl: fs,
    spawnImpl: () => child
  });
  // The packaged executable is resolved from Electron's resources directory.
  Object.defineProperty(process, "__axiomTestResources", { value: resourceRoot, configurable: true });
  const originalResourcesPath = process.resourcesPath;
  try {
    Object.defineProperty(process, "resourcesPath", { value: resourceRoot, configurable: true });
    const health = await client.start();
    assert.equal(health.status, "ready");
    assert.equal(client.isReady(), true);
    const submitted = await client.submit({ objective: "test" });
    assert.equal(submitted.id, "test-job");
    const fetched = await client.get("test-job");
    assert.equal(fetched.id, "test-job");
    await client.stop();
    assert.equal(client.isReady(), false);
  } finally {
    if (originalResourcesPath === undefined) delete process.resourcesPath;
    else Object.defineProperty(process, "resourcesPath", { value: originalResourcesPath, configurable: true });
    delete process.__axiomTestResources;
    await fs.promises.rm(root, { recursive: true, force: true });
  }
});

test("runtime client exports the shared protocol frame bound", () => {
  assert.equal(MAX_FRAME_BYTES, 1024 * 1024);
});
