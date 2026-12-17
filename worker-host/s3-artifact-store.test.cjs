"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const { createS3ArtifactStore, validateKey, sha256 } = require("./s3-artifact-store.cjs");

function response(status, headers = {}) {
  return {
    status,
    ok: status >= 200 && status < 300,
    headers: { get: name => headers[name.toLowerCase()] || null },
  };
}

test("S3 artifact uploads are signed, immutable and content-addressed", async () => {
  const calls = [];
  const store = createS3ArtifactStore({
    endpoint: "https://objects.example.invalid",
    bucket: "axiom-artifacts",
    region: "auto",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
    fetch: async (url, options) => {
      calls.push({ url: String(url), ...options });
      return response(200);
    },
  });
  const bytes = Buffer.from("sealed artifact");
  const result = await store.put("axiom/job-1/attempt-1/manifest.json", bytes, "application/json");
  assert.equal(result.digest, sha256(bytes));
  assert.equal(result.sizeBytes, bytes.length);
  assert.equal(result.uri, "s3://axiom-artifacts/axiom/job-1/attempt-1/manifest.json");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].method, "PUT");
  assert.equal(calls[0].headers["if-none-match"], "*");
  assert.equal(calls[0].headers["x-amz-meta-sha256"], sha256(bytes));
  assert.match(calls[0].headers.authorization, /^AWS4-HMAC-SHA256 Credential=test-access\//);
  assert.equal(calls[0].redirect, "error");
});

test("S3 artifact retries accept only an identical pre-existing object", async () => {
  const bytes = Buffer.from("same content");
  const calls = [];
  const store = createS3ArtifactStore({
    endpoint: "https://objects.example.invalid",
    bucket: "axiom-artifacts",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
    fetch: async (_url, options) => {
      calls.push(options.method);
      if (options.method === "PUT") return response(412);
      return response(200, {
        "x-amz-meta-sha256": sha256(bytes),
        "content-length": String(bytes.length),
      });
    },
  });
  const result = await store.put("axiom/job/attempt/patch.diff", bytes, "text/x-diff");
  assert.equal(result.digest, sha256(bytes));
  assert.deepEqual(calls, ["PUT", "HEAD"]);
});

test("S3 artifact retries reject a conflicting object", async () => {
  const bytes = Buffer.from("new content");
  const store = createS3ArtifactStore({
    endpoint: "https://objects.example.invalid",
    bucket: "axiom-artifacts",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
    fetch: async (_url, options) => options.method === "PUT"
      ? response(412)
      : response(200, { "x-amz-meta-sha256": "0".repeat(64), "content-length": String(bytes.length) }),
  });
  await assert.rejects(store.put("axiom/job/attempt/manifest.json", bytes), /conflicts/);
});


test("S3 artifact downloads verify bucket, size, metadata and content digest", async () => {
  const bytes = Buffer.from("verified artifact bytes");
  const digest = sha256(bytes);
  const calls = [];
  const store = createS3ArtifactStore({
    endpoint: "https://objects.example.invalid",
    bucket: "axiom-artifacts",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
    fetch: async (url, options) => {
      calls.push({ url: String(url), ...options });
      return {
        status: 200,
        ok: true,
        headers: { get: name => ({
          "content-length": String(bytes.length),
          "x-amz-meta-sha256": digest,
          "content-type": "application/json",
        })[name.toLowerCase()] || null },
        arrayBuffer: async () => bytes,
      };
    },
  });
  const result = await store.get("s3://axiom-artifacts/axiom/job/attempt/manifest.json", digest, 1024);
  assert.equal(result.digest, digest);
  assert.equal(result.sizeBytes, bytes.length);
  assert.equal(result.contentType, "application/json");
  assert.deepEqual(result.bytes, bytes);
  assert.equal(calls[0].method, "GET");
  assert.equal(calls[0].headers.host, undefined);
  await assert.rejects(store.get("s3://other-bucket/axiom/job/file", digest), /configured bucket/);
});

test("S3 artifact downloads reject digest tampering and oversized objects", async () => {
  const bytes = Buffer.from("tampered");
  const digest = sha256(Buffer.from("expected"));
  const store = createS3ArtifactStore({
    endpoint: "https://objects.example.invalid",
    bucket: "axiom-artifacts",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
    fetch: async () => ({
      status: 200,
      ok: true,
      headers: { get: name => name.toLowerCase() === "content-length" ? String(bytes.length) :
        name.toLowerCase() === "x-amz-meta-sha256" ? digest : null },
      arrayBuffer: async () => bytes,
    }),
  });
  await assert.rejects(store.get("s3://axiom-artifacts/axiom/job/file", digest), /integrity check/);
  await assert.rejects(store.get("s3://axiom-artifacts/axiom/job/file", digest, 2), /download limit/);
});

test("artifact storage rejects unsafe keys and insecure endpoints", () => {
  for (const key of ["../secret", "/absolute", "a//b", "a/./b", "a/../b", "a\\b"]) {
    assert.throws(() => validateKey(key));
  }
  assert.throws(() => createS3ArtifactStore({
    endpoint: "http://objects.example.invalid",
    bucket: "axiom-artifacts",
    accessKeyId: "test-access",
    secretAccessKey: "test-secret",
  }));
});
