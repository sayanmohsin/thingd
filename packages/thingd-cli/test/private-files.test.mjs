import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { replacePrivateFileSync, writePrivateFileSync } from "../dist/lib/private-files.js";

test("sensitive files are private and output does not follow symlinks", { skip: process.platform === "win32" }, () => {
  const directory = mkdtempSync(join(tmpdir(), "thingd-private-test-"));
  try {
    const target = join(directory, "target");
    const link = join(directory, "link");
    writeFileSync(target, "original", { mode: 0o644 });
    symlinkSync(target, link);
    assert.throws(() => writePrivateFileSync(link, "changed"));
    assert.equal(readFileSync(target, "utf8"), "original");
    writePrivateFileSync(target, "private");
    assert.equal(statSync(target).mode & 0o777, 0o600);
    replacePrivateFileSync(target, "replacement");
    assert.equal(readFileSync(target, "utf8"), "replacement");
    assert.equal(statSync(target).mode & 0o777, 0o600);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
