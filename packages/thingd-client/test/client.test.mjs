import assert from "node:assert/strict";
import test from "node:test";
import { ThingdClient } from "../dist/client.js";

test("atomic writes use one request and decode committed records", async (t) => {
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });
  const request = {
    writes: [{ collection: "orders", id: "one", body: { total: 42 }, expectedVersion: 0 }],
    events: [{ stream: "orders", type: "created", body: { orderId: "one" } }],
  };
  globalThis.fetch = async (url, init) => {
    assert.equal(String(url), "https://thingd.example/v1/transactions/atomic");
    assert.deepEqual(JSON.parse(init.body), request);
    return Response.json({ data: {
      objects: [{ key: { collection: "orders", id: "one" }, body: '{"total":42}', version: 1, createdAt: "now", updatedAt: "now" }],
      deleted: [],
      events: [{ stream: "orders", eventType: "created", body: '{"orderId":"one"}', sequence: 1, createdAt: "now", idempotencyKey: "" }],
    } });
  };
  const result = await new ThingdClient({ url: "https://thingd.example" }).atomicWrite(request);
  assert.equal(result.objects[0].total, 42);
  assert.equal(result.events[0].orderId, "one");
});

test("queue acknowledgements and rejections pass the claim lease", async (t) => {
  const requests = [];
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), body: JSON.parse(init.body) });
    if (String(url).endsWith("/ack")) {
      return Response.json({ data: {
        id: "job", queue: "orders", body: '{"orderId":"o1"}', status: "completed",
        leaseId: "lease-1", availableAtMs: 1000,
      } });
    }
    return Response.json({ error: { detail: "stale lease" } }, { status: 409 });
  };
  const queue = new ThingdClient({ url: "https://thingd.example" }).queue("orders");
  const ack = await queue.ack("job", "lease-1");
  assert.equal(ack.ok, true);
  assert.deepEqual(ack.job.payload, { orderId: "o1" });
  assert.equal(ack.job.availableAt, "1970-01-01T00:00:01.000Z");
  assert.deepEqual(await queue.nack("job", { leaseId: "lease-2", delayMs: 500 }), {
    ok: false, reason: "lease_mismatch",
  });
  assert.deepEqual(requests, [
    { url: "https://thingd.example/v1/queues/orders/ack", body: { jobId: "job", leaseId: "lease-1" } },
    { url: "https://thingd.example/v1/queues/orders/nack", body: { jobId: "job", leaseId: "lease-2", delayMs: 500 } },
  ]);
});

test("queue batch methods call the atomic REST endpoints", async (t) => {
  const requests = [];
  const originalFetch = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = originalFetch;
  });
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), init });
    return new Response(JSON.stringify({ data: [] }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };

  const client = new ThingdClient({ url: "https://thingd.example" });
  await client.queue("task queue").claimMany(64, { leaseMs: 5000 });
  await client.queue("task queue").ackMany(["job-1", "job-2"]);

  assert.equal(requests[0]?.url, "https://thingd.example/v1/queues/task%20queue/claim-batch");
  assert.deepEqual(JSON.parse(requests[0]?.init.body), { leaseMs: 5000, limit: 64 });
  assert.equal(requests[1]?.url, "https://thingd.example/v1/queues/task%20queue/ack-batch");
  assert.deepEqual(JSON.parse(requests[1]?.init.body), { jobIds: ["job-1", "job-2"] });
});

test("queue batch methods reject invalid limits and duplicate ack IDs", async () => {
  const client = new ThingdClient({ url: "https://thingd.example" });
  await assert.rejects(client.claimJobs("tasks", 1_001), /between 0 and 1000/);
  await assert.rejects(client.ackJobs("tasks", ["job-1", "job-1"]), /unique job IDs/);
});
