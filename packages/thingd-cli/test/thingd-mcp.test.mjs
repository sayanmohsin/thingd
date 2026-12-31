import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { ThingD } from "@thingd/sdk";
import { createThingdMcpServer } from "../dist/mcp/index.js";

test("lists thingd MCP tools", async () => {
  const { client, server } = await connectTestClient();

  const tools = await client.listTools();
  const toolNames = tools.tools.map((tool) => tool.name);

  assert.ok(toolNames.includes("thing_search"));
  assert.ok(toolNames.includes("thing_put"));
  assert.ok(toolNames.includes("thing_queue_push"));

  await client.close();
  await server.close();
});

test("stores and searches objects through MCP tools", async () => {
  const { client, server } = await connectTestClient();

  const putResult = await callJsonTool(client, "thing_put", {
    collection: "decisions",
    object: {
      id: "mcp-server",
      text: "Expose thingd through MCP.",
    },
  });
  const searchResult = await callJsonTool(client, "thing_search", {
    query: "MCP",
    collections: ["decisions"],
  });

  assert.equal(putResult.collection, "decisions");
  assert.equal(putResult.version, 1);
  assert.equal(searchResult[0].kind, "object");
  assert.equal(searchResult[0].id, "mcp-server");

  await client.close();
  await server.close();
});

test("creates and retrieves a handoff and searches only its supporting items", async () => {
  const { client, server } = await connectTestClient();
  try {
    const handoff = await callJsonTool(client, "thing_handoff_create", {
      handoff: {
        title: "Checkout",
        goal: "Support guests",
        current_state: "Payment pending",
        items: [{ id: "payment", title: "Payment notes", text: "Retry failed charges." }],
      },
    });
    assert.equal(handoff.format, "thingd-handoff/v1");
    const read = await callJsonTool(client, "thing_handoff_get", { id: handoff.id });
    assert.equal(read.goal, "Support guests");
    const hits = await callJsonTool(client, "thing_handoff_search", {
      id: handoff.id,
      query: "failed",
    });
    assert.equal(hits[0].id, "payment");
    assert.deepEqual(await callJsonTool(client, "thing_handoff_search", {
      id: handoff.id,
      query: "unrelated",
    }), []);
  } finally {
    await client.close();
    await server.close();
  }
});

test("Node handoff MCP accepts and rejects shared contract cases", async () => {
  const cases = JSON.parse(readFileSync(new URL("../../thingd/test/handoff-cases.json", import.meta.url), "utf8"));
  const { client, server } = await connectTestClient();
  try {
    for (const entry of cases) {
      const result = await client.callTool({ name: "thing_handoff_create", arguments: { handoff: entry.handoff } });
      assert.equal(!result.isError, entry.valid, JSON.stringify(entry.handoff));
    }
  } finally {
    await client.close();
    await server.close();
  }
});

test("handoff search centers matches and briefs identify shortened fields", async () => {
  const { client, server, db } = await connectTestClient();
  try {
    const created = await callJsonTool(client, "thing_handoff_create", { handoff: {
      title: "Long", goal: "😀".repeat(1001), current_state: "Ready",
      done: Array(6).fill("Finished"),
      items: [{ id: "note", title: "Evidence", text: "a".repeat(500) + " needle " + "b".repeat(400) }],
    } });
    const brief = await callJsonTool(client, "thing_handoff_get", { id: created.id });
    assert.deepEqual(brief.shortened_fields, ["done", "goal"]);
    assert.equal(brief.goal, "😀".repeat(1000));
    const hits = await callJsonTool(client, "thing_handoff_search", { id: created.id, query: "needle" });
    assert.ok(hits[0].excerpt.includes("needle"));
    assert.equal(hits[0].truncated, true);
    const invalid = await client.callTool({ name: "thing_handoff_create", arguments: {
      handoff: { title: "Too long", goal: "😀".repeat(12001), current_state: "Ready" },
    } });
    assert.equal(invalid.isError, true);
    for (const [goal, valid] of [["x".repeat(12000), true], ["x".repeat(12001), false]]) {
      const result = await client.callTool({ name: "thing_handoff_create", arguments: {
        handoff: { title: "Boundary", goal, current_state: "Ready" },
      } });
      assert.equal(!result.isError, valid);
    }
    const oversized = await client.callTool({ name: "thing_handoff_create", arguments: {
      handoff: { title: "Large", goal: "Goal", current_state: "Ready", done: Array(23).fill("x".repeat(12000)) },
    } });
    assert.equal(oversized.isError, true);
    await db.put("thingd_handoffs", {
      id: "corrupt", format: "thingd-handoff/v1", title: "Bad", goal: 42, current_state: "Ready",
    });
    const protectedWrite = await client.callTool({ name: "thing_put", arguments: {
      collection: "thingd_handoffs", object: { id: "corrupt" },
    } });
    assert.equal(protectedWrite.isError, true);
    const corrupt = await client.callTool({ name: "thing_handoff_get", arguments: { id: "corrupt" } });
    assert.equal(corrupt.isError, true);
  } finally {
    await client.close();
    await server.close();
    await db.close();
  }
});

