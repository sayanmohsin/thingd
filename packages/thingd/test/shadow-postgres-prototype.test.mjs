import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ThingD } from "../dist/index.js";

const nativeBinary = fileURLToPath(
  new URL("../../thingd-native/dist/thingd_native.node", import.meta.url)
);
const enabled = Boolean(
  process.env.THINGD_SHADOW_PG_SOCKET &&
    process.env.THINGD_SHADOW_PG_PORT &&
    process.env.THINGD_SHADOW_PG_DATABASE &&
    process.env.THINGD_SHADOW_PG_USER &&
    process.env.THINGD_SHADOW_PSQL &&
    existsSync(nativeBinary)
);

// Keep these historical checkpoint probes separate from the actual worker test below.
for (const encrypted of [false, true]) {
  test(`prototype: SDK ${encrypted ? "encrypted " : ""}checkpoint round trip through PostgreSQL`, {
    skip: !enabled,
  }, async () => {
    const root = await mkdtemp(join(tmpdir(), "thingd-sdk-shadow-probe-"));
    const checkpoint = join(root, "checkpoint");
    const restoredPath = join(root, "restored");
    let source;
    let restored;

    try {
      const encryption = encrypted ? { key: "42".repeat(32) } : undefined;
      source = await ThingD.open({ path: join(root, "source"), driver: "native", encryption });
      await source.put("notes", { id: "one", text: "before" });
      await source.events.append("audit", { type: "created", text: "before" });
      const job = await source.queue("jobs").push(
        { task: "work" },
        { idempotencyKey: "shadow-recovery-job-v1" }
      );
      await source.queue("leased").push({ task: "in progress" });
      const leased = await source.queue("leased").claim({ leaseMs: 3_600_000 });
      const link = await source.links.create("notes/one", "references", "audit/1");
      source.backupTo(checkpoint);
      await source.put("notes", { id: "one", text: "after" });

      const files = [];
      async function collect(directory) {
        for (const entry of await readdir(directory, { withFileTypes: true })) {
          const path = join(directory, entry.name);
          if (entry.isDirectory()) {
            await collect(path);
          } else {
            assert.ok(entry.isFile(), "checkpoint contains an unsupported entry");
            files.push({ name: relative(checkpoint, path), bytes: await readFile(path) });
          }
        }
      }
      await collect(checkpoint);
      assert.ok(files.length > 0);
      const inserts = files.map(({ name, bytes }) => {
        const encodedName = Buffer.from(name).toString("base64");
        const encodedBytes = bytes.toString("base64");
        return `INSERT INTO pg_temp.thingd_sdk_shadow_probe VALUES (convert_from(decode('${encodedName}', 'base64'), 'UTF8'), decode('${encodedBytes}', 'base64'));`;
      });
      const sql = [
        "BEGIN;",
        "CREATE TEMP TABLE thingd_sdk_shadow_probe (path text PRIMARY KEY, contents bytea NOT NULL);",
        ...inserts,
        "COMMIT;",
        "SELECT replace(encode(convert_to(path, 'UTF8'), 'base64'), E'\\n', ''), replace(encode(contents, 'base64'), E'\\n', '') FROM pg_temp.thingd_sdk_shadow_probe ORDER BY path;",
      ].join("\n");
      const output = execFileSync(
        process.env.THINGD_SHADOW_PSQL,
        ["-X", "-q", "-A", "-t", "-F", "|", "-v", "ON_ERROR_STOP=1"],
        {
          env: {
            ...process.env,
            PGHOST: process.env.THINGD_SHADOW_PG_SOCKET,
            PGPORT: process.env.THINGD_SHADOW_PG_PORT,
            PGDATABASE: process.env.THINGD_SHADOW_PG_DATABASE,
            PGUSER: process.env.THINGD_SHADOW_PG_USER,
          },
          input: sql,
          maxBuffer: 64 * 1024 * 1024,
          encoding: "utf8",
        }
      );

      const records = output.trim().split("\n");
      assert.equal(records.length, files.length);
      await mkdir(restoredPath);
      for (const record of records) {
        const [encodedName, encodedBytes] = record.split("|");
        const name = Buffer.from(encodedName, "base64").toString("utf8");
        const target = resolve(restoredPath, name);
        assert.ok(!isAbsolute(name) && target.startsWith(`${resolve(restoredPath)}${sep}`));
        await mkdir(dirname(target), { recursive: true });
        await writeFile(target, Buffer.from(encodedBytes, "base64"));
      }

      if (encrypted) {
        await assert.rejects(
          () => ThingD.open({ path: restoredPath, driver: "native" }),
          /encryption required/i
        );
      }
      restored = await ThingD.open({ path: restoredPath, driver: "native", encryption });
      assert.equal((await restored.get("notes", "one"))?.text, "before");
      assert.equal((await restored.events.list("audit")).length, 1);
      assert.equal((await restored.queue("jobs").list())[0]?.id, job.id);
      const recoveredDuplicate = await restored.queue("jobs").push(
        { task: "recovered duplicate" },
        { idempotencyKey: "shadow-recovery-job-v1" }
      );
      assert.equal(recoveredDuplicate.id, job.id);
      assert.equal((await restored.queue("jobs").list()).length, 1);
      assert.equal((await restored.queue("leased").list())[0]?.id, leased.id);
      assert.equal((await restored.queue("leased").list())[0]?.status, "leased");
      assert.equal((await restored.links.get(link.id))?.id, link.id);
    } finally {
      await restored?.close();
      await source?.close();
      await rm(root, { recursive: true, force: true });
    }
  });
}

