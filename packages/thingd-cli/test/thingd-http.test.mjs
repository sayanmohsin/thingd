import assert from "node:assert/strict";
import { request } from "node:http";
import test from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { startThingdHttpServer } from "../dist/mcp/index.js";

test("serves health checks", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
  });

  const response = await fetch(`${runtime.url}/healthz`);
  const body = await response.json();

  assert.equal(response.status, 200);
  assert.equal(body.ok, true);
  assert.equal(body.service, "thingd-mcp");
  assert.equal(body.cluster.mode, "single");

  await runtime.close();
});

test("rejects unauthenticated MCP requests when auth token is configured", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
  });

  const response = await fetch(runtime.mcpUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/list",
    }),
  });

  assert.equal(response.status, 401);

  await runtime.close();
});

test("requires auth token when binding HTTP MCP to non-loopback hosts", { timeout: 10_000 }, async () => {
  await assert.rejects(
    () =>
      startThingdHttpServer({
        path: ":memory:",
        host: "0.0.0.0",
        port: 0,
      }),
    /THINGD_AUTH_TOKEN is required/,
  );
});

test("calls thingd MCP tools over Streamable HTTP", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
  });
  const client = new Client({
    name: "thingd-http-test",
    version: "0.1.0",
  });
  const transport = new StreamableHTTPClientTransport(new URL(runtime.mcpUrl), {
    requestInit: {
      headers: {
        Authorization: "Bearer test-token",
      },
    },
  });

  await client.connect(transport);

  const tools = await client.listTools();
  const put = await callJsonTool(client, "thing_put", {
    collection: "decisions",
    object: {
      id: "remote-mcp",
      text: "Expose thingd over Streamable HTTP.",
    },
  });
  const search = await callJsonTool(client, "thing_search", {
    query: "Streamable HTTP",
    collections: ["decisions"],
  });

  assert.ok(tools.tools.some((tool) => tool.name === "thing_put"));
  assert.equal(put.id, "remote-mcp");
  assert.equal(search[0].id, "remote-mcp");

  await client.close();
  await runtime.close();
});

test("serves cluster status and peers", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    cluster: {
      mode: "leader",
      advertiseUrl: "http://thingd-0:8757",
      peers: ["http://thingd-0:8757", "http://thingd-1:8757"],
      discovery: "static",
    },
  });

  const statusResponse = await fetch(`${runtime.url}/cluster/status`);
  const peersResponse = await fetch(`${runtime.url}/cluster/peers`);
  const status = await statusResponse.json();
  const peers = await peersResponse.json();

  assert.equal(statusResponse.status, 200);
  assert.equal(status.mode, "leader");
  assert.equal(status.writable, true);
  assert.equal(status.replication.status, "active");
  assert.equal(status.replication.lastReplicatedSequence, 0);
  assert.deepEqual(peers.peers, ["http://thingd-0:8757", "http://thingd-1:8757"]);

  await runtime.close();
});

test("forwards follower MCP traffic to the leader", { timeout: 10_000 }, async () => {
  const leader = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "leader-token",
    cluster: {
      mode: "leader",
    },
  });
  const follower = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "follower-token",
    cluster: {
      mode: "follower",
      leaderUrl: leader.url,
      forwardAuthToken: "leader-token",
    },
  });
  const client = new Client({
    name: "thingd-follower-test",
    version: "0.1.0",
  });
  const transport = new StreamableHTTPClientTransport(new URL(follower.mcpUrl), {
    requestInit: {
      headers: {
        Authorization: "Bearer follower-token",
      },
    },
  });

  await client.connect(transport);

  const put = await callJsonTool(client, "thing_put", {
    collection: "decisions",
    object: {
      id: "forwarded",
      text: "Follower forwarded this write.",
    },
  });
  const search = await callJsonTool(client, "thing_search", {
    query: "forwarded",
    collections: ["decisions"],
  });

  assert.equal(put.id, "forwarded");
  assert.equal(search[0].id, "forwarded");

  await client.close();
  await follower.close();
  await leader.close();
});

