import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdtemp, readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ThingD } from "../dist/index.js";
import { openMemoryThingD } from "../dist/memory/index.js";

const nativeBinaryPath = fileURLToPath(
  new URL("../../thingd-native/dist/thingd_native.node", import.meta.url),
);
const nativeAvailable = existsSync(nativeBinaryPath);

runThingDBehaviorSuite("memory", () => ThingD.open({ driver: "memory" }));

test("browser memory preserves a claimed job on duplicate push", async () => {
  const store = await openMemoryThingD();
  const options = { idempotencyKey: "stable-key" };
  await store.pushJob("orders", { value: "original" }, options);
  const claimed = await store.claimJob("orders");
  const repeated = await store.pushJob("orders", { value: "replacement" }, options);
  assert.equal(repeated.status, "leased");
  assert.deepEqual(repeated.payload, { value: "original" });
  await store.ackJob("orders", claimed.id);
  assert.equal((await store.pushJob("orders", {}, options)).status, "completed");
  assert.equal(await store.claimJob("orders"), null);
});

test("browser memory rejects a stale lease", async () => {
  const store = await openMemoryThingD();
  await store.pushJob("orders", { value: "original" });
  const first = await store.claimJob("orders", { leaseMs: 0 });
  const second = await store.claimJob("orders", { leaseMs: 30_000 });
  assert.notEqual(first.leaseId, second.leaseId);
  assert.deepEqual(await store.ackJob("orders", first.id, first.leaseId), {
    ok: false,
    reason: "lease_mismatch",
  });
  assert.deepEqual(await store.nackJob("orders", first.id, { leaseId: first.leaseId }), {
    ok: false,
    reason: "lease_mismatch",
  });
  assert.equal((await store.ackJob("orders", second.id, second.leaseId)).ok, true);
});

if (nativeAvailable) {
  runThingDBehaviorSuite("native", () =>
    ThingD.open({
      path: ":memory:",
      driver: "native",
    }),
  );

  test("native: memory mode does not create temporary storage", async () => {
    const temporaryRoot = join(tmpdir(), `thingd-native-${process.pid}`);
    let before = [];
    try {
      before = await readdir(temporaryRoot);
    } catch (error) {
      assert.equal(error.code, "ENOENT");
    }

    const db = await ThingD.open({ path: ":memory:", driver: "native" });
    await db.put("memory", { id: "ram-only", text: "not durable" });
    await db.close();

    let after = [];
    try {
      after = await readdir(temporaryRoot);
    } catch (error) {
      assert.equal(error.code, "ENOENT");
    }
    assert.deepEqual(after, before);
  });

  test("native: memory mode rejects encryption", async () => {
    await assert.rejects(
      () =>
        ThingD.open({
          path: ":memory:",
          driver: "native",
          encryption: { key: "11".repeat(32) },
        }),
      /not supported for non-durable memory storage/i,
    );
  });

  test("native: persists objects across reopen", async () => {
    const directory = await mkdtemp(join(tmpdir(), "thingd-native-"));
    const path = join(directory, "thingd.db");

    const first = await ThingD.open({
      path,
      driver: "native",
    });
    await first.put("decisions", {
      id: "native-persistence",
      text: "Native thingd with persistent.",
    });
    await first.close();

    const second = await ThingD.open({
      path,
      driver: "native",
    });
    const stored = await second.get("decisions", "native-persistence");

    assert.equal(stored?.text, "Native thingd with persistent.");
    assert.equal(stored?.version, 1);
    await second.close();
  });

  test("native: snapshots a consistent point in time while the source stays open", async () => {
    const directory = await mkdtemp(join(tmpdir(), "thingd-native-backup-"));
    const sourcePath = join(directory, "source");
    const backupPath = join(directory, "backup");
    const source = await ThingD.open({ path: sourcePath, driver: "native" });

    await source.put("customers", { id: "before", name: "Ada" });
    source.backupTo(backupPath);
    await source.put("customers", { id: "after", name: "Grace" });

    const backup = await ThingD.open({ path: backupPath, driver: "native" });
    assert.equal((await backup.get("customers", "before"))?.name, "Ada");
    assert.equal(await backup.get("customers", "after"), null);

    await backup.close();
    await source.close();
  });

  test("native: snapshots encrypted data with its encryption markers", async () => {
    const directory = await mkdtemp(join(tmpdir(), "thingd-native-encrypted-backup-"));
    const sourcePath = join(directory, "source");
    const backupPath = join(directory, "backup");
    const key = "11".repeat(32);
    const source = await ThingD.open({ path: sourcePath, driver: "native", encryption: { key } });

    await source.put("private", { id: "snapshot", value: "encrypted" });
    source.backupTo(backupPath);

    const backup = await ThingD.open({ path: backupPath, driver: "native", encryption: { key } });
    assert.equal((await backup.get("private", "snapshot"))?.value, "encrypted");
    await assert.rejects(
      () => ThingD.open({ path: backupPath, driver: "native" }),
      /encryption required/i,
    );

    await backup.close();
    await source.close();
  });

  test("native: encrypted storage reopens and rejects missing or wrong keys", async () => {
    const directory = await mkdtemp(join(tmpdir(), "thingd-native-encrypted-"));
    const path = join(directory, "thingd.db");
    const key = "11".repeat(32);
    const wrongKey = "22".repeat(32);

    const first = await ThingD.open({ path, driver: "native", encryption: { key } });
    await first.put("private", { id: "secret-id", text: "secret_vector_object", vector: [1, 0] });
    await first.events.append("private-stream", { type: "private", text: "secret event" });
    await first.close();

    await assert.rejects(
      () => ThingD.open({ path, driver: "native" }),
      /encryption required/i,
    );
    await assert.rejects(
      () => ThingD.open({ path, driver: "native", encryption: { key: wrongKey } }),
      /encryption authentication failed/i,
    );

    const reopened = await ThingD.open({ path, driver: "native", encryption: { key } });
    assert.equal((await reopened.get("private", "secret-id"))?.text, "secret_vector_object");
    assert.equal((await reopened.search("secret_vector_object")).length, 1);
    assert.equal((await reopened.events.list("private-stream")).length, 1);
    await reopened.close();
  });

} else {
  test("native driver behavior suite", { skip: "native binary has not been built yet" }, () => {});
}

