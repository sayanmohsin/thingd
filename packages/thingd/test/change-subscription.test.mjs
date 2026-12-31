import assert from "node:assert/strict";
import test from "node:test";
import { ThingD, ChangeFeedResetError } from "../dist/index.js";

test("memory subscriptions snapshot and replay atomic changes with bounded history", async () => {
  const db = await ThingD.open({ driver: "memory" });
  await db.changes.configure(2);
  await db.put("items", { id: "a", value: 1 });
  const sub = db.changes.subscribe({ collection: "items", stream: "audit" });
  assert.equal((await sub.next()).value.type, "snapshotStart");
  const snapshot = (await sub.next()).value;
  assert.equal(snapshot.objects[0].key.id, "a");
  const checkpoint = (await sub.next()).value.cursor;
  await db.atomicWrite({
    writes: [{ collection: "items", id: "a", body: { value: 2 }, expectedVersion: 1 }],
    events: [{ stream: "audit", type: "updated", body: {} }],
  });
  const group = (await sub.next()).value.group;
  assert.deepEqual(group.changes.map((change) => change.type), ["objectUpsert", "eventAppend"]);
  await sub.return();
  await db.delete("items", "a");
  await db.put("items", { id: "b" });
  const expired = db.changes.subscribe({ collection: "items", cursor: checkpoint });
  await assert.rejects(expired.next(), ChangeFeedResetError);
  await db.close();
});
