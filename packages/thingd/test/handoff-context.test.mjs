import assert from "node:assert/strict";
import test from "node:test";
import {
  ThingD,
  createHandoff,
  createHandoffContext,
  exportHandoffContext,
  importHandoffContext,
  listHandoffRevisions,
  listHandoffs,
  normalizeHandoffContext,
  readHandoffContext,
  registerThingdTools,
  renderHandoffContext,
  updateHandoffContext,
} from "../dist/index.js";

test("generic MCP writes cannot alter handoff heads or history", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const tools = new Map();
    registerThingdTools({ registerTool: (name, _schema, handler) => tools.set(name, handler) }, db);
    const first = await createHandoffContext(db, { fields: { title: "Protected" } });
    for (const [name, input] of [
      ["thing_put", { collection: "thingd_handoffs", object: { id: first.id } }],
      ["thing_delete", { collection: "thingd_handoffs", id: first.id }],
      ["thing_objects_put_batch", { collection: "thingd_handoffs", objects: [{ id: first.id }] }],
      ["thing_objects_delete_batch", { collection: "thingd_handoffs", ids: [first.id] }],
      ["thing_atomic_write", { deletes: [{ key: { collection: "thingd_handoffs", id: first.id }, expectedVersion: 1 }] }],
    ]) {
      await assert.rejects(() => tools.get(name)(input), /protected handoff collection/);
    }
    assert.equal((await readHandoffContext(db, first.id, 1)).revision, 1);
  } finally {
    await db.close();
  }
});

test("handoff preserves source, resolves fields and restores revisions", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const source = { format: "markdown", text: "# Checkout\n\n## Goal\nPay\n\n## Next steps\n- Test 🧪" };
    const first = await createHandoffContext(db, { fields: { goal: "Ship" }, source });
    assert.equal(first.fields.goal, "Ship");
    assert.deepEqual(first.conflicts, ["goal"]);
    assert.deepEqual(first.source, source);
    assert.match(renderHandoffContext(first), /Test 🧪/);
    await updateHandoffContext(db, first.id, 1, { source: { format: "text", text: "Working" } });
    await assert.rejects(() => updateHandoffContext(db, first.id, 1, { fields: { title: "Stale" } }), /conflict/);
    const restored = await updateHandoffContext(db, first.id, 2, 1, true);
    assert.equal(restored.revision, 3);
    assert.deepEqual(restored.source, source);
    assert.equal((await readHandoffContext(db, first.id, 2)).revision, 2);
    assert.equal((await listHandoffRevisions(db, first.id)).length, 3);
    assert.equal((await listHandoffs(db)).length, 1);
    const imported = await importHandoffContext(db, exportHandoffContext(restored));
    assert.notEqual(imported.id, first.id);
    assert.deepEqual(imported.source, source);
  } finally {
    await db.close();
  }
});

test("the default brief exposes unrecognized source and rejects duplicate item IDs", () => {
  const source = { format: "markdown", text: "# Project\n\n## Goal\nShip\n\n## Critical warning\nDelete nothing" };
  const normalized = normalizeHandoffContext({ source });
  assert.match(renderHandoffContext({ format: "thingd-handoff/v2", id: "test", revision: 1, ...normalized }), /Delete nothing/);
  assert.throws(() => normalizeHandoffContext({ fields: {
    items: [{ id: "same", title: "One", text: "One" }, { id: "same", title: "Two", text: "Two" }],
  } }), /unique/);
});

test("markdown headings handle long whitespace without losing content", () => {
  const source = { format: "markdown", text: `# Project\n## Goal\nShip\n## ${" ".repeat(11900)}Unknown` };
  const normalized = normalizeHandoffContext({ source });
  assert.equal(normalized.fields.title, "Project");
  assert.equal(normalized.fields.goal, "Ship");
  assert.deepEqual(normalized.source, source);
});

test("concurrent updates preserve a single revision", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const first = await createHandoffContext(db, { source: { format: "text", text: "Original" } });
    const results = await Promise.allSettled([
      updateHandoffContext(db, first.id, 1, { source: { format: "text", text: "One" } }),
      updateHandoffContext(db, first.id, 1, { source: { format: "text", text: "Two" } }),
    ]);
    assert.equal(results.filter((r) => r.status === "fulfilled").length, 1);
    assert.equal(results.filter((r) => r.status === "rejected").length, 1);
    assert.equal((await readHandoffContext(db, first.id)).revision, 2);
    assert.equal((await listHandoffRevisions(db, first.id)).length, 2);
  } finally {
    await db.close();
  }
});

test("a failed atomic update leaves the handoff and history intact", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const first = await createHandoffContext(db, { source: { format: "text", text: "Original" } });
    const failingStore = new Proxy(db, {
      get(target, key) {
        if (key === "atomicWrite") {
          return async () => { throw new Error("simulated storage failure"); };
        }
        const value = Reflect.get(target, key, target);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
    await assert.rejects(() => updateHandoffContext(failingStore, first.id, 1, {
      source: { format: "text", text: "Updated" },
    }), /simulated storage failure/);
    assert.equal((await readHandoffContext(db, first.id)).revision, 1);
    assert.equal((await listHandoffRevisions(db, first.id)).length, 1);
  } finally {
    await db.close();
  }
});

test("legacy handoffs migrate atomically on update", async () => {
  const db = await ThingD.open({ driver: "memory" });
  try {
    const old = await createHandoff(db, {
      title: "Legacy", goal: "Ship", current_state: "Ready", next_steps: ["Verify"],
    });
    const updated = await updateHandoffContext(db, old.id, 1, { fields: { title: "Updated" } });
    assert.equal(updated.id, old.id);
    assert.equal(updated.revision, 2);
    const restored = await updateHandoffContext(db, old.id, 2, 1, true);
    assert.deepEqual(restored.fields.next_steps, ["Verify"]);
    assert.equal(restored.revision, 3);
  } finally {
    await db.close();
  }
});
