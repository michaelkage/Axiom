"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const { createOmniRouteModelProxy, ALLOWED_PATHS, MAX_REQUEST_BYTES } = require("./cloud-model-proxy.cjs");

test("model proxy rejects insecure, credentialed and non-v1 upstream URLs", () => {
  assert.throws(() => createOmniRouteModelProxy({ baseUrl: "http://models.example/v1", apiKey: "x".repeat(32), model: "test-model", tokenBudget: 120_000 }));
  assert.throws(() => createOmniRouteModelProxy({ baseUrl: "https://user:pass@models.example/v1", apiKey: "x".repeat(32), model: "test-model", tokenBudget: 120_000 }));
  assert.throws(() => createOmniRouteModelProxy({ baseUrl: "https://models.example/v2", apiKey: "x".repeat(32), model: "test-model", tokenBudget: 120_000 }));
  assert.throws(() => createOmniRouteModelProxy({ baseUrl: "https://models.example:8443/v1", apiKey: "x".repeat(32), model: "test-model", tokenBudget: 120_000 }));
});

test("model proxy refuses requests after the durable token budget is exhausted", async t => {
  let reserved = 0;
  const proxy = createOmniRouteModelProxy({
    baseUrl: "https://models.example/v1",
    apiKey: "upstream-secret-key-value",
    model: "test-model",
    tokenBudget: 120_000,
    reserveTokens: async requested => { reserved += requested; return 0; },
  });
  const config = await proxy.start();
  t.after(() => proxy.stop());
  const response = await fetch(config.baseUrl + "/chat/completions", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer " + config.apiKey },
    body: JSON.stringify({ model: "test-model", messages: [{ role: "user", content: "hello" }] }),
  });
  assert.equal(response.status, 429);
  assert.equal(reserved, 8_192);
});

test("loopback model proxy requires its per-attempt bearer token and restricts routes", async t => {
  const proxy = createOmniRouteModelProxy({
    baseUrl: "https://models.example/v1",
    apiKey: "upstream-secret-key-value",
    model: "test-model",
    tokenBudget: 120_000,
  });
  const config = await proxy.start();
  t.after(() => proxy.stop());

  const unauthorized = await fetch(config.baseUrl + "/chat/completions", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer wrong-token" },
    body: "{}",
  });
  assert.equal(unauthorized.status, 401);

  const deniedPath = await fetch(config.baseUrl + "/admin/keys");
  assert.equal(deniedPath.status, 404);

  const deniedMethod = await fetch(config.baseUrl + "/models", { method: "POST" });
  assert.equal(deniedMethod.status, 405);

  assert.ok(ALLOWED_PATHS.has("/v1/chat/completions"));
  assert.equal(MAX_REQUEST_BYTES, 2 * 1024 * 1024);
  assert.match(config.baseUrl, /^http:\/\/127\.0\.0\.1:\d+\/v1$/);
  assert.ok(config.apiKey.length >= 40);
});
