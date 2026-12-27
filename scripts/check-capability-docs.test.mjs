import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { checkCapabilities, parseCatalog, reviewChanges } from "./check-capability-docs.mjs";

const ids = ["objects", "queues", "events", "links", "search", "vectors", "handoffs", "replication", "scheduling", "thingdb"];

function fixture(t, rows = ids.map((id) => `| \`${id}\` | Description | SDK | [Contract](contract.md) | — | Available |`)) {
  const root = mkdtempSync(path.join(tmpdir(), "thingd-capabilities-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.join(root, "docs"));
  writeFileSync(path.join(root, "docs/capabilities.md"), [
    "| ID | Capability | Interfaces | Contract | Guide | Availability |",
    "| --- | --- | --- | --- | --- | --- |",
    ...rows,
  ].join("\n"));
  writeFileSync(path.join(root, "docs/contract.md"), "Contract");
  return root;
}

test("validates catalog references and required capabilities", (t) => {
  assert.deepEqual(checkCapabilities(fixture(t)).errors, []);
  const root = fixture(t, [
    "| `objects` | Description | SDK | [Missing](missing.md) | — | Available |",
    "| `objects` | Description | SDK | [Contract](contract.md) | — | Available |",
    "| `new-feature` | Description | SDK | [Contract](contract.md) | — | Available |",
    "| invalid | Description | SDK | [Contract](contract.md) | — | Available |",
  ]);
  const errors = checkCapabilities(root).errors.join("\n");
  assert.match(errors, /missing or invalid contract/);
  assert.match(errors, /duplicate capability ID objects/);
  assert.match(errors, /invalid row/);
  assert.match(errors, /add source review paths for capability new-feature/);
  assert.match(errors, /missing required capability handoffs/);
});

test("flags duplicate documents and advises on relevant source changes", (t) => {
  const root = fixture(t);
  const body = "A shared paragraph. ".repeat(20);
  writeFileSync(path.join(root, "docs/one.md"), body);
  writeFileSync(path.join(root, "docs/two.md"), body);
  assert.match(checkCapabilities(root).warnings.join("\n"), /Possible duplicate documents/);
  const entries = parseCatalog("| ID | Capability | Interfaces | Contract | Guide | Availability |\n| --- | --- | --- | --- | --- | --- |\n| `handoffs` | Briefs | CLI | [Contract](contract.md) | — | Local |");
  const source = "packages/thingd/src/handoff.ts";
  assert.equal(reviewChanges(entries, [source]).length, 1);
  assert.deepEqual(reviewChanges(entries, [source, "docs/contract.md"]), []);
  assert.deepEqual(reviewChanges(entries, [source, "docs/capabilities.md"]), []);
});
