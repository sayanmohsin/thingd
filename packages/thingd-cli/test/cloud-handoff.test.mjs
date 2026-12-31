import assert from "node:assert/strict";
import { Readable } from "node:stream";
import test from "node:test";
import { runCli } from "../dist/index.js";
import { prepareHandoffImport, portableHandoffSchema } from "@thingd/sdk";
import {
  cloudHandoffSelected,
  handoffLink,
  handoffRequest,
  resolveHandoffCloud,
} from "../dist/lib/cloud-handoff.js";

test("portable handoff preparation validates the shared contract and preserves provenance", () => {
  const portable = {
    format: "thingd-handoff/v1", revision: 1, id: "source", created_at: "time",
    handoff: { title: "Work", goal: "Continue", current_state: "Ready" },
  };
  assert.equal(portableHandoffSchema.parse(portable).id, "source");
  assert.match(prepareHandoffImport(portable).provenance.reference, /source revision 1/);
  const withProvenance = { ...portable, handoff: { ...portable.handoff, provenance: { source: "agent" } } };
  assert.equal(prepareHandoffImport(withProvenance).provenance.source, "agent");
  assert.throws(() => prepareHandoffImport({ ...portable, extra: true }));
});

test("handoff destination honors explicit local selection and never falls back", async () => {
  const config = { userToken: "secret" };
  const flags = { local: false };
  assert.equal(cloudHandoffSelected(flags, {}, config), true);
  assert.equal(cloudHandoffSelected({ ...flags, local: true }, {}, config), false);
  assert.equal(cloudHandoffSelected({ ...flags, path: "./db" }, {}, config), false);
  assert.equal(cloudHandoffSelected(flags, { THINGD_DRIVER: "native" }, config), false);
  assert.equal(cloudHandoffSelected(flags, { THINGD_CLOUD_TOKEN: "agent" }, null), true);
  assert.equal(cloudHandoffSelected(flags, {}, null), false);
  assert.throws(() => cloudHandoffSelected({ ...flags, driver: "cloud", url: "https://example.com" }, {}, config), /--url/);
  await assert.rejects(resolveHandoffCloud(config, {}), /Select a Cloud instance/);
  await assert.rejects(resolveHandoffCloud(null, { THINGD_CLOUD_TOKEN: "agent" }), /PROJECT/);
});

test("link validation and request errors do not disclose secrets", async () => {
  assert.throws(() => handoffLink("http://example.com/handoff-links/read/id/grant?token=secret", "read"));
  assert.throws(() => handoffLink("https://example.com/other?token=secret", "read"));
  const url = handoffLink("https://example.com/handoff-links/read/id/grant?token=secret", "read");
  await assert.rejects(handoffRequest(url, { token: "credential" }, async (_url, options) => {
    assert.equal(options.redirect, "error");
    throw new Error("secret credential");
  }), (error) => !/secret|credential/.test(error.message));
  await assert.rejects(handoffRequest(url, {}, async () => new Response("secret", { status: 409 })),
    (error) => /409/.test(error.message) && !/secret/.test(error.message));
});

test("legacy Cloud configs resolve and save the selected instance ID", async () => {
  const originalFetch = globalThis.fetch;
  let saved;
  globalThis.fetch = async (url, options) => {
    assert.equal(url, "https://cloud.example/projects/p/instances");
    assert.equal(options.headers.authorization, "Bearer owner");
    return Response.json({ instances: [{ id: "i", slug: "selected" }] });
  };
  try {
    const resolved = await resolveHandoffCloud({
      url: "https://cloud.example", userToken: "owner", projectId: "p", instanceSlug: "selected",
    }, {}, (config) => { saved = config; });
    assert.equal(resolved.root, "/projects/p/instances/i");
    assert.equal(saved.instanceId, "i");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("CLI sends scoped hosted requests and surfaces failures", async () => {
  const requests = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, options) => {
    const target = new URL(url);
    requests.push({ path: target.pathname + target.search, method: options.method,
      auth: options.headers.authorization, body: options.body });
    return target.pathname.includes("/missing")
      ? new Response("{}", { status: 503 })
      : Response.json({ id: "h", version: 2 });
  };
  const env = {
    THINGD_CLOUD_URL: "https://cloud.example",
    THINGD_CLOUD_TOKEN: "secret", THINGD_CLOUD_PROJECT: "p", THINGD_CLOUD_INSTANCE: "i",
  };
  const invoke = async (args, input = "") => {
    let out = "";
    let err = "";
    const code = await runCli(["handoff", ...args], {
      env, stdin: Readable.from([input]),
      stdout: { write: (chunk) => { out += chunk; } },
      stderr: { write: (chunk) => { err += chunk; } },
    });
    return { code, out, err };
  };
  try {
    assert.equal((await invoke(["create", "--file", "-"], '{"title":"T","goal":"G","current_state":"S"}')).code, 0);
    assert.equal((await invoke(["review", "h"])).code, 0);
    assert.equal((await invoke(["share", "h", "--version", "2", "--item", "a"])).code, 0);
    assert.equal((await invoke(["item", "h", "a", "--offset", "4", "--maxBytes", "256"])).code, 0);
    assert.equal((await invoke(["search", "h", "payment", "retry"])).code, 0);
    assert.equal((await invoke(["credentials", "issue", "--scopes", "read,write"])).code, 0);
    const count = requests.length;
    assert.equal((await invoke(["share", "h", "--version", "2", "--item"])).code, 1);
    assert.equal((await invoke(["share", "h", "--version", "2", "--itme", "a"])).code, 1);
    assert.equal(requests.length, count);
    const failed = await invoke(["get", "missing"]);
    assert.equal(failed.code, 1);
    assert.match(failed.err, /503/);
    assert.doesNotMatch(failed.err, /secret/);
    assert.equal(requests[0].path, "/projects/p/instances/i/handoffs");
    assert.equal(requests[0].auth, "Bearer secret");
    assert.deepEqual(JSON.parse(requests[2].body), { version: 2, mode: "authenticated", itemIds: ["a"] });
    assert.match(requests[3].path, /items\/a\?offset=4&maxBytes=256/);
    assert.deepEqual(JSON.parse(requests[4].body), { query: "payment retry" });
    assert.equal((await invoke(["history", "h", "--revision", "1"])).code, 0);
    assert.match(requests.at(-1).path, /draft-history\?revision=1/);
    assert.equal((await invoke(["history", "h", "--before", "12", "--limit", "5"])).code, 0);
    assert.match(requests.at(-1).path, /before=12/);
    assert.match(requests.at(-1).path, /limit=5/);
    assert.equal((await invoke(["update", "h", "--expected-revision", "2", "--file", "-"], '{"source":{"format":"markdown","text":"# Updated"}}')).code, 0);
    assert.match(requests.at(-1).path, /draft-revision/);
    assert.equal(JSON.parse(requests.at(-1).body).expectedRevision, 2);
    assert.equal((await invoke(["restore", "h", "--expected-revision", "2", "--revision", "1"])).code, 0);
    assert.deepEqual(JSON.parse(requests.at(-1).body), { expectedRevision: 2, revision: 1 });
  } finally {
    globalThis.fetch = originalFetch;
  }
});
