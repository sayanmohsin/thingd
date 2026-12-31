import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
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
  writeFileSync(path.join(root, "docs/architecture.md"), "Architecture");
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
  rmSync(path.join(root, "docs/architecture.md"));
  assert.match(checkCapabilities(root).errors.join("\n"), /Missing docs\/architecture\.md/);
  rmSync(path.join(root, "docs/capabilities.md"));
  assert.deepEqual(checkCapabilities(root).errors, ["Missing docs/architecture.md", "Missing docs/capabilities.md"]);
});

test("flags duplicate documents and advises on relevant source changes", (t) => {
  const root = fixture(t);
  const body = "A shared paragraph. ".repeat(20);
  writeFileSync(path.join(root, "docs/one.md"), body);
  writeFileSync(path.join(root, "docs/two.md"), body);
  assert.match(checkCapabilities(root).warnings.join("\n"), /Possible duplicate documents/);
  const entries = parseCatalog("| ID | Capability | Interfaces | Contract | Guide | Availability |\n| --- | --- | --- | --- | --- | --- |\n| `handoffs` | Briefs | CLI | [Contract](contract.md) | — | Local |");
  const source = "packages/thingd/src/handoff.ts";
  assert.equal(reviewChanges(entries, [source]).length, 2);
  assert.equal(reviewChanges(entries, [source, "docs/contract.md"]).length, 1);
  assert.equal(reviewChanges(entries, [source, "docs/capabilities.md"]).length, 1);
  assert.deepEqual(reviewChanges(entries, [source, "docs/contract.md", "docs/architecture.md"]), []);
});

test("advises on architecture sources without requiring unrelated doc changes", () => {
  for (const file of ["crates/thingd/src/store.rs", "packages/thingd-client/src/index.ts", "bindings/go/thingdb.go", "deploy/docker-compose.yml", "Cargo.toml"]) {
    assert.match(reviewChanges([], [file]).join("\n"), /docs\/architecture\.md: review architecture/);
    assert.deepEqual(reviewChanges([], [file, "docs/architecture.md"]), []);
  }
  assert.deepEqual(reviewChanges([], ["docs/faq.md", "tests/integration.test.mjs"]), []);
});

test("deployment examples use published images and sidecar proxy routes", () => {
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  const read = (file) => readFileSync(path.join(root, file), "utf8");
  const release = read(".github/workflows/release.yml");
  const image = release.match(/&& '(\S+):latest' \|\| ''/)?.[1];
  assert.ok(image, "release workflow must declare a latest image tag");
  assert.ok(
    release.includes(`retry != 'true' && '${image}:latest'`),
    "manual retries must leave the latest image tag unchanged"
  );
  for (const file of ["deploy/kubernetes/sidecar.yaml", "deploy/kubernetes/leader-follower.yaml"]) {
    const thingdImages = [...read(file).matchAll(/^\s*- name: thingd\s*\n\s*image:\s*(\S+)/gm)]
      .map((match) => match[1]);
    assert.ok(thingdImages.length, `${file} must contain a Thingd image`);
    assert.ok(thingdImages.every((entry) => entry === `${image}:latest`), `${file} must use the published image`);
  }
  const server = read("crates/thingd-server/src/server.rs");
  const proxy = read("deploy/proxy/Caddyfile");
  for (const [matcher, route] of [["mcp", "/mcp"], ["health", "/healthz"]]) {
    assert.ok(server.includes(`.route("${route}"`), `sidecar must expose ${route}`);
    assert.match(proxy, new RegExp(`@${matcher}\\s*\\{\\s*path\\s+${route}\\s*\\}`));
    assert.match(proxy, new RegExp(`reverse_proxy\\s+@${matcher}\\s+thingd-leader:8757`));
  }
});
