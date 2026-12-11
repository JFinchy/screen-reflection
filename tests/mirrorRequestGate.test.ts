import assert from "node:assert/strict";
import test from "node:test";
import { MirrorRequestGate } from "../src/mirrorRequestGate.ts";

test("a replacement rejects the previous request's completions and frames", () => {
  const gate = new MirrorRequestGate();
  assert.equal(gate.replace("request-a"), null);
  assert.equal(gate.replace("request-b"), "request-a");

  assert.equal(gate.current(), "request-b");
  assert.equal(gate.isCurrent("request-a"), false);
  assert.equal(gate.isCurrent("request-b"), true);
});

test("an old terminal event cannot clear a newer request", () => {
  const gate = new MirrorRequestGate();
  gate.replace("request-a");
  gate.replace("request-b");

  assert.equal(gate.clear("request-a"), false);
  assert.equal(gate.current(), "request-b");
  assert.equal(gate.clear("request-b"), true);
  assert.equal(gate.current(), null);
});

test("a null stopped event never matches an explicit request", () => {
  const gate = new MirrorRequestGate();
  gate.replace("newer-request");

  assert.equal(gate.matchesStopped(null), false);
  assert.equal(gate.matchesStopped("older-request"), false);
  assert.equal(gate.matchesStopped("newer-request"), true);
});

test("native fallback can retain the channel identity without reopening old sessions", () => {
  const gate = new MirrorRequestGate();
  gate.replace("shared-request");

  // Native fallback performs no replace: the existing channel and ACKs remain valid.
  assert.equal(gate.isCurrent("shared-request"), true);
  assert.equal(gate.isCurrent("older-explicit-request"), false);
});
