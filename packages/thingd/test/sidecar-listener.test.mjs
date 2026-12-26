import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { CloudThingStore, listenEvents, runQueueWorker, ThingD } from "../dist/index.js";

const binary = process.env.THINGD_TEST_SIDECAR_BIN;

test("real sidecar supports stream and lease-safe queue listeners", { skip: !binary }, async () => {
  const directory = await mkdtemp(join(tmpdir(), "thingd-listener-"));
  const socket = createServer();
  await new Promise((resolve, reject) => socket.once("error", reject).listen(0, "127.0.0.1", resolve));
  const port = socket.address().port;
  await new Promise((resolve) => socket.close(resolve));
  const url = `http://127.0.0.1:${port}`;
  const child = spawn(binary, [], {
    env: { ...process.env, THINGD_HOST: "127.0.0.1", THINGD_PORT: String(port), THINGD_PATH: join(directory, "data"), THINGD_ALLOW_UNAUTHENTICATED: "true" },
    stdio: "ignore",
  });
  try {
    let ready = false;
    for (let attempt = 0; attempt < 100; attempt++) {
      if (child.exitCode !== null) {
        throw new Error(`Sidecar exited with ${child.exitCode}`);
      }
      try {
        ready = (await fetch(`${url}/ready`)).ok;
      } catch {}
      if (ready) break;
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    assert.ok(ready, "sidecar did not become ready");
    const db = await ThingD.open({ driver: "cloud", path: url });
    const transaction = {
      writes: [{ collection: "atomic-orders", id: "one", body: { total: 42 }, expectedVersion: 0 }],
      events: [{ stream: "atomic-orders", type: "created", body: { orderId: "one" }, idempotencyKey: "one" }],
    };
    const committed = await db.atomicWrite(transaction);
    assert.equal(committed.objects[0].version, 1);
    assert.equal(committed.events[0].type, "created");
    await assert.rejects(db.atomicWrite(transaction));
    assert.equal((await db.events.list("atomic-orders")).length, 1);
    await db.events.append("orders", { type: "created", text: "cake" });
    const events = listenEvents(db.events, "orders");
    assert.equal((await events.next()).value.text, "cake");
    await events.return();

    const queue = db.queue("orders");
    await queue.push({ cake: "chocolate" });
    const old = await queue.claim({ leaseMs: 1 });
    await new Promise((resolve) => setTimeout(resolve, 10));
    const current = await queue.claim();
    assert.notEqual(old.leaseId, current.leaseId);
    assert.deepEqual(await queue.ack(old.id, old.leaseId), { ok: false, reason: "lease_mismatch" });
    assert.equal((await queue.nack(current.id, { leaseId: current.leaseId })).ok, true);

    const controller = new AbortController();
    const received = [];
    await runQueueWorker(queue, async (job) => {
      received.push(job.payload);
      controller.abort();
    }, { signal: controller.signal });
    assert.deepEqual(received, [{ cake: "chocolate" }]);
    await db.close();
    const mcp = await CloudThingStore.open(url);
    const mcpResult = await mcp.atomicWrite({
      deletes: [{ key: { collection: "atomic-orders", id: "one" }, expectedVersion: 1 }],
      events: [{ stream: "atomic-orders", type: "deleted", body: { orderId: "one" } }],
    });
    assert.equal(mcpResult.deleted[0].id, "one");
    assert.equal(mcpResult.events[0].type, "deleted");
    const mcpEvents = listenEvents(mcp, "orders");
    assert.equal((await mcpEvents.next()).value.text, "cake");
    await mcpEvents.return();
    await mcp.pushJob("mcp-orders", { cake: "vanilla" });
    const staleMcpJob = await mcp.claimJob("mcp-orders", { leaseMs: 1 });
    await new Promise((resolve) => setTimeout(resolve, 10));
    const mcpJob = await mcp.claimJob("mcp-orders");
    assert.equal(mcpJob.payload.cake, "vanilla");
    assert.ok(mcpJob.leaseId);
    await assert.rejects(mcp.ackJob("mcp-orders", staleMcpJob.id, staleMcpJob.leaseId));
    assert.equal((await mcp.ackJob("mcp-orders", mcpJob.id, mcpJob.leaseId)).ok, true);
    await mcp.pushJob("mcp-worker", { cake: "strawberry" });
    const mcpDb = await ThingD.open({ store: mcp });
    const mcpController = new AbortController();
    const mcpReceived = [];
    await runQueueWorker(mcpDb.queue("mcp-worker"), async (job) => {
      mcpReceived.push(job.payload);
      mcpController.abort();
    }, { signal: mcpController.signal });
    assert.deepEqual(mcpReceived, [{ cake: "strawberry" }]);
    await mcpDb.close();
  } finally {
    if (child.exitCode === null) {
      child.kill("SIGTERM");
      await new Promise((resolve) => child.once("exit", resolve));
    }
    await rm(directory, { recursive: true, force: true });
  }
});
