import assert from "node:assert/strict";
import test from "node:test";
import { ThingD } from "../dist/index.js";
import { openMemoryThingD } from "../dist/memory/index.js";

for (const [name, open] of [
  ["node memory", () => ThingD.open({ driver: "memory" })],
  ["browser memory", () => openMemoryThingD()],
  ...(process.env.THINGD_NATIVE_PATH
    ? [["native", () => ThingD.open({ driver: "native", path: ":memory:" })]]
    : []),
]) {
  test(`${name} commits mutations and events together`, async () => {
    const db = await open();
    const request = {
      writes: [{ collection: "orders", id: "one", body: { total: 42 }, expectedVersion: 0 }],
      events: [{ stream: "orders", type: "created", body: { orderId: "one" }, idempotencyKey: "create-one" }],
    };
    const result = await db.atomicWrite(request);
    assert.equal(result.objects[0].version, 1);
    assert.equal(result.events[0].type, "created");
    await assert.rejects(db.atomicWrite(request), /conflict/i);
    await assert.rejects(db.atomicWrite({
      writes: [
        { collection: "orders", id: "two", body: {}, expectedVersion: 0 },
        { collection: "orders", id: "one", body: {}, expectedVersion: 99 },
      ],
      events: [{ stream: "orders", type: "changed", body: {} }],
    }), /conflict/i);
    assert.equal(await db.get("orders", "two"), null);
    await assert.rejects(db.atomicWrite({
      deletes: [{ key: { collection: "orders", id: "one" }, expectedVersion: 1 }],
      events: request.events,
    }), /conflict/i);
    assert.ok(await db.get("orders", "one"));
    const deleted = await db.atomicWrite({
      deletes: [{ key: { collection: "orders", id: "one" }, expectedVersion: 1 }],
      events: [
        { stream: "orders", type: "deleted", body: {} },
        { stream: "orders", type: "archived", body: {} },
      ],
    });
    assert.notEqual(deleted.events[0].sequence, deleted.events[1].sequence);
    assert.equal(await db.get("orders", "one"), null);
    await db.close?.();
  });
}
