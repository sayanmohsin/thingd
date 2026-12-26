import assert from "node:assert/strict";
import test from "node:test";
import { listenEvents, ThingD } from "../dist/index.js";
import { openMemoryThingD } from "../dist/memory/index.js";

test("listener follows a stream in sequence and resumes from a checkpoint", async () => {
  const db = await ThingD.open({ driver: "memory" });
  await db.events.append("orders", { type: "created", text: "first" });
  await db.events.append("orders", { type: "created", text: "second" });
  const stream = listenEvents(db.events, "orders", { batchSize: 1 });
  const first = await stream.next();
  const second = await stream.next();
  assert.equal(first.value.text, "first");
  assert.equal(second.value.text, "second");
  await stream.return();
  const resumed = listenEvents(db.events, "orders", { fromSequence: first.value.sequence });
  assert.equal((await resumed.next()).value.text, "second");
  await resumed.return();
  await db.close();
});

test("abort wakes an idle listener", async () => {
  const controller = new AbortController();
  const source = { list: async () => [] };
  const iterator = listenEvents(source, "orders", {
    pollIntervalMs: 60_000,
    signal: controller.signal,
  });
  const pending = iterator.next();
  setTimeout(() => controller.abort(), 10);
  assert.equal((await pending).done, true);
});

test("listener supports the browser memory store", async () => {
  const store = await openMemoryThingD();
  await store.appendEvent("orders", { type: "created" });
  const iterator = listenEvents(store, "orders");
  assert.equal((await iterator.next()).value.type, "created");
  await iterator.return();
});

test("listener observes events appended after an empty read", async () => {
  const db = await ThingD.open({ driver: "memory" });
  const iterator = listenEvents(db.events, "orders", { pollIntervalMs: 5 });
  const pending = iterator.next();
  await new Promise((resolve) => setTimeout(resolve, 15));
  await db.events.append("orders", { type: "created" });
  assert.equal((await pending).value.type, "created");
  await iterator.return();
  await db.close();
});

test("read errors and out-of-order events are surfaced", async () => {
  const failure = new Error("unavailable");
  const broken = listenEvents({ list: async () => { throw failure; } }, "orders");
  await assert.rejects(broken.next(), failure);
  const invalid = listenEvents({ list: async () => [{ sequence: 0 }] }, "orders");
  await assert.rejects(invalid.next(), /out-of-order sequence/);
});
