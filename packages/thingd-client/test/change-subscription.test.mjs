import assert from "node:assert/strict";
import test from "node:test";
import { ChangeFeedResetError, ThingdClient } from "../dist/index.js";

test("change feed reconnects with the delivered cursor and reports expiration", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  const cursor = { generation: "12345678-1234-1234-1234-123456789abc", position: 4 };
  let calls = 0;
  globalThis.fetch = async (url, options) => {
    calls++;
    assert.match(String(url), /changes\/subscribe\?collection=items/);
    assert.equal(options.headers.authorization, "Bearer secret");
    if (calls === 1) {
      return new Response("event: checkpoint\ndata: " + JSON.stringify(cursor) + "\n\n", {
        headers: { "content-type": "text/event-stream" },
      });
    }
    assert.equal(options.headers["last-event-id"], cursor.generation + ":4");
    return new Response("", { status: 409 });
  };
  const feed = new ThingdClient({ url: "https://example.test", authToken: "secret" })
    .changes.subscribe({ collection: "items" });
  assert.deepEqual((await feed.next()).value, { type: "checkpoint", cursor });
  await assert.rejects(feed.next(), ChangeFeedResetError);
});

test("large snapshot pages and transactions are delivered only after reassembly", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  const object = { key: { collection: "items", id: "one" }, body: "🦀".repeat(5_000_000) };
  const cursor = { generation: "12345678-1234-1234-1234-123456789abc", position: 1 };
  const group = { cursor, changes: [{ type: "objectUpsert", object }] };
  const fragments = (kind, value) => {
    const data = JSON.stringify(value);
    const parts = [];
    for (let start = 0; start < data.length;) {
      let end = Math.min(start + 500_000, data.length);
      if (end < data.length && /[\uD800-\uDBFF]/.test(data[end - 1])) end--;
      parts.push(data.slice(start, end));
      start = end;
    }
    return parts.map((part, index) => "event: fragment\ndata: " + JSON.stringify({
      kind, part, last: index === parts.length - 1,
    }) + "\n\n").join("");
  };
  globalThis.fetch = async () => new Response(
    fragments("snapshot", [object]) + fragments("changes", group),
    { headers: { "content-type": "text/event-stream" } },
  );
  const feed = new ThingdClient({ url: "https://example.test" }).changes.subscribe({ collection: "items" });
  assert.deepEqual((await feed.next()).value, { type: "snapshot", objects: [object] });
  assert.deepEqual((await feed.next()).value, { type: "changes", group });
  await feed.return();
});
