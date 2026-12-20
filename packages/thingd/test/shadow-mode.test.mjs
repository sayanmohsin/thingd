import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
import { ThingD } from "../dist/index.js";

test("in-memory store reports no PostgreSQL shadow and rejects shadow configuration", async () => {
  const db = await ThingD.open({ driver: "memory" });
  assert.equal(await db.shadowStatus(), null);
  await db.close();

  await assert.rejects(
    ThingD.open({
      driver: "native",
      path: ":memory:",
      shadow: {
        provider: "postgres",
        connectionString: "postgresql://localhost/thingd",
        instanceId: "test",
      },
    }),
    /requires durable native storage/
  );
});

test("remote drivers reject a local PostgreSQL shadow configuration", async () => {
  await assert.rejects(
    ThingD.open({
      driver: "cloud",
      path: "https://example.invalid",
      shadow: {
        provider: "postgres",
        connectionString: "postgresql://localhost/thingd",
        instanceId: "test",
      },
    }),
    /only supported by the native persistent driver/
  );
});

test("local writes continue and status warns while PostgreSQL is unavailable", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "thingd-shadow-outage-"));
  let db;
  const connectionString = "postgresql://shadow-secret@127.0.0.1:1/thingd";

  try {
    try {
      db = await ThingD.open({
        driver: "native",
        path: join(root, "local"),
        shadow: {
          provider: "postgres",
          connectionString,
          instanceId: `outage-${process.pid}-${Date.now()}`,
          pollIntervalMs: 10,
          maxBacklogBytes: 128,
        },
      });
    } catch (error) {
      if (String(error).includes("The native thingd driver is not available")) {
        t.skip("native Thingd addon is unavailable");
        return;
      }
      throw error;
    }
    await db.put("notes", { id: "during-outage", text: "local write survived" });
    await db.put("notes", { id: "after-backlog-cap", text: "local writes still continue" });

    let status = await db.shadowStatus();
    const deadline = Date.now() + 10_000;
    while (status?.state !== "degraded" && Date.now() < deadline) {
      await delay(25);
      status = await db.shadowStatus();
    }

    assert.equal(status?.state, "degraded");
    assert.equal(status?.unsyncedTailAtRisk, true);
    assert.doesNotMatch(status?.lastError ?? "", /shadow-secret|127\.0\.0\.1/);
    assert.equal((await db.get("notes", "during-outage"))?.text, "local write survived");
    assert.equal((await db.get("notes", "after-backlog-cap"))?.text, "local writes still continue");
  } finally {
    await db?.close();
    await rm(root, { recursive: true, force: true });
  }
});
