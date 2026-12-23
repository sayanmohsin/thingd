import { afterEach, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ThingD } from "@thingd/sdk";

const temporaryDirectories: string[] = [];

afterEach(async () => {
  await Promise.all(
    temporaryDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

test("Bun opens the native driver and persists objects across reopen", async () => {
  const directory = await mkdtemp(join(tmpdir(), "thingd-bun-native-"));
  temporaryDirectories.push(directory);
  const path = join(directory, "store");

  const first = await ThingD.open({ driver: "native", path });
  await first.put("runtime-checks", { id: "bun-native", runtime: "Bun 1.5" });
  await first.close();

  const reopened = await ThingD.open({ driver: "native", path });
  try {
    expect(await reopened.get("runtime-checks", "bun-native")).toMatchObject({
      id: "bun-native",
      runtime: "Bun 1.5",
    });
  } finally {
    await reopened.close();
  }
});