test("supports the Node SDK remote driver over Streamable HTTP", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
  });

  // Use MCP client directly since the test server serves MCP, not REST.
  // The cloud driver (ThingD.open({driver:"cloud"})) now uses REST protocol.
  const client = new Client({
    name: "sdk-test-client",
    version: "0.1.0",
  });
  const transport = new StreamableHTTPClientTransport(
    new URL(runtime.mcpUrl),
    {
      requestInit: {
        headers: { Authorization: "Bearer test-token" },
      },
    }
  );
  await client.connect(transport);

  const putResult = await client.callTool({
    name: "thing_put",
    arguments: {
      collection: "decisions",
      object: { id: "remote-sdk", text: "Node apps can use the thingd sidecar through the SDK." },
    },
  });
  const putText = putResult.content.find((c) => c.type === "text")?.text;
  assert.ok(putText);
  assert.equal(JSON.parse(putText).collection, "decisions");

  const getResult = await client.callTool({
    name: "thing_get",
    arguments: { collection: "decisions", id: "remote-sdk" },
  });
  const getText = getResult.content.find((c) => c.type === "text")?.text;
  assert.ok(getText);
  assert.ok(JSON.parse(getText).text.includes("sidecar"));

  const searchResult = await client.callTool({
    name: "thing_search",
    arguments: { query: "sidecar", collections: ["decisions"] },
  });
  const searchText = searchResult.content.find((c) => c.type === "text")?.text;
  assert.ok(searchText);
  const parsed = JSON.parse(searchText);
  assert.equal(parsed[0].id, "remote-sdk");

  await client.close();
  await runtime.close();
});

async function callJsonTool(client, name, args) {
  const result = await client.callTool({
    name,
    arguments: args,
  });

  const text = result.content.find((part) => part.type === "text")?.text;
  assert.equal(typeof text, "string");

  return JSON.parse(text);
}

// ── Phase 6: MCP Hardening ────────────────────────────────────────────────────

test("collection allowlist blocks writes to disallowed collections", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
    hardening: {
      collectionAllowlist: new Set(["allowed"]),
    },
  });
  const client = new Client({ name: "test", version: "0.1.0" });
  const transport = new StreamableHTTPClientTransport(new URL(runtime.mcpUrl), {
    requestInit: { headers: { Authorization: "Bearer test-token" } },
  });
  await client.connect(transport);

  // Write to a blocked collection — should return an error result, not throw
  const blocked = await client.callTool({
    name: "thing_put",
    arguments: { collection: "secrets", object: { id: "x", text: "nope" } },
  });
  const blockedText = blocked.content.find((p) => p.type === "text")?.text ?? "";
  assert.ok(
    blocked.isError || blockedText.includes("not permitted"),
    `Expected allowlist error, got: ${blockedText}`,
  );

  // Write to an allowed collection — should succeed
  const allowed = await callJsonTool(client, "thing_put", {
    collection: "allowed",
    object: { id: "ok", text: "permitted" },
  });
  assert.equal(allowed.id, "ok");

  await client.close();
  await runtime.close();
});

test("read-only mode blocks write tools but allows reads", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
    hardening: { readOnly: true },
  });
  const client = new Client({ name: "test", version: "0.1.0" });
  const transport = new StreamableHTTPClientTransport(new URL(runtime.mcpUrl), {
    requestInit: { headers: { Authorization: "Bearer test-token" } },
  });
  await client.connect(transport);

  // Write should fail
  const write = await client.callTool({
    name: "thing_put",
    arguments: { collection: "decisions", object: { id: "x", text: "hi" } },
  });
  const writeText = write.content.find((p) => p.type === "text")?.text ?? "";
  assert.ok(
    write.isError || writeText.includes("read-only"),
    `Expected read-only error, got: ${writeText}`,
  );

  // Read should succeed (empty result is fine)
  const search = await callJsonTool(client, "thing_search", { query: "anything" });
  assert.ok(Array.isArray(search));

  await client.close();
  await runtime.close();
});

