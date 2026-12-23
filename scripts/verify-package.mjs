import { cp, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { chdir, cwd, env as processEnv } from "node:process";
import { parseArgs } from "node:util";
import { spawnSync } from "cross-spawn";

const rootDir = resolve(new URL("..", import.meta.url).pathname);
const packageDir = join(rootDir, "packages", "thingd");

const { values } = parseArgs({
  options: {
    keep: {
      type: "boolean",
      default: false,
    },
  },
});

// Use pnpm via cross-spawn for cross-platform compatibility.
// On Windows, pnpm is a .cmd file and needs special handling.
const run = (args, options = {}) => {
  const result = spawnSync("pnpm", args, {
    encoding: "utf8",
    stdio: "inherit",
    ...options,
  });
  if (result.status !== 0) {
    if (result.stderr) {
      console.error(result.stderr.toString());
    }
    if (result.error) {
      console.error(`Failed to run pnpm: ${result.error.message}`);
    }
    process.exit(result.status ?? 1);
  }
};

const runJson = (args, options = {}) => {
  const result = spawnSync("pnpm", args, {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    ...options,
  });
  if (result.status !== 0) {
    if (result.stderr) {
      console.error(result.stderr.toString());
    }
    if (result.error) {
      console.error(`Failed to run pnpm: ${result.error.message}`);
    }
    process.exit(result.status ?? 1);
  }
  const jsonStart = result.stdout.indexOf("{");
  if (jsonStart === -1) {
    throw new Error(`pnpm pack did not return JSON: ${result.stdout}`);
  }
  return JSON.parse(result.stdout.slice(jsonStart));
};

const tempDir = await mkdtemp(join(tmpdir(), "thingd-package-smoke-"));
const originalCwd = cwd();
const packageManagerEnv = {
  ...processEnv,
  npm_config_cache: join(tempDir, ".npm-cache"),
  pnpm_config_store_dir: join(tempDir, ".pnpm-store"),
};

try {
  // The optional native companion may not be published yet during a release
  // PR. Pack a temporary SDK copy without that dependency so pnpm never tries
  // to resolve the not-yet-published version from the registry.
  const packageStageDir = join(tempDir, "sdk-package");
  await mkdir(packageStageDir);
  const packageManifest = JSON.parse(await readFile(join(packageDir, "package.json"), "utf8"));
  delete packageManifest.optionalDependencies?.["@thingd/native"];
  delete packageManifest.scripts;
  await writeFile(join(packageStageDir, "package.json"), JSON.stringify(packageManifest, null, 2));
  await cp(join(packageDir, "dist"), join(packageStageDir, "dist"), { recursive: true });
  await cp(join(packageDir, "README.md"), join(packageStageDir, "README.md"));

  const packOutput = runJson(["pack", "--json", "--pack-destination", tempDir], {
    cwd: packageStageDir,
    env: packageManagerEnv,
  });
  const packedPackage = Array.isArray(packOutput) ? packOutput[0] : packOutput;
  const tarball = packedPackage.filename.startsWith("/")
    ? packedPackage.filename
    : join(tempDir, packedPackage.filename);

  await writeFile(
    join(tempDir, "package.json"),
    JSON.stringify(
      {
        private: true,
        type: "module",
      },
      null,
      2,
    ),
  );

  run(["add", tarball, "--ignore-scripts"], {
    cwd: tempDir,
    env: packageManagerEnv,
  });

  await writeFile(
    join(tempDir, "smoke.mjs"),
    `import assert from "node:assert/strict";
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open(":memory:");
await db.put("decisions", {
  id: "package-smoke",
  text: "The packed package can be installed and imported locally.",
});

await db.events.append("project:thingd", {
  type: "package.verified",
  text: "Local package smoke test passed.",
});

await db.queue("verify").push({
  object: "decisions/package-smoke",
});

const object = await db.get("decisions", "package-smoke");
const eventHits = await db.search("package smoke");
const job = await db.queue("verify").claim();
const acked = job ? await db.queue("verify").ack(job.id) : null;

assert.equal(object?.id, "package-smoke");
assert.ok(eventHits.some((hit) => hit.kind === "event"));
assert.equal(job?.payload.object, "decisions/package-smoke");
assert.equal(acked?.ok, true);
`,
  );

  chdir(tempDir);
  run(["node", "smoke.mjs"]);
  chdir(originalCwd);

  console.log(`Verified package tarball: ${tarball}`);
} finally {
  chdir(originalCwd);

  if (!values.keep) {
    await rm(tempDir, {
      recursive: true,
      force: true,
    });
  } else {
    console.log(`Kept smoke-test directory: ${tempDir}`);
  }
}
