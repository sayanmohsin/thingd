import assert from "node:assert/strict";
import test from "node:test";
import { ThingdClient } from "../dist/client.js";

test("subscribes with authorization and parses split event frames", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  const encoder = new TextEncoder();
  globalThis.fetch = async (url, options) => {
    assert.match(String(url), /events\/subscribe\?stream=orders&fromSequence=5/);
    assert.equal(options.headers.authorization, "Bearer secret");
    return new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(encoder.encode(': heartbeat\n\nevent: event\ndata: {"stream":"orders",'));
        controller.enqueue(encoder.encode('"sequence":6,"type":"created"}\n\n'));
        controller.close();
      },
    }), { headers: { "content-type": "text/event-stream" } });
  };
  const events = [];
  for await (const event of new ThingdClient({ url: "https://example.test", authToken: "secret" }).events.subscribe("orders", { fromSequence: 5 })) events.push(event);
  assert.equal(events.length, 1);
  assert.equal(events[0].sequence, 6);
});