test("handoff tools enforce read-only and collection restrictions", async () => {
  for (const hardening of [{ readOnly: true }, { collectionAllowlist: new Set(["other"]) }]) {
    const db = await ThingD.open(":memory:");
    const server = createThingdMcpServer(db, { hardening });
    const client = new Client({ name: "handoff-policy-test", version: "1" });
    const [a, b] = InMemoryTransport.createLinkedPair();
    await Promise.all([server.connect(b), client.connect(a)]);
    try {
      const created = await client.callTool({ name: "thing_handoff_create", arguments: {
        handoff: { title: "Test", goal: "Goal", current_state: "State" },
      } });
      assert.equal(created.isError, true);
      if (hardening.collectionAllowlist) {
        const read = await client.callTool({ name: "thing_handoff_get", arguments: { id: "any" } });
        assert.equal(read.isError, true);
      }
    } finally {
      await client.close();
      await server.close();
      await db.close();
    }
  }
});

test("writes audit events for MCP mutations", async () => {
  const { client, server } = await connectTestClient();

  await callJsonTool(client, "thing_put", {
    collection: "decisions",
    object: {
      id: "audit-events",
      text: "MCP writes append audit events.",
    },
    actor: "test-agent",
    source: "unit-test",
  });
  const events = await callJsonTool(client, "thing_events_list", {
    stream: "__thingd:mcp:audit",
  });

  assert.equal(events.length, 1);
  assert.equal(events[0].type, "mcp.objects.put");
  assert.equal(events[0].actor, "mcp-client");
  assert.equal(events[0].source, "thingd-mcp");
  assert.equal(events[0].reportedActor, "test-agent");
  assert.equal(events[0].reportedSource, "unit-test");
  assert.deepEqual(events[0].target, {
    collection: "decisions",
    id: "audit-events",
  });

  await client.close();
  await server.close();
});

test("pushes, claims, and acks queue jobs through MCP tools", async () => {
  const { client, server } = await connectTestClient();

  const pushed = await callJsonTool(client, "thing_queue_push", {
    queue: "embed",
    payload: {
      object: "decisions/mcp-server",
    },
    idempotencyKey: "embed:decisions/mcp-server:v1",
  });
  const claimed = await callJsonTool(client, "thing_queue_claim", {
    queue: "embed",
  });
  const acked = await callJsonTool(client, "thing_queue_ack", {
    queue: "embed",
    id: pushed.id,
  });

  assert.equal(claimed.id, pushed.id);
  assert.equal(claimed.status, "leased");
  assert.equal(acked.ok, true);
  assert.equal(acked.job.status, "completed");

  await client.close();
  await server.close();
});

test("collectionAllowlist scopes thing_search and thing_schema when collection is omitted", async () => {
  const db = await ThingD.open(":memory:");
  await db.put("public_notes", { id: "p1", text: "shared-keyword public" });
  await db.put("private_secrets", { id: "s1", text: "shared-keyword secret" });

  const server = createThingdMcpServer(db, {
    hardening: { collectionAllowlist: new Set(["public_notes"]) },
  });
  const client = new Client({ name: "thingd-mcp-allowlist-test", version: "0.1.0" });
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  await Promise.all([server.connect(serverTransport), client.connect(clientTransport)]);

  const hits = await callJsonTool(client, "thing_search", { query: "shared-keyword" });
  assert.equal(hits.length, 1);
  assert.equal(hits[0].collection, "public_notes");

  const schemas = await callJsonTool(client, "thing_schema", {});
  assert.equal(schemas.length, 1);
  assert.equal(schemas[0].name, "public_notes");
  assert.deepEqual(await callJsonTool(client, "thing_list_collections", {}), ["public_notes"]);

  const nlq = await client.callTool({ name: "thing_nlq", arguments: { question: "count notes" } });
  assert.equal(nlq.isError, true);

  await client.close();
  await server.close();
});

async function connectTestClient() {
  const db = await ThingD.open(":memory:");
  const server = createThingdMcpServer(db);
  const client = new Client({
    name: "thingd-mcp-test",
    version: "0.1.0",
  });
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();

  await Promise.all([server.connect(serverTransport), client.connect(clientTransport)]);

  return {
    client,
    server,
    db,
  };
}

async function callJsonTool(client, name, args) {
  const result = await client.callTool({
    name,
    arguments: args,
  });

  const text = result.content.find((part) => part.type === "text")?.text;
  assert.equal(typeof text, "string");

  return JSON.parse(text);
}