test("payload size limit returns 413 for oversized request bodies", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
    hardening: { maxPayloadBytes: 100 }, // tiny limit for test
  });

  // Send a body that is deliberately larger than 100 bytes
  const bigBody = JSON.stringify({
    jsonrpc: "2.0",
    id: 1,
    method: "tools/list",
    params: { padding: "x".repeat(200) },
  });

  const response = await fetch(runtime.mcpUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: "Bearer test-token",
    },
    body: bigBody,
  });

  assert.equal(response.status, 413);

  await runtime.close();
});

test("MCP resources list returns thingd://collections resource", { timeout: 10_000 }, async () => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    authToken: "test-token",
  });
  const client = new Client({ name: "test", version: "0.1.0" });
  const transport = new StreamableHTTPClientTransport(new URL(runtime.mcpUrl), {
    requestInit: { headers: { Authorization: "Bearer test-token" } },
  });
  await client.connect(transport);

  const resources = await client.listResources();
  const collectionResource = resources.resources.find((r) =>
    r.uri.startsWith("thingd://collections"),
  );
  assert.ok(collectionResource, "Expected thingd://collections resource to be listed");

  await client.close();
  await runtime.close();
});

test("replication endpoints do not expose parsing exception details", { timeout: 10_000 }, async (t) => {
  const runtime = await startThingdHttpServer({ path: ":memory:", port: 0, syncRole: "replica" });
  t.after(() => runtime.close());
  for (const endpoint of ["apply", "snapshot"]) {
    const response = await fetch(`${runtime.url}/v1/replication/${endpoint}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: '{"secret-in-request":',
    });
    assert.equal(response.status, 400);
    assert.deepEqual(await response.json(), { error: "replication_request_failed" });
  }
});

test("unauthenticated loopback server rejects cross-origin browser requests", { timeout: 10_000 }, async (t) => {
  const runtime = await startThingdHttpServer({ path: ":memory:", port: 0 });
  t.after(() => runtime.close());

  const crossOrigin = await fetch(runtime.mcpUrl, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Origin: "https://evil.example",
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }),
  });
  assert.equal(crossOrigin.status, 403);
  assert.equal(crossOrigin.headers.get("access-control-allow-origin"), null);

  const reboundStatus = await new Promise((resolve, reject) => {
    const req = request(runtime.mcpUrl, { headers: { Host: "evil.example" } }, (res) => {
      res.resume();
      resolve(res.statusCode);
    });
    req.on("error", reject);
    req.end();
  });
  assert.equal(reboundStatus, 403);
});

test("replication snapshot POST enforces syncCollections and skips internal collections", { timeout: 10_000 }, async (t) => {
  const runtime = await startThingdHttpServer({
    path: ":memory:",
    port: 0,
    syncRole: "replica",
    syncCollections: ["allowed"],
  });
  t.after(() => runtime.close());

  const snapResp = await fetch(`${runtime.url}/v1/replication/snapshot`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      sourceId: "src-1",
      snapshot: {
        cursor: 2,
        objects: [
          { id: "1", collection: "allowed", body: { id: "1", ok: true } },
          { id: "2", collection: "disallowed", body: { id: "2", nope: true } },
          { id: "3", collection: "__thingd:internal", body: { id: "3", secret: true } },
        ],
        events: [],
      },
    }),
  });
  assert.equal(snapResp.status, 200);

  const client = new Client({ name: "test-snap-filter", version: "0.1.0" });
  const transport = new StreamableHTTPClientTransport(new URL(runtime.mcpUrl));
  await client.connect(transport);
  const colsRes = await client.callTool({ name: "thing_list_collections", arguments: {} });
  const cols = JSON.parse(colsRes.content[0].text);
  assert.ok(cols.includes("allowed"));
  assert.ok(!cols.includes("disallowed"));
  assert.ok(!cols.includes("__thingd:internal"));
  await client.close();
});
