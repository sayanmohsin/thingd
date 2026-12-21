import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { CloudThingStore } from "../packages/thingd/dist/index.js";

const binary = process.env.THINGD_TEST_SIDECAR;
if (!binary) {
  throw new Error("Set THINGD_TEST_SIDECAR to the built thingd-server binary.");
}

const directory = await mkdtemp(join(tmpdir(), "thingd-sidecar-contract-"));
const listener = createServer();
let server;
let client;
let serverErrors = "";

try {
  await new Promise((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, "127.0.0.1", resolve);
  });
  const port = listener.address().port;
  await new Promise((resolve, reject) => {
    listener.close((error) => (error ? reject(error) : resolve()));
  });

  const token = "local-sidecar-contract-test-token";
  server = spawn(binary, [], {
    env: {
      ...process.env,
      THINGD_HOST: "127.0.0.1",
      THINGD_PORT: String(port),
      THINGD_PATH: directory,
      THINGD_AUTH_TOKEN: token,
    },
    stdio: ["ignore", "ignore", "pipe"],
  });
  server.stderr.on("data", (chunk) => {
    serverErrors += chunk;
  });

  const url = `http://127.0.0.1:${port}`;
  let ready = false;
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (server.exitCode !== null) {
      throw new Error(`sidecar exited: ${serverErrors}`);
    }
    try {
      const response = await fetch(`${url}/ready`, {
        headers: { Authorization: `Bearer ${token}` },
      });
      if (response.ok) {
        ready = true;
        break;
      }
    } catch {
      // Wait for the listener to come up.
    }
    await delay(100);
  }
  assert.ok(ready, `sidecar did not start: ${serverErrors}`);

  client = await CloudThingStore.open({ url, authToken: token });
  const stored = await client.put("notes", { id: "one", text: "hello" });
  assert.equal(stored.text, "hello");
  assert.equal(stored.collection, "notes");
  assert.equal(typeof stored.version, "number");
  assert.equal(typeof stored.createdAt, "string");
  assert.deepEqual(await client.listObjects("notes"), [stored]);

  await client.put("notes", { id: "two", text: "another" });
  const sorted = await client.listObjects("notes", {
    sortBy: { field: "id", direction: "desc" },
  });
  assert.deepEqual(sorted.map((row) => row.id), ["two", "one"]);

  const event = await client.appendEvent("activity", { type: "created", text: "hello" });
  assert.equal(event.type, "created");
  assert.equal(event.stream, "activity");
  assert.equal(event.text, "hello");
  assert.equal(typeof event.sequence, "number");
  await client.appendEvent("activity", { type: "updated", text: "world" });
  const firstPage = await client.listEventsPage("activity", { limit: 1 });
  assert.equal(firstPage.hasMore, true);
  assert.ok(firstPage.nextCursor);
  assert.deepEqual(firstPage.events.map((row) => row.text), ["world"]);
  const nextPage = await client.listEventsPage("activity", {
    cursor: firstPage.nextCursor,
    limit: 1,
  });
  assert.equal(nextPage.hasMore, false);
  assert.deepEqual(nextPage.events.map((row) => row.text), ["hello"]);
  assert.equal(await client.claimJob("empty"), null);
  assert.deepEqual(await client.delete("notes", "one"), { deleted: true });
  assert.deepEqual(await client.delete("notes", "one"), { deleted: false });
  assert.deepEqual(await client.delete("notes", "two"), { deleted: true });
  assert.deepEqual(await client.listObjects("notes"), []);
  process.stdout.write("CloudThingStore real-sidecar contract passed\n");
} finally {
  await client?.close();
  if (server && server.exitCode === null && server.signalCode === null) {
    server.kill("SIGTERM");
    await new Promise((resolve) => server.once("exit", resolve));
  }
  await rm(directory, { recursive: true, force: true });
}
