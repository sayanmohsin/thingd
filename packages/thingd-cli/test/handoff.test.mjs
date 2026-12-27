import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { runCli } from "../dist/index.js";

const nativePath = fileURLToPath(new URL("../../thingd-native/dist/thingd_native.node", import.meta.url));

test("local handoff survives CLI reopen and supports Markdown and search", {
  skip: !existsSync(nativePath),
}, async () => {
  const dir = await mkdtemp(join(tmpdir(), "thingd-handoff-"));
  const file = join(dir, "handoff.json");
  const path = join(dir, "db");
  const invoke = async (args, stdin = "") => {
    let output = "";
    let error = "";
    const code = await runCli([...args, "--path", path, "--driver", "native"], {
      env: { THINGD_NATIVE_PATH: nativePath },
      stdin: Readable.from([stdin]),
      stdout: { write: (chunk) => { output += chunk; } },
      stderr: { write: (chunk) => { error += chunk; } },
    });
    assert.equal(code, 0, error);
    return output;
  };
  try {
    await writeFile(file, JSON.stringify({
      title: "Checkout", goal: "Guest checkout", current_state: "Pending",
      items: [{ id: "payment", title: "Payment", text: "Retry failures" }],
    }));
    const created = JSON.parse(await invoke(["handoff", "create", "--file", file]));
    assert.equal(JSON.parse(await invoke(["handoff", "get", created.id])).title, "Checkout");
    assert.match(await invoke(["handoff", "get", created.id, "--markdown"]), /## Goal/);
    assert.equal(JSON.parse(await invoke(["handoff", "search", created.id, "failures"]))[0].id, "payment");
    const brief = JSON.parse(await invoke(["handoff", "get", created.id]));
    assert.equal(brief.items[0].text, undefined);
    const item = JSON.parse(await invoke(["handoff", "get", created.id, "--item", "payment"]));
    assert.equal(item.text, "Retry failures");
    const exported = await invoke(["handoff", "export", created.id]);
    const imported = JSON.parse(await invoke(["handoff", "import", "--file", "-"], exported));
    assert.equal(imported.title, "Checkout");
    assert.notEqual(imported.id, created.id);
    assert.equal(JSON.parse(await invoke(["handoff", "list"])).length, 2);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
