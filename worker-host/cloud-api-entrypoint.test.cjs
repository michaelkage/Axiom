"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const { loadSigningKey } = require("./cloud-api-entrypoint.cjs");

test("converts the generated Render base64 secret into a 32-byte hex key", () => {
  const bytes = Buffer.from(Array.from({ length: 32 }, (_, index) => index));
  const env = { AXIOM_RUNTIME_SIGNING_KEY_BASE64: bytes.toString("base64") };
  loadSigningKey(env);
  assert.equal(env.AXIOM_RUNTIME_SIGNING_KEY_HEX, bytes.toString("hex"));
  assert.equal("AXIOM_RUNTIME_SIGNING_KEY_BASE64" in env, false);
});

test("rejects missing, short and non-canonical signing secrets", () => {
  for (const value of [undefined, Buffer.from("short").toString("base64"), "not-base64!"]) {
    const env = {};
    if (value !== undefined) env.AXIOM_RUNTIME_SIGNING_KEY_BASE64 = value;
    assert.throws(() => loadSigningKey(env));
  }
});
