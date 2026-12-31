import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const binary = process.env.THINGD_SERVER_BIN;

test("independent clients receive and replay a shared server feed", { skip: !binary, timeout: 30000 }, async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "thingd-changes-"));
  const probe = createServer();
  probe.listen(0, "127.0.0.1");
  await once(probe, "listening");
  const port = probe.address().port;
  await new Promise((resolve) => probe.close(resolve));
  const token = "local-test-subscription-token";
  const server = spawn(binary, [], {
    env: {
      ...process.env, THINGD_HOST: "127.0.0.1", THINGD_PORT: String(port),
      THINGD_PATH: join(dir, "db"), THINGD_AUTH_TOKEN: token,
      THINGD_CHANGE_RETENTION_GROUPS: "10",
    },
    stdio: "ignore",
  });
  const children = [];
  t.after(async () => {
    for (const child of children) child.kill();
    server.kill();
    await rm(dir, { recursive: true, force: true });
  });
  const base = "http://127.0.0.1:" + port + "/v1";
  let ready = false;
  for (let attempt = 0; attempt < 100; attempt++) {
    try {
      ready = (await fetch(base + "/health", { headers: { authorization: "Bearer " + token } })).ok;
    } catch {}
    if (ready) break;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.ok(ready, "server started");
  const code = `
    import { subscribeHttpChanges } from ${JSON.stringify(new URL("../dist/change-subscription.js", import.meta.url).href)};
    const { BASE, TOKEN, CURSOR } = process.env;
    for await (const frame of subscribeHttpChanges(BASE, {
      stream: "test-stream", ...(CURSOR ? { cursor: JSON.parse(CURSOR) } : {})
    }, { authorization: "Bearer " + TOKEN })) {
      process.send(frame);
      if (frame.type === "changes") process.exit(0);
    }
  `;
  function subscriber(cursor) {
    const child = spawn(process.execPath, ["--input-type=module", "-e", code], {
      env: { ...process.env, BASE: base, TOKEN: token, CURSOR: cursor ? JSON.stringify(cursor) : "" },
      stdio: ["ignore", "ignore", "inherit", "ipc"],
    });
    children.push(child);
    return child;
  }
  const first = subscriber();
  const second = subscriber();
  const [[a], [b]] = await Promise.all([once(first, "message"), once(second, "message")]);
  assert.equal(a.type, "checkpoint");
  assert.deepEqual(a.cursor, b.cursor);
  const deliveries = Promise.all([once(first, "message"), once(second, "message")]);
  let response;
  for (let attempt = 0; attempt < 100; attempt++) {
    response = await fetch(base + "/events/test-stream", {
      method: "POST", headers: { authorization: "Bearer " + token, "content-type": "application/json" },
      body: JSON.stringify({ type: "created", value: 1 }),
    });
    if (response.status !== 503) break;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.ok(response.ok, "append returned " + response.status + " " + await response.text());
  const [[one], [two]] = await deliveries;
  assert.deepEqual(one, two);
  const replay = subscriber(a.cursor);
  const received = await new Promise((resolve, reject) => {
    const frames = [];
    replay.on("message", (frame) => {
      frames.push(frame);
      if (frame.type === "changes") resolve(frames);
    });
    replay.once("error", reject);
  });
  assert.equal(received[1].type, "changes");
  assert.deepEqual(received[1].group, one.group);
});
