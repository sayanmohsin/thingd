import assert from "node:assert/strict";
import test from "node:test";
import { registerThingdTools, ThingD, validateCredentialUrl } from "../dist/index.js";

test("credential URLs require TLS outside loopback", () => {
  for (const url of ["https://example.com", "http://localhost:8757", "http://127.2.3.4", "http://[::1]"]) {
    assert.doesNotThrow(() => validateCredentialUrl(url, true));
  }
  for (const url of ["http://example.com", "http://127.example.com", "https://user:pass@example.com", "ftp://localhost"]) {
    assert.throws(() => validateCredentialUrl(url, true));
  }
  assert.doesNotThrow(() => validateCredentialUrl("http://example.com", false));
});

test("MCP enforces collection and read-only restrictions", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    await db.put("public", { id: "one" });
    await db.put("private", { id: "two" });
    const tools = new Map();
    registerThingdTools({ registerTool: (name, _schema, handler) => tools.set(name, handler) }, db, {
      hardening: { collectionAllowlist: new Set(["public"]), readOnly: true },
    });
    for (const [name, input] of [
      ["thing_objects_get_batch", { collection: "private", ids: ["two"] }],
      ["thing_count_objects_in_collection", { collection: "private" }],
      ["thing_create_index", { collection: "public", field: "name" }],
      ["thing_delete_index", { collection: "public", field: "name" }],
    ]) {
      await assert.rejects(() => tools.get(name)(input));
    }
    const count = await tools.get("thing_count_objects")({});
    assert.equal(JSON.parse(count.content[0].text), 1);
  } finally {
    await db.close();
  }
});

test("MCP audit keeps reported labels separate from configured identity", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const tools = new Map();
    registerThingdTools({ registerTool: (name, _schema, handler) => tools.set(name, handler) }, db, {
      audit: { actor: "service", source: "local" },
    });
    await tools.get("thing_put")({
      collection: "notes", object: { id: "one" }, actor: "admin", source: "claimed",
    });
    const [event] = await db.events.list("__thingd:mcp:audit");
    assert.equal(event.actor, "service");
    assert.equal(event.source, "local");
    assert.equal(event.reportedActor, "admin");
    assert.equal(event.reportedSource, "claimed");
  } finally {
    await db.close();
  }
});