function runThingDBehaviorSuite(label, openDb) {
  test(`${label}: stores, reads, updates, and deletes objects`, async () => {
    const db = await openDb();

    const created = await db.put("decisions", {
      id: "rust-core",
      text: "Use Rust for the core engine.",
    });

    assert.equal(created.collection, "decisions");
    assert.equal(created.version, 1);

    const updated = await db.put("decisions", {
      id: "rust-core",
      text: "Use Rust for the core engine and TypeScript for the SDK.",
    });

    assert.equal(updated.version, 2);
    assert.equal((await db.get("decisions", "rust-core"))?.text, updated.text);
    assert.deepEqual(await db.delete("decisions", "rust-core"), { deleted: true });
    assert.equal(await db.get("decisions", "rust-core"), null);
  });

  test(`${label}: appends and lists events by stream`, async () => {
    const db = await openDb();

    await db.events.append("project:thingd", {
      type: "decision.made",
      text: "thingd should be MCP-native.",
    });

    await db.events.append("customer:cus_123", {
      type: "plan.changed",
      text: "Customer upgraded to pro.",
    });

    const projectEvents = await db.events.list("project:thingd");

    assert.equal(projectEvents.length, 1);
    assert.equal(projectEvents[0].type, "decision.made");
  });

  test(`${label}: queues jobs with idempotency and FIFO claiming`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const first = await queue.push(
      { object: "docs/doc_123" },
      {
        idempotencyKey: "embed:docs/doc_123:v1",
      },
    );

    const duplicate = await queue.push(
      { object: "docs/doc_123" },
      {
        idempotencyKey: "embed:docs/doc_123:v1",
      },
    );

    // Small delay ensures distinct created_at timestamps for FIFO ordering
    await new Promise((r) => setTimeout(r, 10));
    const second = await queue.push({ object: "docs/doc_456" });
    const claimedFirst = await queue.claim();
    const claimedSecond = await queue.claim();

    assert.equal(first.id, duplicate.id);
    assert.equal((await queue.list()).length, 2);
    assert.equal(claimedFirst?.id, first.id);
    assert.equal(claimedFirst?.status, "leased");
    assert.equal(claimedSecond?.id, second.id);
  });

  test(`${label}: duplicate pushes preserve leased and completed jobs`, async () => {
    const db = await openDb();
    const queue = db.queue("deduplicate");
    const options = { idempotencyKey: "stable-key" };
    await queue.push({ value: "original" }, options);
    const claimed = await queue.claim();
    const leased = await queue.push({ value: "replacement" }, options);
    assert.equal(leased.status, "leased");
    assert.deepEqual(leased.payload, { value: "original" });
    await queue.ack(claimed.id);
    const completed = await queue.push({ value: "replacement" }, options);
    assert.equal(completed.status, "completed");
    assert.equal(await queue.claim(), null);
  });

  test(`${label}: stale claims cannot settle a later lease`, async () => {
    const db = await openDb();
    const queue = db.queue("lease-fencing");
    await queue.push({ value: "original" });
    const first = await queue.claim({ leaseMs: 0 });
    const second = await queue.claim({ leaseMs: 30_000 });
    assert.ok(first.leaseId);
    assert.ok(second.leaseId);
    assert.notEqual(first.leaseId, second.leaseId);
    assert.deepEqual(await queue.ack(first.id, first.leaseId), {
      ok: false,
      reason: "lease_mismatch",
    });
    assert.deepEqual(await queue.nack(first.id, { leaseId: first.leaseId }), {
      ok: false,
      reason: "lease_mismatch",
    });
    assert.equal((await queue.ack(second.id, second.leaseId)).ok, true);
  });

  test(`${label}: acks leased jobs as completed`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const pushed = await queue.push({ object: "docs/doc_123" });
    const claimed = await queue.claim();
    const acked = await queue.ack(pushed.id);

    assert.equal(claimed?.id, pushed.id);
    assert.equal(acked.ok, true);
    assert.equal(acked.ok ? acked.job.status : null, "completed");
    assert.equal(await queue.claim(), null);
  });

  test(`${label}: claims and acknowledges queue jobs in atomic batches`, async () => {
    const db = await openDb();
    const queue = db.queue("batch-queue");
    const first = await queue.push({ n: 1 });
    const second = await queue.push({ n: 2 });
    const third = await queue.push({ n: 3 });

    const claimed = await queue.claimMany(2);
    assert.equal(claimed.length, 2);
    assert.ok(claimed.every((job) => job.status === "leased"));
    const claimedIds = claimed.map((job) => job.id);
    const remainingId = [first.id, second.id, third.id].find((id) => !claimedIds.includes(id));
    assert.ok(remainingId);

    await assert.rejects(queue.ackMany([claimedIds[0], remainingId]));
    assert.equal((await queue.list()).filter((job) => job.status === "leased").length, 2);

    const completed = await queue.ackMany(claimedIds);
    assert.ok(completed.every((job) => job.status === "completed"));
    assert.equal((await queue.list()).find((job) => job.id === remainingId)?.status, "ready");
  });

  test(`${label}: nacks leased jobs back to ready with optional delay`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const pushed = await queue.push({ object: "docs/doc_123" });
    const claimed = await queue.claim();
    const nacked = await queue.nack(pushed.id, {
      error: "temporary embedding failure",
    });
    const reclaimed = await queue.claim();

    assert.equal(claimed?.id, pushed.id);
    assert.equal(nacked.ok, true);
    assert.equal(nacked.ok ? nacked.job.status : null, "ready");
    assert.equal(nacked.ok ? nacked.job.lastError : null, "temporary embedding failure");
    assert.equal(reclaimed?.id, pushed.id);
    assert.equal(reclaimed?.attempts, 2);
  });

  test(`${label}: persists lastError in the store after nack`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const pushed = await queue.push({ object: "docs/doc_123" });
    await queue.claim();
    await queue.nack(pushed.id, {
      error: "persistent error message",
    });

    const jobs = await queue.list();
    const nackedJob = jobs.find((j) => j.id === pushed.id);
    assert.ok(nackedJob, "nacked job should appear in list");
    assert.equal(nackedJob?.lastError, "persistent error message");
  });

  test(`${label}: does not claim delayed jobs before they are available`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    await queue.push(
      { object: "docs/doc_123" },
      {
        delayMs: 60_000,
      },
    );

    assert.equal(await queue.claim(), null);
  });

  test(`${label}: moves jobs to the dead-letter list after max attempts`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const pushed = await queue.push(
      { object: "docs/doc_123" },
      {
        maxAttempts: 1,
      },
    );

    await queue.claim();
    const nacked = await queue.nack(pushed.id, {
      error: "permanent failure",
    });
    const dead = await queue.dead();

    assert.equal(nacked.ok, true);
    assert.equal(nacked.ok ? nacked.job.status : null, "dead");
    assert.equal(dead.length, 1);
    assert.equal(dead[0].id, pushed.id);
    assert.equal(await queue.claim(), null);
  });

  test(`${label}: reclaims jobs after lease expiration`, async () => {
    const db = await openDb();
    const queue = db.queue("embed");

    const pushed = await queue.push({ object: "docs/doc_123" });
    const firstClaim = await queue.claim({
      leaseMs: 0,
    });
    const secondClaim = await queue.claim();

    assert.equal(firstClaim?.id, pushed.id);
    assert.equal(secondClaim?.id, pushed.id);
    assert.equal(secondClaim?.attempts, 2);
  });

  test(`${label}: searches objects and events`, async () => {
    const db = await openDb();

    await db.put("decisions", {
      id: "rust-core",
      text: "Use Rust for the core engine.",
    });

    await db.events.append("project:thingd", {
      type: "decision.made",
      text: "The SDK should feel object-shaped.",
    });

    const objectHits = await db.search("rust", {
      collections: ["decisions"],
    });

    const eventHits = await db.search("object-shaped");

    assert.equal(objectHits[0].kind, "object");
    assert.equal(eventHits[0].kind, "event");
  });

  test(`${label}: preserves createdAt and updatedAt timestamps`, async () => {
    const db = await openDb();

    const created = await db.put("decisions", {
      id: "timestamp-test",
      text: "Check timestamp preservation.",
    });

    assert.ok(created.createdAt, "createdAt should be set");
    assert.ok(created.updatedAt, "updatedAt should be set");
    assert.equal(created.createdAt, created.updatedAt, "createdAt and updatedAt should match on creation");

    // Read back and verify timestamps persist
    const stored = await db.get("decisions", "timestamp-test");
    assert.ok(stored, "object should exist");
    assert.equal(stored.createdAt, created.createdAt, "createdAt should persist across read");
    assert.equal(stored.updatedAt, created.updatedAt, "updatedAt should persist across read");

    // Update the object and verify updatedAt changes
    const updated = await db.put("decisions", {
      id: "timestamp-test",
      text: "Updated content.",
    });

    assert.equal(updated.createdAt, created.createdAt, "createdAt should not change on update");
    assert.ok(new Date(updated.updatedAt) >= new Date(created.updatedAt), "updatedAt should not go backwards");

    // Events
    const event = await db.events.append("timestamp-test-stream", {
      type: "test.event",
      text: "Check event timestamp.",
    });

    assert.ok(event.createdAt, "event createdAt should be set");
  });

  test(`${label}: counts objects, events, and jobs correctly`, async () => {
    const db = await openDb();

    assert.equal(await db.countObjects(), 0);
    assert.equal(await db.countEvents(), 0);
    assert.equal(await db.countActiveJobs(), 0);
    assert.equal(await db.countDeadJobs(), 0);

    await db.put("col-a", { id: "obj-1" });
    await db.put("col-a", { id: "obj-2" });
    await db.put("col-b", { id: "obj-3" });
    assert.equal(await db.countObjects(), 3);

    await db.events.append("stream-1", { type: "test" });
    await db.events.append("stream-1", { type: "test" });
    await db.events.append("stream-2", { type: "test" });
    assert.equal(await db.countEvents(), 3);

    const q = db.queue("work");
    await q.push({ task: "a" });
    await q.push({ task: "b" });
    await q.push({ task: "c" });
    assert.equal(await db.countActiveJobs(), 3);

    // push a doomed job to a separate queue with maxAttempts=1
    const deadQ = db.queue("dead-letter-test");
    const doomed = await deadQ.push({ task: "d" }, { maxAttempts: 1 });
    await deadQ.claim();
    await deadQ.nack(doomed.id, { error: "fail" });
    assert.equal(await db.countDeadJobs(), 1);
    assert.equal(await db.countActiveJobs(), 3);
  });

  test(`${label}: lists collections, streams, and queues`, async () => {
    const db = await openDb();

    assert.deepEqual(await db.listCollections(), []);
    assert.deepEqual(await db.listStreams(), []);
    assert.deepEqual(await db.listQueues(), []);

    await db.put("col-a", { id: "x" });
    await db.put("col-b", { id: "y" });
    await db.put("col-a", { id: "z" });
    assert.deepEqual(await db.listCollections(), ["col-a", "col-b"]);

    await db.events.append("stream-1", { type: "t" });
    await db.events.append("stream-2", { type: "t" });
    assert.deepEqual(await db.listStreams(), ["stream-1", "stream-2"]);

    await db.queue("work").push({ task: "x" });
    await db.queue("jobs").push({ task: "y" });
    assert.deepEqual(await db.listQueues(), ["jobs", "work"]);
  });

  test(`${label}: searches with filter and limit options`, async () => {
    const db = await openDb();

    await db.put("docs", { id: "a", text: "hello world" });
    await db.put("docs", { id: "b", text: "hello there" });
    await db.put("docs", { id: "c", text: "goodbye world" });

    const all = await db.search("world");
    assert.equal(all.length, 2);

    const limited = await db.search("world", { limit: 1 });
    assert.equal(limited.length, 1);

    const byCollection = await db.search("hello", { collections: ["docs"] });
    assert.equal(byCollection.length, 2);

    const noMatch = await db.search("hello", { collections: ["nonexistent"] });
    assert.equal(noMatch.length, 0);
  });

  test(`${label}: searchObjects returns flat object results`, async () => {
    const db = await openDb();

    await db.put("docs", { id: "a", text: "hello world" });
    await db.put("docs", { id: "b", text: "hello there" });
    await db.events.append("log", { type: "test", text: "hello event" });

    const objects = await db.searchObjects("hello", { collections: ["docs"] });
    assert.equal(objects.length, 2);
    assert.ok(objects.every((o) => o.kind === undefined), "should not have kind wrapper");
    assert.ok(objects.every((o) => typeof o.id === "string"));
    assert.ok(objects.every((o) => o.collection === "docs"));

    const noResults = await db.searchObjects("nonexistent");
    assert.deepEqual(noResults, []);

    await db.close();
  });

  test(`${label}: listObjects with filter, limit, and offset`, async () => {
    const db = await openDb();

    await db.put("widgets", { id: "a", color: "red", size: 1 });
    await db.put("widgets", { id: "b", color: "blue", size: 2 });
    await db.put("widgets", { id: "c", color: "red", size: 3 });
    await db.put("widgets", { id: "d", color: "green", size: 4 });
    await db.put("widgets", { id: "e", color: "red", size: 5 });

    // No options — returns all
    const all = await db.listObjects("widgets");
    assert.equal(all.length, 5);

    // Filter by color
    const reds = await db.listObjects("widgets", { filter: { color: "red" } });
    assert.equal(reds.length, 3);
    assert.ok(reds.every((o) => o.color === "red"));

    // Limit
    const limited = await db.listObjects("widgets", { limit: 2 });
    assert.equal(limited.length, 2);

    // Offset
    const offset = await db.listObjects("widgets", { offset: 3 });
    assert.equal(offset.length, 2);

    // Filter + limit
    const filtered = await db.listObjects("widgets", { filter: { color: "red" }, limit: 1 });
    assert.equal(filtered.length, 1);

    // Empty collection
    const empty = await db.listObjects("nonexistent");
    assert.deepEqual(empty, []);

    await db.close();
  });

  test(`${label}: returns errors for invalid ack/nack operations`, async () => {
    const db = await openDb();
    const q = db.queue("test");

    // ack/nack non-existent job
    const missingAck = await q.ack("no-such-job");
    assert.equal(missingAck.ok, false);
    assert.equal(missingAck.ok ? null : missingAck.reason, "not_found");

    const missingNack = await q.nack("no-such-job");
    assert.equal(missingNack.ok, false);
    assert.equal(missingNack.ok ? null : missingNack.reason, "not_found");

    // ack/nack a completed job
    const pushed = await q.push({ task: "x" });
    await q.claim();
    await q.ack(pushed.id);

    const doubleAck = await q.ack(pushed.id);
    assert.equal(doubleAck.ok, false);
    assert.equal(doubleAck.ok ? null : doubleAck.reason, "terminal");

    const ackAfterComplete = await q.nack(pushed.id);
    assert.equal(ackAfterComplete.ok, false);
    assert.equal(ackAfterComplete.ok ? null : ackAfterComplete.reason, "terminal");
  });

  test(`${label}: ThingD facade convenience accessors`, async () => {
    const db = await openDb();

    // events.append / events.list via facade
    await db.events.append("facade-stream", { type: "test", text: "via events" });
    const evts = await db.events.list("facade-stream");
    assert.equal(evts.length, 1);
    assert.equal(evts[0].type, "test");

    // queue() returns a MemoryQueue
    const mq = db.queue("facade-queue");
    const pushed = await mq.push({ task: "via queue" });
    const claimed = await mq.claim();
    assert.equal(claimed?.id, pushed.id);

    // listObjects via facade
    await db.put("facade-col", { id: "obj-1" });
    const objects = await db.listObjects("facade-col");
    assert.equal(objects.length, 1);

    // close does not throw
    await db.close();
  });

  test(`${label}: creates, gets, and deletes graph links`, async () => {
    const db = await openDb();

    const link = await db.links.create("users/alice", "authored", "docs/readme");
    assert.ok(link.id);
    assert.equal(link.fromRef, "users/alice");
    assert.equal(link.linkType, "authored");
    assert.equal(link.toRef, "docs/readme");
    assert.ok(link.createdAt);

    const fetched = await db.links.get(link.id);
    assert.deepEqual(fetched, link);

    const deleted = await db.links.delete(link.id);
    assert.equal(deleted, true);

    const gone = await db.links.get(link.id);
    assert.equal(gone, null);

    await db.close();
  });

  test(`${label}: gets link neighbors by direction`, async () => {
    const db = await openDb();

    await db.links.create("users/alice", "authored", "docs/readme");
    await db.links.create("users/alice", "authored", "docs/api");
    await db.links.create("docs/readme", "references", "docs/api");

    const outgoing = await db.links.neighbors("users/alice", "Outgoing");
    assert.equal(outgoing.length, 2);
    assert.ok(outgoing.every((l) => l.fromRef === "users/alice"));

    const incoming = await db.links.neighbors("docs/api", "Incoming");
    assert.equal(incoming.length, 2);
    assert.ok(incoming.every((l) => l.toRef === "docs/api"));

    const both = await db.links.neighbors("docs/readme", "Both");
    assert.equal(both.length, 2);

    const authored = await db.links.neighbors("users/alice", "Outgoing", { linkType: "authored" });
    assert.equal(authored.length, 2);

    const refs = await db.links.neighbors("users/alice", "Outgoing", { linkType: "references" });
    assert.equal(refs.length, 0);

    const limited = await db.links.neighbors("users/alice", "Outgoing", { limit: 1 });
    assert.equal(limited.length, 1);

    await db.close();
  });

  test(`${label}: counts graph links`, async () => {
    const db = await openDb();

    assert.equal(await db.countLinks(), 0);

    await db.links.create("a", "rel", "b");
    assert.equal(await db.countLinks(), 1);

    await db.links.create("b", "rel", "c");
    assert.equal(await db.countLinks(), 2);

    await db.links.delete((await db.links.neighbors("a", "Outgoing"))[0].id);
    assert.equal(await db.countLinks(), 1);

    await db.close();
  });

  test(`${label}: lists and idempotently imports stable graph links`, async () => {
    const db = await openDb();
    const imported = {
      id: "export-link-1",
      fromRef: "users/alice",
      linkType: "references",
      toRef: "docs/readme",
      weight: 0.5,
      metadataJson: '{"origin":"snapshot"}',
      createdAt: "2026-01-01T00:00:00.000Z",
    };

    assert.deepEqual(await db.links.import(imported), imported);
    assert.deepEqual(await db.links.import(imported), imported);
    assert.deepEqual(await db.links.list(), [imported]);
    assert.deepEqual(await db.links.list({ offset: 1, limit: 1 }), []);
    await assert.rejects(
      () => db.links.import({ ...imported, toRef: "docs/other" }),
      /already exists with different data/i,
    );

    await db.close();
  });

  test(`${label}: putBatch creates multiple objects`, async () => {
    const db = await openDb();

    const results = await db.putBatch("widgets", [
      { id: "w1", color: "red" },
      { id: "w2", color: "blue" },
      { id: "w3", color: "green" },
    ]);

    assert.equal(results.length, 3);
    assert.equal(results[0].collection, "widgets");
    assert.equal(results[0].version, 1);

    const all = await db.listObjects("widgets");
    assert.equal(all.length, 3);

    await db.close();
  });

  test(`${label}: deleteBatch removes multiple objects`, async () => {
    const db = await openDb();

    await db.put("items", { id: "a", x: 1 });
    await db.put("items", { id: "b", x: 2 });
    await db.put("items", { id: "c", x: 3 });

    const deleted = await db.deleteBatch("items", ["a", "c"]);
    assert.equal(deleted, 2);

    const remaining = await db.listObjects("items");
    assert.equal(remaining.length, 1);
    assert.equal(remaining[0].id, "b");

    await db.close();
  });

  test(`${label}: listObjects with filter`, async () => {
    const db = await openDb();

    await db.put("things", { id: "t1", status: "active" });
    await db.put("things", { id: "t2", status: "inactive" });
    await db.put("things", { id: "t3", status: "active" });

    const active = await db.listObjects("things", { filter: { status: "active" } });
    assert.equal(active.length, 2);
    assert.ok(active.every((o) => o.status === "active"));

    const inactive = await db.listObjects("things", { filter: { status: "inactive" } });
    assert.equal(inactive.length, 1);
    assert.equal(inactive[0].id, "t2");

    // Edge case: non-matching filter returns empty
    const nonexistent = await db.listObjects("things", { filter: { status: "nonexistent" } });
    assert.equal(nonexistent.length, 0, "non-matching filter should return empty array");

    await db.close();
  });

  test(`${label}: listObjects with sortBy`, async () => {
    const db = await openDb();

    await db.put("sorted", { id: "c", val: 3 });
    await db.put("sorted", { id: "a", val: 1 });
    await db.put("sorted", { id: "b", val: 2 });

    const asc = await db.listObjects("sorted", { sortBy: { field: "id", direction: "asc" } });
    assert.deepEqual(asc.map((o) => o.id), ["a", "b", "c"]);

    const desc = await db.listObjects("sorted", { sortBy: { field: "id", direction: "desc" } });
    assert.deepEqual(desc.map((o) => o.id), ["c", "b", "a"]);

    await db.close();
  });

  test(`${label}: listObjects with limit and offset`, async () => {
    const db = await openDb();

    for (let i = 0; i < 10; i++) {
      await db.put("paged", { id: `item-${i}`, idx: i });
    }

    const page1 = await db.listObjects("paged", { limit: 3, offset: 0 });
    assert.equal(page1.length, 3);

    const page2 = await db.listObjects("paged", { limit: 3, offset: 3 });
    assert.equal(page2.length, 3);
    assert.notEqual(page1[0].id, page2[0].id);

    const lastPage = await db.listObjects("paged", { limit: 3, offset: 9 });
    assert.equal(lastPage.length, 1);

    await db.close();
  });

  // ── End-to-end workflow tests ─────────────────────────────────

  test(`${label}: end-to-end workflow: create, search, delete, verify consistency`, async () => {
    const db = await openDb();

    await db.put("docs", { id: "doc-1", title: "Alice in Wonderland", author: "Alice" });
    await db.put("docs", { id: "doc-2", title: "Bob's Build Guide", author: "Bob" });
    await db.put("docs", { id: "doc-3", title: "Charlie's Cookbook", author: "Charlie" });

    // Search before delete
    const before = await db.search("Alice");
    assert.equal(before.length, 1);
    assert.equal(before[0].id, "doc-1");

    // Delete and verify
    await db.delete("docs", "doc-1");
    const got = await db.get("docs", "doc-1");
    assert.strictEqual(got, null);

    // Search should no longer return it
    const after = await db.search("Alice");
    assert.equal(after.length, 0);

    await db.close();
  });

  test(`${label}: end-to-end workflow: batch operations with search`, async () => {
    const db = await openDb();

    await db.put("col", { id: "a", text: "alpha" });
    await db.put("col", { id: "b", text: "beta" });
    await db.put("col", { id: "c", text: "gamma" });

    assert.equal((await db.listObjects("col")).length, 3);
    assert.equal((await db.search("alpha")).length, 1);

    await db.deleteBatch("col", ["a", "b"]);

    assert.equal((await db.listObjects("col")).length, 1);
    assert.equal((await db.search("alpha")).length, 0);
    assert.equal((await db.search("gamma")).length, 1);

    await db.close();
  });

  test(`${label}: end-to-end workflow: event append and stream listing`, async () => {
    const db = await openDb();

    for (let i = 1; i <= 5; i++) {
      await db.events.append("stream", { type: "event", seq: i });
    }

    const all = await db.events.list("stream");
    assert.equal(all.length, 5);

    const limited = await db.events.list("stream", { limit: 3 });
    assert.equal(limited.length, 3);

    const fromSeq = await db.events.list("stream", { fromSequence: 4 });
    assert.equal(fromSeq.length, 1);
    assert.equal(fromSeq[0].seq, 5);

    await db.close();
  });

  test(`${label}: event page traversal remains stable after append`, async () => {
    const db = await openDb();
    for (let i = 1; i <= 3; i++) {
      await db.events.append("page-stream", { type: "event", seq: i });
    }

    const first = await db.events.listPage("page-stream", { limit: 2 });
    assert.deepEqual(first.events.map((event) => event.seq), [3, 2]);
    assert.equal(first.hasMore, true);
    assert.ok(first.nextCursor);

    await db.events.append("page-stream", { type: "event", seq: 4 });
    const second = await db.events.listPage("page-stream", {
      cursor: first.nextCursor,
      limit: 2,
    });
    assert.deepEqual(second.events.map((event) => event.seq), [1]);
    assert.equal(second.hasMore, false);

    await db.close();
  });

  test(`${label}: aggregate count`, async () => {
    const db = await openDb();

    await db.put("widgets", { id: "w1", color: "red", price: 10 });
    await db.put("widgets", { id: "w2", color: "blue", price: 20 });
    await db.put("widgets", { id: "w3", color: "red", price: 30 });

    const result = await db.aggregate.count("widgets");
    assert.equal(result.total, 3);
    assert.equal(result.groups.length, 0);

    await db.close();
  });

  test(`${label}: aggregate sum`, async () => {
    const db = await openDb();

    await db.put("items", { id: "a", value: 10 });
    await db.put("items", { id: "b", value: 20 });
    await db.put("items", { id: "c", value: 30 });

    const result = await db.aggregate.sum("items", "value");
    assert.equal(result.total, 60);

    await db.close();
  });

  test(`${label}: aggregate with groupBy`, async () => {
    const db = await openDb();

    await db.put("widgets", { id: "w1", color: "red", price: 10 });
    await db.put("widgets", { id: "w2", color: "blue", price: 20 });
    await db.put("widgets", { id: "w3", color: "red", price: 30 });

    const result = await db.aggregate.sum("widgets", "price", { groupBy: "color" });
    assert.equal(result.total, 60);
    const groups = result.groups.toSorted((a, b) => a.key.localeCompare(b.key));
    assert.equal(groups.length, 2);
    assert.equal(groups[0].key, "blue");
    assert.equal(groups[0].value, 20);
    assert.equal(groups[1].key, "red");
    assert.equal(groups[1].value, 40);

    await db.close();
  });

  test(`${label}: timeseries aggregation`, async () => {
    const db = await openDb();

    await db.put("events", { id: "e1", value: 1 });
    await db.put("events", { id: "e2", value: 2 });

    const result = await db.timeseries("events", { function: "count", bucket: "day" });
    assert.equal(result.buckets.length, 1);
    assert.equal(result.buckets[0].value, 2);

    await db.close();
  });

  test(`${label}: vectorSearch returns results by cosine similarity`, async () => {
    const db = await openDb();

    await db.put("docs", { id: "a", text: "alpha", vector: [1.0, 0.0, 0.0] });
    await db.put("docs", { id: "b", text: "beta", vector: [0.0, 1.0, 0.0] });

    const hits = await db.vectorSearch("docs", [0.9, 0.1, 0.0], { topK: 5 });
    assert.equal(hits.length, 2);
    assert.equal(hits[0].id, "a");
    assert.ok(hits[0].score > hits[1].score);

    await db.close();
  });

  test(`${label}: vectorSearch with topK limits results`, async () => {
    const db = await openDb();

    await db.put("docs", { id: "a", text: "alpha", vector: [1.0, 0.0] });
    await db.put("docs", { id: "b", text: "beta", vector: [0.0, 1.0] });

    const hits = await db.vectorSearch("docs", [1.0, 0.0], { topK: 1 });
    assert.equal(hits.length, 1);

    await db.close();
  });

  test(`${label}: vectorSearch empty collection returns empty`, async () => {
    const db = await openDb();

    const hits = await db.vectorSearch("docs", [1.0, 0.0]);
    assert.equal(hits.length, 0);

    await db.close();
  });
}
