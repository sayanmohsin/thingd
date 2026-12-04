import fs from "node:fs";
import { join, resolve } from "node:path";
import { cwd } from "node:process";
import { tmpdir } from "node:os";
import { spawnSync } from "cross-spawn";
import { parsePackMetadata, publishPackages, validatePublishManifest } from "./publish-manifest.mjs";

const rootDir = resolve(cwd());
const requiredNativePrebuilds = Number.parseInt(process.env.REQUIRED_NATIVE_PREBUILDS ?? "1", 10);
const expectedVersion = process.env.RELEASE_VERSION ?? JSON.parse(fs.readFileSync(join(rootDir, "package.json"), "utf8")).version;

function pack(packageDir) {
  const result = spawnSync("npm", ["pack", "--json", "--ignore-scripts"], {
    cwd: join(rootDir, packageDir),
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });

  if (result.status !== 0) {
    throw new Error(result.stderr || `pnpm pack failed for ${packageDir}`);
  }

  const pkg = publishPackages.find(({ path: packagePath }) => packagePath === packageDir);
  const metadata = parsePackMetadata(result.stdout, pkg?.name ?? packageDir);
  const tarball = join(rootDir, packageDir, metadata.filename);
  const manifest = JSON.parse(
    spawnSync("tar", ["-xOf", tarball, "package/package.json"], { encoding: "utf8" }).stdout,
  );
  return {
    files: new Set(metadata.files.map(({ path }) => path)),
    manifest,
    tarball,
  };
}

function assertFiles(packageName, files, requiredFiles) {
  for (const file of requiredFiles) {
    if (!files.has(file)) {
      throw new Error(`${packageName} tarball is missing ${file}`);
    }
  }
}

const packed = new Map(publishPackages.map((pkg) => [pkg.name, { ...pkg, ...pack(pkg.path) }]));

for (const pkg of publishPackages) {
  const artifact = packed.get(pkg.name);
  const errors = validatePublishManifest(artifact.manifest, expectedVersion);
  if (errors.length > 0) {
    throw new Error(`${pkg.name} publish manifest is invalid:\n- ${errors.join("\n- ")}`);
  }
}

const sdkFiles = packed.get("@thingd/sdk").files;
assertFiles("@thingd/sdk", sdkFiles, [
  "dist/index.js",
  "dist/index.d.ts",
  "dist/client/index.js",
  "dist/memory/index.js",
  "dist/types/index.js",
]);

const cliPackage = packed.get("@thingd/cli");
assertFiles("@thingd/cli", cliPackage.files, ["dist/index.js"]);
if (cliPackage.manifest.bin?.thingd?.replace(/^\.\//, "") !== "dist/index.js") {
  throw new Error("@thingd/cli tarball is missing the thingd executable mapping");
}

const nativeFiles = packed.get("@thingd/native").files;
assertFiles("@thingd/native", nativeFiles, ["index.js", "index.d.ts"]);
const nativePrebuilds = [...nativeFiles].filter(
  (file) => file.startsWith("prebuilds/") && file.endsWith("/thingd_native.node"),
);
if (nativePrebuilds.length < requiredNativePrebuilds) {
  throw new Error(
    `@thingd/native tarball contains ${nativePrebuilds.length} prebuild(s); expected at least ${requiredNativePrebuilds}`,
  );
}

const thingdbPackage = packed.get("@thingd/thingdb");
assertFiles("@thingd/thingdb", thingdbPackage.files, ["index.js", "index.d.ts", "README.md"]);
const thingdbPrebuilds = [...thingdbPackage.files].filter(
  (file) => file.startsWith("prebuilds/") && file.endsWith("/thingdb_node.node"),
);
if (thingdbPrebuilds.length < requiredNativePrebuilds) {
  throw new Error(
    `@thingd/thingdb tarball contains ${thingdbPrebuilds.length} prebuild(s); expected at least ${requiredNativePrebuilds}`,
  );
}

console.log(
  `Validated publish artifacts: @thingd/sdk (${sdkFiles.size} files), @thingd/native (${nativePrebuilds.length} prebuilds)`,
);

const smokeDir = fs.mkdtempSync(join(tmpdir(), "thingd-publish-smoke-"));
try {
  const install = spawnSync(
    "npm",
    [
      "install",
      "--ignore-scripts",
      "--no-audit",
      "--no-fund",
      "--no-save",
      ...publishPackages.map((pkg) => packed.get(pkg.name).tarball),
    ],
    { cwd: smokeDir, encoding: "utf8", stdio: "inherit" },
  );
  if (install.status !== 0) {
    throw new Error("Clean package installation failed");
  }
  const importCheck = spawnSync("node", ["--input-type=module", "-e", "await import('@thingd/cli')"], {
    cwd: smokeDir,
    encoding: "utf8",
    stdio: "inherit",
  });
  if (importCheck.status !== 0) {
    throw new Error("Clean @thingd/cli import failed");
  }
  const cliCheck = spawnSync(join(smokeDir, "node_modules", ".bin", "thingd"), ["--help"], {
    cwd: smokeDir,
    encoding: "utf8",
    stdio: "inherit",
  });
  if (cliCheck.status !== 0) {
    throw new Error("Clean @thingd/cli executable check failed");
  }
  console.log("Validated clean installation, import, and executable of @thingd/cli");
} finally {
  for (const artifact of packed.values()) {
    fs.rmSync(artifact.tarball, { force: true });
  }
  fs.rmSync(smokeDir, { recursive: true, force: true });
}