for (const encrypted of [false, true]) {
  test(`SDK Shadow Mode ${encrypted ? "encrypted " : ""}syncs and restores through the public API`, {
    skip: !enabled,
  }, async () => {
    const root = await mkdtemp(join(tmpdir(), "thingd-sdk-shadow-mode-"));
    const sourcePath = join(root, "source");
    const restoredPath = join(root, "restored");
    const instanceId = `sdk-${process.pid}-${Date.now()}`;
    const url = new URL(
      `postgresql://${encodeURIComponent(process.env.THINGD_SHADOW_PG_USER)}` +
        `@localhost/${encodeURIComponent(process.env.THINGD_SHADOW_PG_DATABASE)}`
    );
    url.searchParams.set("host", process.env.THINGD_SHADOW_PG_SOCKET);
    url.searchParams.set("port", process.env.THINGD_SHADOW_PG_PORT);
    let source;
    let restored;
    const encryption = encrypted ? { key: "42".repeat(32) } : undefined;

    try {
      source = await ThingD.open({
        driver: "native",
        path: sourcePath,
        encryption,
        shadow: {
          provider: "postgres",
          connectionString: url.toString(),
          instanceId,
          pollIntervalMs: 10,
          maxBacklogBytes: 8 * 1024 * 1024,
        },
      });
      await source.put("notes", { id: "restored", text: "from shadow" });
      await source.put("notes", { id: "deleted-after-checkpoint", text: "remove me" });
      await source.putSchemaDocument({
        schemaJson: '{"collections":{"notes":{"type":"object"}}}',
        hash: "schema-hash-v1",
        updatedAt: "2026-01-01T00:00:00.000Z",
      });
      await source.recordMigration({
        id: "001-initial",
        hash: "migration-hash-v1",
        appliedAt: "2026-01-01T00:00:01.000Z",
      });
      await source.createIndex("notes", "text");
      await source.events.append("audit", { type: "created", text: "shadowed" });
      const job = await source.queue("jobs").push(
        { task: "work" },
        { idempotencyKey: "shadow-recovery-job-v1" }
      );
      const duplicateJob = await source.queue("jobs").push(
        { task: "duplicate" },
        { idempotencyKey: "shadow-recovery-job-v1" }
      );
      assert.equal(duplicateJob.id, job.id);
      await source.queue("leased").push({ task: "in progress" });
      const leased = await source.queue("leased").claim({ leaseMs: 3_600_000 });
      const link = await source.links.create("notes/restored", "references", "audit/1");
      await source.scheduler.schedule("shadow-recovery-schedule", {
        expression: "0 * * * *",
        payload: { kind: "recovery-probe" },
        handler: async () => {},
      });

      let status = await source.shadowStatus();
      const deadline = Date.now() + 15_000;
      while (
        (!status || status.state !== "ready" || BigInt(status.committedCursor ?? "0") < 1n) &&
        Date.now() < deadline
      ) {
        await delay(25);
        status = await source.shadowStatus();
      }
      assert.equal(status?.state, "ready");
      assert.ok(status?.instanceId?.startsWith(instanceId));
      assert.ok(status?.committedCursor);
      assert.equal(status?.unsyncedTailAtRisk, false);

      const checkpointCursor = BigInt(status?.committedCursor ?? "0");
      await source.put("notes", { id: "restored", text: "after checkpoint" });
      let catchUpDeadline = Date.now() + 15_000;
      while (
        (!status ||
          status.state !== "ready" ||
          BigInt(status.committedCursor ?? "0") <= checkpointCursor) &&
        Date.now() < catchUpDeadline
      ) {
        await delay(25);
        status = await source.shadowStatus();
      }
      assert.ok(BigInt(status?.committedCursor ?? "0") > checkpointCursor);
      assert.equal(status?.state, "ready");
      assert.equal(status?.unsyncedTailAtRisk, false);
      const updateCursor = BigInt(status?.committedCursor ?? "0");
      const deleted = await source.delete("notes", "deleted-after-checkpoint");
      assert.equal(deleted.deleted, true);
      assert.equal(await source.get("notes", "deleted-after-checkpoint"), null);
      catchUpDeadline = Date.now() + 15_000;
      while (
        (!status ||
          status.state !== "ready" ||
          BigInt(status.committedCursor ?? "0") <= updateCursor) &&
        Date.now() < catchUpDeadline
      ) {
        await delay(25);
        status = await source.shadowStatus();
      }
      assert.ok(BigInt(status?.committedCursor ?? "0") > updateCursor);
      assert.equal(status?.state, "ready");

      const recovery = await ThingD.restoreShadow({
        provider: "postgres",
        connectionString: url.toString(),
        instanceId,
        destination: restoredPath,
        backend: process.env.THINGD_STORAGE_BACKEND === "thingdb" ? "thingdb" : "rocksdb",
        encryptionKey: encryption?.key,
      });
      assert.equal(recovery.unsyncedTailAtRisk, true);
      assert.equal(recovery.restoredCursor, status?.committedCursor);
      restored = await ThingD.open({
        driver: "native",
        path: restoredPath,
        encryption,
      });
      assert.equal((await restored.get("notes", "restored"))?.text, "after checkpoint");
      assert.equal(await restored.get("notes", "deleted-after-checkpoint"), null);
      assert.equal((await restored.events.list("audit")).length, 1);
      assert.equal((await restored.queue("jobs").list())[0]?.id, job.id);
      const recoveredDuplicate = await restored.queue("jobs").push(
        { task: "recovered duplicate" },
        { idempotencyKey: "shadow-recovery-job-v1" }
      );
      assert.equal(recoveredDuplicate.id, job.id);
      assert.equal((await restored.queue("jobs").list()).length, 1);
      assert.equal((await restored.queue("leased").list())[0]?.id, leased.id);
      assert.equal((await restored.queue("leased").list())[0]?.status, "leased");
      assert.equal((await restored.links.get(link.id))?.id, link.id);
      assert.deepEqual(await restored.getSchemaDocument(), {
        schemaJson: '{"collections":{"notes":{"type":"object"}}}',
        hash: "schema-hash-v1",
        updatedAt: "2026-01-01T00:00:00.000Z",
      });
      assert.deepEqual(await restored.listMigrations(), [
        {
          id: "001-initial",
          hash: "migration-hash-v1",
          appliedAt: "2026-01-01T00:00:01.000Z",
        },
      ]);
      assert.deepEqual(await restored.listIndexes(), [["notes", "text"]]);
      const recoveredSchedule = await restored.scheduler.get("shadow-recovery-schedule");
      assert.equal(recoveredSchedule?.payload.kind, "recovery-probe");
      assert.equal(recoveredSchedule?.expression, "0 * * * *");
    } finally {
      await restored?.close();
      await source?.close();
      await rm(root, { recursive: true, force: true });
    }
  });
}
