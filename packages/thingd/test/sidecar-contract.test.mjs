import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { CloudThingStore } from "../dist/index.js";

const binary = process.env.THINGD_TEST_SIDECAR;

test("CloudThingStore interoperates with a real Rust sidecar", { skip: !binary, timeout: 60_000 }, async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "thingd-sidecar-contract-"));
  const listener = createServer();
  await new Promise((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, "127.0.0.1", resolve);
  });
  const port = listener.address().port;
  await new Promise((resolve, reject) => listener.close((error) => error ? reject(error) : resolve()));
  const token = "local-sidecar-contract-test-token";
  const server = spawn(binary, [], {
    env: { ...process.env, THINGD_HOST: "127.0.0.1", THINGD_PORT: String(port), THINGD_PATH: directory, THINGD_AUTH_TOKEN: token },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let errors = "";
  server.stderr.on("data", (chunk) => { errors += chunk; });
  t.after(async () => {
    if (server.exitCode === null && server.signalCode === null) {
      server.kill("SIGTERM");
      await new Promise((resolve) => server.once("exit", resolve));
    }
    await rm(directory, { recursive: true, force: true });
  });
  const url = `http://127.0.0.1:${port}`;
  let ready = false;
  for (let attempt = 0; attempt < 200; attempt++) {
    if (server.exitCode !== null) { throw new Error(`sidecar exited: ${errors}`); }
    try {
      const response = await fetch(`${url}/ready`, { headers: { Authorization: `Bearer ${token}` } });
      if (response.ok) { ready = true; break; }
    } catch { /* Wait for the listener. */ }
    await delay(100);
  }
  assert.ok(ready, `sidecar did not start: ${errors}`);
  const client = await CloudThingStore.open({ url, authToken: token });
  t.after(() => client.close());
  const stored = await client.put("notes", { id: "one", text: "hello" });
  assert.equal(stored.text, "hello");
  assert.equal(stored.collection, "notes");
  assert.equal(typeof stored.version, "number");
  assert.equal(typeof stored.createdAt, "string");
  assert.deepEqual(await client.listObjects("notes"), [stored]);
  await client.put("notes", { id: "two", text: "another" });
  const sorted = await client.listObjects("notes", { sortBy: { field: "id", direction: "desc" } });
  assert.deepEqual(sorted.map((row) => row.id), ["two", "one"]);
  const event = await client.appendEvent("activity", { type: "created", text: "hello" });
  assert.equal(event.type, "created");
  assert.equal(event.stream, "activity");
  assert.equal(event.text, "hello");
  assert.equal(typeof event.sequence, "number");
  assert.equal(await client.claimJob("empty"), null);
  assert.deepEqual(await client.delete("notes", "one"), { deleted: true });
  assert.deepEqual(await client.delete("notes", "one"), { deleted: false });
  assert.deepEqual(await client.delete("notes", "two"), { deleted: true });
  assert.deepEqual(await client.listObjects("notes"), []);
});
