import assert from "node:assert/strict";
import test from "node:test";
import { runQueueWorker, ThingD } from "../dist/index.js";
import { openMemoryThingD } from "../dist/memory/index.js";

test("worker handles and acknowledges a job with its lease", async () => {
  const db = await ThingD.open({ driver: "memory" });
  const queue = db.queue("worker");
  const job = await queue.push({ value: 1 });
  const controller = new AbortController();
  const received = [];
  await runQueueWorker(queue, async (current) => {
    received.push(current.payload);
    controller.abort();
  }, { signal: controller.signal });
  assert.deepEqual(received, [{ value: 1 }]);
  assert.equal((await queue.list()).find((entry) => entry.id === job.id).status, "completed");
  await db.close();
});

test("worker rejects a failed job and exposes the handler error", async () => {
  const db = await ThingD.open({ driver: "memory" });
  const queue = db.queue("worker");
  await queue.push({ value: 1 }, { maxAttempts: 1 });
  const controller = new AbortController();
  const failure = new Error("failed");
  let reported;
  await runQueueWorker(queue, async () => { throw failure; }, {
    signal: controller.signal,
    onHandlerError(error) {
      reported = error;
      controller.abort();
    },
  });
  assert.equal(reported, failure);
  assert.equal((await queue.dead()).length, 1);
  await db.close();
});

test("worker processes jobs from a browser-compatible store", async () => {
  const store = await openMemoryThingD();
  await store.pushJob("work", { value: 2 });
  const controller = new AbortController();
  const received = [];
  await runQueueWorker({ store, name: "work" }, async (job) => {
    received.push(job.payload);
    controller.abort();
  }, { signal: controller.signal });
  assert.deepEqual(received, [{ value: 2 }]);
  assert.equal((await store.listJobs("work"))[0].status, "completed");
});

test("worker fails closed when the queue does not provide a lease", async () => {
  const queue = { claim: async () => ({ id: "job" }) };
  await assert.rejects(runQueueWorker(queue, async () => {}), /lease ID/);
});

test("worker surfaces a lost lease rather than reporting completion", async () => {
  let acknowledged;
  const queue = {
    claim: async () => ({ id: "job", leaseId: "old-lease", payload: {} }),
    ack: async (id, leaseId) => {
      acknowledged = { id, leaseId };
      return { ok: false, reason: "lease_mismatch" };
    },
  };
  await assert.rejects(runQueueWorker(queue, async () => {}), /lease_mismatch/);
  assert.deepEqual(acknowledged, { id: "job", leaseId: "old-lease" });
});
