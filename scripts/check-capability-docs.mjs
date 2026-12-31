import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const catalogPath = "docs/capabilities.md";
const architecturePath = "docs/architecture.md";

// Changes here may alter runtime paths, boundaries, or deployment modes.
// Review is advisory: most implementation changes do not alter architecture.
const architectureSources = [
  /^(?:crates\/[^/]+|packages\/[^/]+|bindings\/[^/]+)\/src\//,
  /^bindings\/go\/.*\.go$/,
  /^(?:crates\/[^/]+|packages\/[^/]+|bindings\/[^/]+)\/(?:Cargo\.toml|package\.json)$/,
  /^deploy\//,
  /^(?:Cargo\.toml|pnpm-workspace\.yaml|config\.example\.yaml|Dockerfile)$/,
];

// These paths connect public implementation areas to catalog entries for review.
// Shared files may affect several capabilities. The result is advisory.
const sourceAreas = {
  objects: [/^crates\/thingd\/src\/(?:store|persistent|in_memory|model)\.rs$/, /^packages\/thingd\/src\/stores\//],
  queues: [/^packages\/thingd\/src\/(?:queue-|.*queue)/],
  events: [/^packages\/thingd\/src\/(?:event-|.*event)/],
  links: [/^crates\/thingd\/src\/(?:store|model)\.rs$/],
  search: [/^packages\/thingd\/src\/.*search/, /^crates\/thingd\/src\/(?:persistent|in_memory|store|.*search)\.rs$/],
  vectors: [/^packages\/thingd\/src\/.*vector/, /^crates\/thingd\/src\/(?:persistent|in_memory|store|.*vector)\.rs$/],
  handoffs: [/^packages\/thingd(?:-cli)?\/src\/(?:commands\/)?handoff\.ts$/],
  replication: [/^crates\/thingd\/src\/replication\.rs$/],
  scheduling: [/^packages\/thingd\/src\/scheduler\.ts$/],
  thingdb: [/^crates\/thingdb\/src\//, /^packages\/thingdb-node\/src\//],
};

export function parseCatalog(source) {
  const rows = [];
  const lines = source.split(/\r?\n/);
  const header = lines.findIndex((line) => line.startsWith("| ID | Capability |"));
  if (header === -1) return rows;
  for (const line of lines.slice(header + 2)) {
    if (!line.startsWith("|")) break;
    const cells = line.split("|").slice(1, -1).map((cell) => cell.trim());
    const id = cells[0]?.match(/^`([a-z][a-z0-9-]*)`$/)?.[1];
    rows.push({ id, cells });
  }
  return rows;
}

function markdownFiles(root, directory) {
  return readdirSync(path.join(root, directory), { withFileTypes: true }).flatMap((entry) => {
    const file = path.posix.join(directory, entry.name);
    if (entry.isDirectory() && !entry.name.startsWith(".")) return markdownFiles(root, file);
    return entry.isFile() && entry.name.endsWith(".md") ? [file] : [];
  });
}

export function checkCapabilities(root) {
  const errors = [];
  const warnings = [];
  if (!existsSync(path.join(root, architecturePath))) errors.push(`Missing ${architecturePath}`);
  const absoluteCatalog = path.join(root, catalogPath);
  if (!existsSync(absoluteCatalog)) return { errors: [...errors, `Missing ${catalogPath}`], warnings, entries: [] };
  const entries = parseCatalog(readFileSync(absoluteCatalog, "utf8"));
  const ids = new Set();
  for (const { id, cells } of entries) {
    if (!id || cells.length !== 6 || cells.some((cell) => !cell)) {
      errors.push(`${catalogPath}: invalid row ${cells.join(" | ")}`);
      continue;
    }
    if (ids.has(id)) errors.push(`${catalogPath}: duplicate capability ID ${id}`);
    if (!Object.hasOwn(sourceAreas, id)) {
      errors.push(`${catalogPath}: add source review paths for capability ${id}`);
    }
    ids.add(id);
    for (const [index, label] of [[3, "contract"], [4, "guide"]]) {
      if (index === 4 && cells[index] === "—") continue;
      const target = cells[index].match(/^\[[^\]]+\]\(([^)]+\.md)\)$/)?.[1];
      const resolved = target && path.resolve(root, "docs", target);
      if (!resolved || !resolved.startsWith(`${path.resolve(root, "docs")}${path.sep}`) || !existsSync(resolved)) {
        errors.push(`${catalogPath}: ${id} has a missing or invalid ${label} link`);
      }
    }
  }
  for (const id of Object.keys(sourceAreas)) {
    if (!ids.has(id)) errors.push(`${catalogPath}: missing required capability ${id}`);
  }
  const hashes = new Map();
  for (const file of markdownFiles(root, "docs")) {
    const normalized = readFileSync(path.join(root, file), "utf8").replace(/\s+/g, " ").trim();
    if (normalized.length < 200) continue;
    const hash = createHash("sha256").update(normalized).digest("hex");
    const previous = hashes.get(hash);
    if (previous) warnings.push(`Possible duplicate documents: ${previous} and ${file}`);
    else hashes.set(hash, file);
  }
  return { errors, warnings, entries };
}

export function reviewChanges(entries, changedFiles) {
  const changed = new Set(changedFiles);
  const warnings = [];
  const architectureChanges = changedFiles.filter((file) =>
    architectureSources.some((pattern) => pattern.test(file))
  );
  if (architectureChanges.length && !changed.has(architecturePath)) {
    warnings.push(`${architecturePath}: review architecture for ${architectureChanges.join(", ")}`);
  }
  for (const { id, cells } of entries) {
    if (!sourceAreas[id]) continue;
    const sources = changedFiles.filter((file) => sourceAreas[id].some((pattern) => pattern.test(file)));
    const docs = [3, 4].flatMap((index) => {
      const target = cells[index]?.match(/\(([^)]+\.md)\)/)?.[1];
      return target ? [path.posix.normalize(`docs/${target}`)] : [];
    });
    if (sources.length && !changed.has(catalogPath) && !docs.some((file) => changed.has(file))) {
      warnings.push(`${id}: review documentation for ${sources.join(", ")}`);
    }
  }
  return warnings;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const root = process.cwd();
  const result = checkCapabilities(root);
  const baseIndex = process.argv.indexOf("--base");
  if (baseIndex !== -1) {
    const base = process.argv[baseIndex + 1];
    if (!base || !/^[a-f\d]{40}$/i.test(base)) throw new Error("--base requires a full commit SHA");
    const files = execFileSync("git", ["diff", "--name-only", "--no-renames", "--diff-filter=ACDMT", base, "--"], {
      cwd: root, encoding: "utf8",
    }).split("\n").filter(Boolean);
    result.warnings.push(...reviewChanges(result.entries, files));
  }
  for (const warning of result.warnings) console.warn(`Review: ${warning}`);
  for (const error of result.errors) console.error(error);
  if (result.errors.length) process.exitCode = 1;
  else console.log(`Public capability catalog checked (${result.entries.length} entries).`);
}
