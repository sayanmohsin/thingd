import assert from "node:assert/strict";
import test from "node:test";
import { subscribeHttpEvents } from "../dist/event-subscription.js";

test("rejects out-of-order subscription events", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  globalThis.fetch = async () => new Response('event: event\ndata: {"stream":"orders","sequence":2}\n\n', {
    headers: { "content-type": "text/event-stream" },
  });
  const iterator = subscribeHttpEvents("https://example.test/v1", "orders", { fromSequence: 2 });
  await assert.rejects(iterator.next(), /invalid sequence/);
});
