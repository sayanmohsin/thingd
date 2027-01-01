#!/usr/bin/env node

import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import {
  type AtomicWriteRequest,
  type ListObjectsOptions,
  type MemoryEvent,
  type MemoryObject,
  type MemorySearchOptions,
  NativeThingStore,
  parseSchema,
  type QueueClaimOptions,
  type QueueJobOptions,
  type QueueNackOptions,
  SDK_VERSION,
  type SortBy,
  ThingD,
  type ThingDDriver,
  validateCredentialUrl,
} from "@thingd/sdk";
import pc from "picocolors";
import { runInteractiveCli } from "./interactive.js";
import { deriveRestUrl } from "./lib/cloud-api.js";
import { readCloudConfig, resolveCloudUrl } from "./lib/cloud-config.js";
import { logoLine } from "./logo.js";
import { runMcp } from "./mcp.js";
import { defaultThingdDbPath, ensureThingdDir } from "./paths.js";

type CliEnv = Record<string, string | undefined>;

type WritableLike = {
  write(chunk: string): void;
};

type ReadableLike = NodeJS.ReadableStream;

export type RunCliOptions = {
  env?: CliEnv;
  stdout?: WritableLike;
  stderr?: WritableLike;
  stdin?: ReadableLike;
};

export type ParsedArgs = {
  tokens: string[];
  flags: Map<string, string[]>;
  booleans: Set<string>;
};

export type CliContext = {
  parsed: ParsedArgs;
  env: CliEnv;
  stdout: WritableLike;
  stderr: WritableLike;
  stdin: ReadableLike;
  pretty: boolean;
};

// ── Opencode-style log output ──────────────────────────────────────

function writeLog(
  target: WritableLike,
  data: { label: string; value: string }[],
  header?: string
): void {
  const W = 60;
  if (header) {
    target.write(` ${pc.bold(header)}\n`);
    target.write(` ${pc.dim("─".repeat(W))}\n`);
  }
  for (const { label, value } of data) {
    target.write(` ${pc.cyan("●")} ${pc.dim(label.padEnd(14))} ${value}\n`);
  }
  target.write("\n");
}

function writeLogBullets(
  target: WritableLike,
  items: { icon?: string; text: string; indent?: number }[],
  header?: string
): void {
  const W = 60;
  if (header) {
    target.write(` ${pc.bold(header)}\n`);
    target.write(` ${pc.dim("─".repeat(W))}\n`);
  }
  for (const item of items) {
    const icon = item.icon ?? pc.cyan("○");
    const indent = " ".repeat(item.indent ?? 1);
    target.write(`${indent}${icon} ${item.text}\n`);
  }
  target.write("\n");
}

export type ConnectionOptions = {
  path: string;
  driver?: ThingDDriver;
  authToken?: string;
  cloud: boolean;
  /** Cloud instance slug for multi-instance routing. */
  instanceSlug?: string;
  encryptionKey?: string;
};

const HELP_TEXT = `${logoLine()}Admin and operator CLI for thingd.

Usage:
  thingd handoff create --file <path|-> [--input-format json|markdown|text]
  thingd handoff import --file <json-path|->
  thingd handoff list [--limit <n>] [--offset <n>]
  thingd handoff export <id>
  thingd handoff get <id> [--format markdown|json] [--revision <n>]
  thingd handoff update <id> --expected-revision <n> --file <path|->
  thingd handoff restore <id> --expected-revision <n> --revision <n>
  thingd handoff history <id> [--limit <n>] [--offset <n>]
  thingd handoff search <id> <query>
  thingd handoff item <id> <item-id> [--offset <n>] [--maxBytes <n>]
  thingd handoff review <id> | share <id> --version <n> [--bearer] [--item <id>]
  thingd handoff invite | upload <url> --file <path|-> | read <url> [--markdown]
  thingd handoff transfer <id> --to local|cloud [--local]
  thingd handoff endpoint | credentials issue --scopes read,write
  thingd status [--url <url>]
  thingd tools --url <url>
  thingd install [--raw] [--claude] [--cursor] [--antigravity]
  thingd doctor
  thingd mcp [--path <path>] [--driver <driver>]
  thingd mcp connect
  thingd mcp-http [--path <path>] [--driver <driver>] [--host <host>] [--port <port>] [--auth-token <tok>] [--allow-unauthenticated]
  thingd search <query> [--collection <name>] [--limit <n>] [--filter <json>]
  thingd objects list <collection> [--limit <n>] [--offset <n>] [--sort-by <field>] [--sort-dir <asc|desc>] [--filter <json>]
  thingd objects get <collection> <id>
  thingd objects put <collection> <id> --text <text>
  thingd objects put <collection> <id> --data '{"field":"value"}'
  thingd objects put-batch <collection> --file <path>
  thingd atomic-write --file <path>
  thingd objects delete <collection> <id>
  thingd objects delete-batch <collection> <id1> [id2] ...
  thingd events streams
  thingd events append <stream> <type> [--text <text>] [--data '{"field":"value"}']
  thingd events list [stream] [--limit <n>]
  thingd collections list
  thingd streams list
  thingd queues list-all
  thingd queues stats <queue>
  thingd queues push <queue> --payload '{"key":"value"}'
  thingd queues claim <queue> [--lease-ms <ms>]
  thingd queues ack <queue> <jobId>
  thingd queues nack <queue> <jobId> [--error <message>] [--delay-ms <ms>]
  thingd queues list <queue> [--limit <n>]
  thingd queues dead <queue> [--limit <n>]
  thingd links create <fromRef> <linkType> <toRef> [--weight <n>] [--metadata <json>]
  thingd links get <id>
  thingd links delete <id>
  thingd links neighbors <reference> [--direction Outgoing|Incoming|Both] [--type <linkType>] [--limit <n>]
  thingd links count
  thingd schema [--collection <name>]
  thingd schema check [file]
  thingd migrate create <name> [--schema <file>]
  thingd migrate plan [file]
  thingd migrate apply [file]
  thingd migrate status
  thingd nlq <question> [--collection <name>]
  thingd aggregate <function> <collection> [--field <name>] [--group-by <name>] [--filter <json>]
  thingd timeseries <function> <collection> <bucket> [--field <name>] [--filter <json>] [--from <iso>] [--to <iso>]
  thingd bench rust --smoke
  thingd bench rust --count <n>
  thingd metrics
  thingd dashboard [--port <port>] [--path <path>] [--driver <driver>]
  thingd export --collection <name> --out <path> [--redact [keys]]
  thingd export --events [--stream <name>] --out <path> [--redact [keys]]
  thingd import --collection <name> --in <path>
  thingd import <connection-string> --collection <name> [--tables <names> | --query <sql>] [--sidecar <url>] [--dry-run] [--list-tables] [--batch-size <n>]
  thingd snapshot create --out <path>
  thingd snapshot restore --in <path>
  thingd backup --out <path>
  thingd backup --in <path>
  thingd sync configure --local-url <url> --remote-url <url> --role <source|replica> [--provider <self-hosted|thingd.cloud>] [--project-id <id>] [--instance-slug <slug>] [--allow-cloud-target --confirm-target]
  thingd sync status
  thingd sync push|pull|bootstrap|pause|resume|reset [--replace]
  thingd cloud login [--project <id-or-slug>] [--no-browser]
  thingd cloud login --project <id> [--token <scoped-token>]
  thingd cloud logout [--revoke | --local]
  thingd cloud status
  thingd cloud project list
  thingd cloud instance list <project>
  thingd cloud api-key create <project> <name>
  thingd cloud app init --file <path> [--name <name>] [--slug <slug>]
  thingd cloud app bootstrap --project <project> --instance <instance> --file <path> [--schema <path>] [--publish] [--dry-run]
  thingd cloud app config --project <project> --instance <instance>
  thingd cloud app list|create|update|version create|validate|test|publish|disable|rollback
  thingd cloud app smoke --project <project> --instance <instance> --file <path> --email <email> --password <password> --collection <name> --object-id <id> --action <name> [--input <json>] [--query <text>] [--signup]
  thingd cloud assets list --project <project>
  thingd cloud assets upload --project <project> --file <path>
  thingd db checkpoint [--path <path>]
  thingd db compact [--path <path>]
  thingd db repack --path <source> --destination <path>
  thingd db integrity [--path <path>]
  thingd db backup --out <archive.tar> [--path <path>]
  thingd db restore --in <archive.tar> --destination <path> [--replace]
  thingd db restore-shadow --instance <effective-instanceId> --destination <path> [--provider <postgres>] [--backend <rocksdb|thingdb>]
  thingd db reencrypt --source <path> --destination <path> [--allow-plaintext-output]

Options:
  --url <url>          remote thingd URL. Defaults to THINGD_URL
  --auth-token <tok>  remote bearer token. Defaults to THINGD_AUTH_TOKEN
  --path <path>       local database path. Defaults to THINGD_PATH or ~/.thingd/data.db
  --driver <driver>   memory, native, or cloud
  Encryption:          set THINGD_ENCRYPTION_KEY to a 64-character hex key for native storage
  --pretty            opencode-style log output (human-readable)
  --limit <n>         result limit for search and list commands
  --filter <json>     metadata key-value filter (e.g. '{"status":"active"}')
  -h, --help          show help
`;

const BOOLEAN_FLAGS = new Set([
  "h",
  "help",
  "json",
  "pretty",
  "markdown",
  "full",
  "local",
  "revoke",
  "no-browser",
  "bearer",
  "allow-unauthenticated",
  "raw",
  "claude",
  "cursor",
  "antigravity",
  "smoke",
  "events",
  "allow-cloud-target",
  "confirm-target",
  "dry-run",
  "publish",
  "signup",
  "replace",
]);

export async function runCli(
  args = process.argv.slice(2),
  options: RunCliOptions = {}
): Promise<number> {
  // Auto-detect native binary for global/local dev execution
  if (!process.env.THINGD_NATIVE_PATH) {
    try {
      const { existsSync } = await import("node:fs");
      const { join } = await import("node:path");

      const cliDir = join(resolveCliPath(), "..", "..");
      const platform = process.platform;
      const arch = process.arch;
      const candidates = [
        // installed via pnpm/npm as transitive dependency of thingd
        join(cliDir, "node_modules", "@thingd/native", "dist", "thingd_native.node"),
        join(
          cliDir,
          "node_modules",
          "@thingd/native",
          "prebuilds",
          `${platform}-${arch}`,
          "thingd_native.node"
        ),
        // workspace sibling (local dev)
        join(cliDir, "..", "thingd-native", "dist", "thingd_native.node"),
        join(
          cliDir,
          "..",
          "thingd-native",
          "prebuilds",
          `${platform}-${arch}`,
          "thingd_native.node"
        ),
      ];
      for (const candidate of candidates) {
        if (existsSync(candidate)) {
          process.env.THINGD_NATIVE_PATH = candidate;
          break;
        }
      }
    } catch {
      // Ignore detection errors
    }
  }

  const parsed = parseArgs(args);
  const context: CliContext = {
    parsed,
    env: options.env ?? process.env,
    stdout: options.stdout ?? process.stdout,
    stderr: options.stderr ?? process.stderr,
    stdin: options.stdin ?? process.stdin,
    pretty: hasFlag(parsed, "pretty"),
  };

  try {
    if (hasFlag(parsed, "help") || hasFlag(parsed, "h")) {
      writeText(context.stdout, HELP_TEXT);
      return 0;
    }

    if (parsed.tokens.length === 0) {
      process.stdout.write(logoLine());
      await sleep(300);
      await runInteractiveCli();
      return 0;
    }

    await runCommand(context);
    return 0;
  } catch (error) {
    writeJson(
      context.stderr,
      {
        error: error instanceof Error ? error.message : String(error),
      },
      context.pretty
    );
    return 1;
  }
}

async function runCommand(context: CliContext): Promise<void> {
  const command = requiredToken(context.parsed, 0, "command");

  if (command === "handoff") {
    const { runHandoff } = await import("./commands/handoff.js");
    await runHandoff(context);
    return;
  }

  if (command === "status") {
    await runStatus(context);
    return;
  }

  if (command === "tools") {
    await runTools(context);
    return;
  }

  if (command === "search") {
    await runSearch(context);
    return;
  }

  if (command === "mcp") {
    await runMcp(context);
    return;
  }

  if (command === "mcp-http") {
    const { runMcpHttp } = await import("./mcp-http.js");
    await runMcpHttp(context);
    return;
  }

  if (command === "install") {
    const { runInstall } = await import("./install.js");
    await runInstall(context);
    return;
  }

  if (command === "doctor") {
    const { runDoctor } = await import("./doctor.js");
    await runDoctor(context);
    return;
  }

  if (command === "bench") {
    await runBench(context);
    return;
  }

  if (command === "cloud") {
    const { runCloud } = await import("./commands/cloud.js");
    await runCloud(context);
    return;
  }

  if (command === "sync") {
    const { runSyncCommand } = await import("./commands/sync.js");
    await runSyncCommand(context);
    return;
  }

  if (command === "atomic-write") {
    const file = requiredFlag(context.parsed, "file");
    const request = JSON.parse(readFileSync(resolve(file), "utf8")) as AtomicWriteRequest;
    await withDb(context, async (db) => {
      writeJson(context.stdout, await db.atomicWrite(request), context.pretty);
    });
    return;
  }

  if (command === "objects") {
    await runObjects(context);
    return;
  }

  if (command === "events") {
    await runEvents(context);
    return;
  }

  if (command === "collections") {
    await runCollections(context);
    return;
  }

  if (command === "streams") {
    await runStreams(context);
    return;
  }

  if (command === "queues") {
    await runQueues(context);
    return;
  }

  if (command === "links") {
    await runLinks(context);
    return;
  }

  if (command === "schema") {
    await runSchema(context);
    return;
  }

  if (command === "migrate") {
    await runMigrate(context);
    return;
  }

  if (command === "nlq") {
    await runNlq(context);
    return;
  }

  if (command === "aggregate") {
    await runAggregate(context);
    return;
  }

  if (command === "timeseries") {
    await runTimeseries(context);
    return;
  }

  if (command === "metrics") {
    await runMetrics(context);
    return;
  }

  if (command === "dashboard") {
    await runDashboard(context);
    return;
  }

  if (command === "export") {
    const { runExport } = await import("./data-movement.js");
    await runExport(context);
    return;
  }

  if (command === "import") {
    const { runImport } = await import("./data-movement.js");
    await runImport(context);
    return;
  }

  if (command === "snapshot") {
    const { runSnapshot } = await import("./data-movement.js");
    await runSnapshot(context);
    return;
  }

  if (command === "backup") {
    const { runBackup } = await import("./data-movement.js");
    await runBackup(context);
    return;
  }

  if (command === "completions") {
    await runCompletions(context);
    return;
  }

  if (command === "db") {
    const sub = context.parsed.tokens[1];
    if (!sub) {
      throw new Error("Expected db subcommand: checkpoint, compact, repack, integrity");
    }
    if (sub === "checkpoint") {
      await runDbCheckpoint(context);
      return;
    }
    if (sub === "compact") {
      await runDbCompact(context);
      return;
    }
    if (sub === "repack") {
      await runDbRepack(context);
      return;
    }
    if (sub === "integrity") {
      await runDbIntegrity(context);
      return;
    }
    if (sub === "backup") {
      await runDbNativeBackup(context);
      return;
    }
    if (sub === "restore") {
      await runDbNativeRestore(context);
      return;
    }
    if (sub === "restore-shadow") {
      await runDbShadowRestore(context);
      return;
    }
    if (sub === "reencrypt") {
      await runDbReencrypt(context);
      return;
    }
    throw new Error(
      `Unknown db subcommand: ${sub}. Expected: checkpoint, compact, repack, integrity, backup, restore, restore-shadow, reencrypt`
    );
  }

  throw new Error(`Unknown command: ${command}`);
}

async function runDbReencrypt(context: CliContext): Promise<void> {
  const source = stringFlag(context.parsed, "source");
  const destination = stringFlag(context.parsed, "destination");
  if (!source || !destination) {
    throw new Error("db reencrypt requires --source <path> and --destination <path>");
  }
  if (source === destination) {
    throw new Error("db reencrypt requires different source and destination paths");
  }
  const destinationKey = context.env.THINGD_ENCRYPTION_DESTINATION_KEY;
  if (!destinationKey && !hasFlag(context.parsed, "allow-plaintext-output")) {
    throw new Error(
      "Refusing unencrypted output. Set THINGD_ENCRYPTION_DESTINATION_KEY or pass --allow-plaintext-output explicitly."
    );
  }
  await NativeThingStore.reencrypt(
    source,
    destination,
    context.env.THINGD_ENCRYPTION_SOURCE_KEY ?? context.env.THINGD_ENCRYPTION_KEY,
    destinationKey,
    hasFlag(context.parsed, "allow-plaintext-output")
  );
  writeJson(
    context.stdout,
    { source, destination, encrypted: Boolean(destinationKey) },
    context.pretty
  );
}

async function runBench(context: CliContext): Promise<void> {
  const target = requiredToken(context.parsed, 1, "benchmark target (rust)");
  if (target !== "rust") {
    throw new Error(`Unsupported benchmark target: ${target}`);
  }

  const isSmoke = hasFlag(context.parsed, "smoke");
  const countStr = stringFlag(context.parsed, "count");
  const count = countStr ? Number.parseInt(countStr, 10) : isSmoke ? 100 : undefined;

  if (count === undefined) {
    throw new Error("bench rust requires --smoke or --count <n>");
  }

  if (Number.isNaN(count) || count <= 0) {
    throw new Error("--count must be a positive integer");
  }

  try {
    const { execSync } = await import("node:child_process");
    try {
      execSync("cargo --version", { stdio: "ignore" });
    } catch {
      throw new Error(
        "Rust toolchain (cargo) is not installed or not in the PATH. Cannot run Rust benchmarks."
      );
    }

    context.stderr.write(
      `\n${pc.bold("Running Rust storage benchmark")} (Count: ${pc.cyan(count)})...\n\n`
    );

    const { spawn } = await import("node:child_process");
    const child = spawn(
      "cargo",
      [
        "run",
        "--release",
        "-p",
        "thingd",
        "--example",
        "storage_bench",
        "--features",
        "persistent,search",
        "--",
        String(count),
      ],
      {
        stdio: "inherit",
        cwd: resolve(resolveCliPath(), "../../../.."),
      }
    );

    return new Promise((resolvePromise, rejectPromise) => {
      child.on("close", (code) => {
        if (code === 0) {
          resolvePromise();
        } else {
          rejectPromise(new Error(`Benchmark failed with exit code: ${code}`));
        }
      });
      child.on("error", (error) => {
        rejectPromise(error);
      });
    });
  } catch (err) {
    throw new Error(`Failed to run benchmark: ${err instanceof Error ? err.message : String(err)}`);
  }
}

async function runDbCheckpoint(context: CliContext): Promise<void> {
  await withDb(context, async (db) => {
    const result = db.walCheckpoint();
    writeJson(context.stdout, result, context.pretty);
  });
}

async function runDbCompact(context: CliContext): Promise<void> {
  const connection = resolveConnection(context);
  if (connection.cloud || connection.driver !== "native") {
    throw new Error("db compact requires a local native database");
  }
  const db = await NativeThingStore.open(connection.path, connection.encryptionKey);
  try {
    await db.compact();
    writeJson(context.stdout, { ok: true, path: connection.path }, context.pretty);
  } finally {
    await db.close();
  }
}

async function runDbRepack(context: CliContext): Promise<void> {
  const source = stringFlag(context.parsed, "path") ?? context.env.THINGD_PATH;
  const destination = stringFlag(context.parsed, "destination");
  if (!source || !destination) {
    throw new Error("db repack requires --path <source> and --destination <path>");
  }
  if (resolve(source) === resolve(destination)) {
    throw new Error("db repack requires different source and destination paths");
  }
  await NativeThingStore.repack(
    resolve(source),
    resolve(destination),
    context.env.THINGD_ENCRYPTION_KEY
  );
  writeJson(
    context.stdout,
    {
      ok: true,
      source: resolve(source),
      destination: resolve(destination),
      format: "thingd-native",
    },
    context.pretty
  );
}

async function runDbIntegrity(context: CliContext): Promise<void> {
  await withDb(context, async (db) => {
    try {
      await db.countObjects();
      writeJson(context.stdout, { ok: true, message: "Database is accessible" }, context.pretty);
    } catch (err) {
      writeJson(
        context.stdout,
        { ok: false, message: err instanceof Error ? err.message : String(err) },
        context.pretty
      );
    }
  });
}

async function runDbNativeBackup(context: CliContext): Promise<void> {
  const output = stringFlag(context.parsed, "out");
  if (!output) {
    throw new Error("db backup requires --out <archive.tar>");
  }
  const connection = resolveConnection(context);
  if (connection.cloud || connection.driver !== "native") {
    throw new Error(
      "db backup requires a local native database; logical snapshots support remote stores"
    );
  }
  const db = await ThingD.open({
    path: connection.path,
    driver: "native",
    encryption: connection.encryptionKey ? { key: connection.encryptionKey } : undefined,
  });
  try {
    db.walCheckpoint();
  } finally {
    await db.close();
  }
  const { createNativeArchive } = await import("./native-archive.js");
  await createNativeArchive(connection.path, output);
  writeJson(
    context.stdout,
    { ok: true, out: resolve(output), format: "thingd-native-tar" },
    context.pretty
  );
}

async function runDbNativeRestore(context: CliContext): Promise<void> {
  const input = stringFlag(context.parsed, "in");
  const destination = stringFlag(context.parsed, "destination");
  if (!input || !destination) {
    throw new Error("db restore requires --in <archive.tar> and --destination <path>");
  }
  const { restoreNativeArchive } = await import("./native-archive.js");
  await restoreNativeArchive(input, destination, hasFlag(context.parsed, "replace"));
  writeJson(
    context.stdout,
    { ok: true, destination: resolve(destination), format: "thingd-native-tar" },
    context.pretty
  );
}

async function runDbShadowRestore(context: CliContext): Promise<void> {
  const destination = stringFlag(context.parsed, "destination");
  const connectionString = context.env.THINGD_SHADOW_POSTGRES_URL;
  const instanceId =
    stringFlag(context.parsed, "instance") ?? context.env.THINGD_SHADOW_RESTORE_INSTANCE_ID;
  const backend = stringFlag(context.parsed, "backend") ?? "rocksdb";
  const provider = stringFlag(context.parsed, "provider") ?? "postgres";
  if (!destination) {
    throw new Error("db restore-shadow requires --destination <new-local-path>");
  }
  if (!connectionString) {
    throw new Error("Set THINGD_SHADOW_POSTGRES_URL in the environment before restoring");
  }
  if (!instanceId) {
    throw new Error(
      "Pass --instance with the exact shadow instanceId from ThingD.shadowStatus() or GET /v1/diagnostics, or set THINGD_SHADOW_RESTORE_INSTANCE_ID"
    );
  }
  if (backend !== "rocksdb" && backend !== "thingdb") {
    throw new Error("--backend must be rocksdb or thingdb");
  }
  if (provider !== "postgres") {
    throw new Error(
      "--provider must be postgres; additional shadow providers are not available yet"
    );
  }
  const restored = await ThingD.restoreShadow({
    provider,
    connectionString,
    instanceId,
    destination: resolve(destination),
    backend,
    encryptionKey: context.env.THINGD_ENCRYPTION_KEY,
  });
  writeJson(
    context.stdout,
    {
      ok: true,
      destination: resolve(destination),
      cursor: restored.restoredCursor,
      unsyncedTailAtRisk: restored.unsyncedTailAtRisk,
    },
    context.pretty
  );
}

async function runCompletions(context: CliContext): Promise<void> {
  const shell = optionalToken(context.parsed, 1) ?? "bash";
  const cmds = [
    "status",
    "search",
    "mcp",
    "cloud",
    "objects",
    "events",
    "collections",
    "streams",
    "queues",
    "links",
    "schema",
    "nlq",
    "aggregate",
    "timeseries",
    "metrics",
    "dashboard",
    "export",
    "import",
    "snapshot",
    "backup",
    "db",
    "completions",
  ];
  const script =
    shell === "zsh"
      ? `#compdef thingd\ncompdef _thingd thingd\n_thingd() {\n  _describe 'thingd commands' ${JSON.stringify(cmds.map((c) => `${c}:thingd ${c}`))}\n}\n`
      : shell === "fish"
        ? `complete -c thingd -f\n${cmds.map((c) => `complete -c thingd -n '__fish_use_subcommand' -a ${c}`).join("\n")}\n`
        : `_thingd() {\n  local cur=\${COMP_WORDS[COMP_CWORD]}\n  if [ $COMP_CWORD -eq 1 ]; then\n    COMPREPLY=($(compgen -W "${cmds.join(" ")}" -- "$cur"))\n  fi\n}\ncomplete -F _thingd thingd\n`;
  writeText(context.stdout, script);
}

async function runStatus(context: CliContext): Promise<void> {
  const connection = resolveConnection(context);

  if (!connection.cloud) {
    if (context.pretty) {
      writeLog(
        context.stdout,
        [
          { label: "Driver", value: pc.cyan(connection.driver ?? "memory") },
          { label: "Path", value: pc.dim(connection.path) },
        ],
        "thingd  status"
      );
      return;
    }
    writeJson(
      context.stdout,
      {
        mode: "local",
        driver: connection.driver ?? "memory",
        path: connection.path,
      },
      context.pretty
    );
    return;
  }

  const baseUrl = resolveCloudBaseUrl(connection.path);
  const [health, cluster] = await Promise.all([
    fetchJson(new URL("/healthz", baseUrl), connection.authToken),
    fetchJson(new URL("/cluster/status", baseUrl), connection.authToken),
  ]);

  const castCluster = cluster as
    | {
        leaderUrl?: string;
        replication?: { lastReplicatedSequence?: number; lag?: number };
      }
    | null
    | undefined;
  const replication = castCluster?.replication;
  const lastReplicatedSequence =
    replication && typeof replication === "object" && "lastReplicatedSequence" in replication
      ? replication.lastReplicatedSequence
      : undefined;
  const replicationLag =
    replication && typeof replication === "object" && "lag" in replication
      ? replication.lag
      : undefined;

  if (context.pretty) {
    const items: { label: string; value: string }[] = [
      { label: "Mode", value: pc.cyan("cloud") },
      { label: "URL", value: pc.dim(resolveCloudMcpUrl(connection.path)) },
    ];
    if (lastReplicatedSequence !== undefined) {
      items.push({ label: "Last Seq", value: String(lastReplicatedSequence) });
    }
    if (replicationLag !== undefined) {
      items.push({ label: "Repl Lag", value: `${replicationLag}ms` });
    }
    writeLog(context.stdout, items, "thingd  status");
    return;
  }

  writeJson(
    context.stdout,
    {
      mode: "cloud",
      url: resolveCloudMcpUrl(connection.path),
      health,
      cluster,
      leaderUrl: castCluster?.leaderUrl,
      lastReplicatedSequence,
      replicationLag,
    },
    context.pretty
  );
}

async function runTools(context: CliContext): Promise<void> {
  const connection = resolveConnection(context);

  if (!connection.cloud) {
    throw new Error(
      "tools requires --url or THINGD_URL because tools are exposed by the MCP runtime"
    );
  }

  const client = new Client({
    name: "thingd-cli",
    version: SDK_VERSION,
  });
  const transport = new StreamableHTTPClientTransport(
    validateCredentialUrl(resolveCloudMcpUrl(connection.path), Boolean(connection.authToken)),
    {
      requestInit: connection.authToken
        ? {
            redirect: "error",
            headers: {
              Authorization: `Bearer ${connection.authToken}`,
            },
          }
        : undefined,
    }
  );

  try {
    await client.connect(transport);
    const result = await client.listTools();
    writeJson(
      context.stdout,
      {
        tools: result.tools.map((tool) => ({
          name: tool.name,
          description: tool.description,
        })),
      },
      context.pretty
    );
  } finally {
    await client.close();
  }
}

async function runSearch(context: CliContext): Promise<void> {
  const query = context.parsed.tokens.slice(1).join(" ").trim();
  if (!query) {
    throw new Error("search requires a query");
  }

  await withDb(context, async (db) => {
    const filterStr = stringFlag(context.parsed, "filter");
    const options: MemorySearchOptions = {
      collections: stringFlags(context.parsed, "collection"),
      limit: optionalInt(context.parsed, "limit"),
      filter: filterStr ? JSON.parse(filterStr) : undefined,
    };
    const results = await db.search(query, compactOptions(options));
    if (context.pretty) {
      const bullets = results.map((r) => {
        const res = r as {
          id: string;
          kind: string;
          collection?: string;
          stream?: string;
          value?: { text?: string };
        };
        const col = res.kind === "object" ? (res.collection ?? "") : (res.stream ?? "");
        return `${pc.green(res.id)} ${pc.dim(col)}`;
      });
      writeLogBullets(
        context.stdout,
        bullets.map((t) => ({ text: t })),
        `thingd  search  ${query}`
      );
      return;
    }
    writeJson(context.stdout, results, context.pretty);
  });
}

async function runObjects(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "objects action");
  const collection = requiredToken(context.parsed, 2, "collection");

  await withDb(context, async (db) => {
    if (action === "list") {
      const sortByField = stringFlag(context.parsed, "sort-by") as SortBy["field"] | undefined;
      const sortByDir = stringFlag(context.parsed, "sort-dir") as SortBy["direction"] | undefined;
      const sortBy: SortBy | undefined = sortByField
        ? { field: sortByField, direction: sortByDir ?? "asc" }
        : undefined;
      const filterStr = stringFlag(context.parsed, "filter");
      const options: ListObjectsOptions = {
        filter: filterStr ? JSON.parse(filterStr) : undefined,
        sortBy,
        limit: optionalInt(context.parsed, "limit"),
        offset: optionalInt(context.parsed, "offset"),
      };
      const objects = await db.listObjects(collection, compactOptions(options));
      if (context.pretty) {
        const bullets = objects.map((obj) => {
          const { id, version, createdAt } = obj;
          const meta = `${pc.dim(`v${version}`)}  ${createdAt ? pc.dim(new Date(createdAt).toLocaleString()) : ""}`;
          return `${pc.green(id)}  ${meta}`;
        });
        writeLogBullets(
          context.stdout,
          bullets.map((t) => ({ text: t })),
          `thingd  objects  list  ${collection}`
        );
      } else {
        writeJson(context.stdout, objects, false);
      }
      return;
    }

    if (action === "put-batch") {
      const filePath = stringFlag(context.parsed, "file");
      if (!filePath) {
        throw new Error("put-batch requires --file <path>");
      }
      const { existsSync, readFileSync } = await import("node:fs");
      const { resolve } = await import("node:path");
      const resolved = resolve(filePath);
      if (!existsSync(resolved)) {
        throw new Error(`File not found: ${resolved}`);
      }
      const raw = readFileSync(resolved, "utf8");
      const parsed = JSON.parse(raw);
      const objects = Array.isArray(parsed) ? parsed : parsed.objects;
      if (!Array.isArray(objects)) {
        throw new Error("File must contain a JSON array or { objects: [...] }");
      }
      const result = await db.putBatch(collection, objects);
      if (context.pretty) {
        writeLog(
          context.stdout,
          [{ label: "Created", value: `${result.length} object(s)` }],
          `thingd  objects  put-batch  ${collection}`
        );
      } else {
        writeJson(context.stdout, result, false);
      }
      return;
    }

    if (action === "delete-batch") {
      const ids = context.parsed.tokens.slice(3);
      if (ids.length === 0) {
        throw new Error("delete-batch requires at least one object id");
      }
      const count = await db.deleteBatch(collection, ids);
      if (context.pretty) {
        writeLog(
          context.stdout,
          [{ label: "Deleted", value: `${count} object(s)` }],
          `thingd  objects  delete-batch  ${collection}`
        );
      } else {
        writeJson(context.stdout, { deleted: count }, false);
      }
      return;
    }

    const id = requiredToken(context.parsed, 3, "object id");

    if (action === "get") {
      writeJson(context.stdout, await db.get(collection, id), context.pretty);
      return;
    }

    if (action === "put") {
      const object = buildMemoryObject(context.parsed, id);
      writeJson(context.stdout, await db.put(collection, object), context.pretty);
      return;
    }

    if (action === "delete") {
      writeJson(context.stdout, await db.delete(collection, id), context.pretty);
      return;
    }

    throw new Error(`Unknown objects action: ${action}`);
  });
}

async function runEvents(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "events action");

  await withDb(context, async (db) => {
    if (action === "streams") {
      const streams = await db.listStreams();
      if (context.pretty) {
        writeLogBullets(
          context.stdout,
          streams.map((s) => ({ text: pc.green(s), icon: pc.green("●") })),
          "thingd  events  streams"
        );
      } else {
        writeJson(context.stdout, streams, false);
      }
      return;
    }

    if (action === "list") {
      const stream = optionalToken(context.parsed, 2);
      const events = limitItems(await db.events.list(stream), optionalInt(context.parsed, "limit"));
      if (context.pretty) {
        const bullets = events.map((ev) => {
          const { id, type, createdAt, ...data } = ev;
          const ts = createdAt ? pc.dim(new Date(createdAt).toLocaleString()) : "";
          const dataStr = Object.keys(data).length > 0 ? ` ${pc.dim(JSON.stringify(data))}` : "";
          return `${pc.green(id)} ${pc.magenta(type)} ${ts}${dataStr}`;
        });
        writeLogBullets(
          context.stdout,
          bullets.map((t) => ({ text: t, icon: pc.green("●") })),
          stream ? `thingd  events  list  ${stream}` : "thingd  events  list"
        );
      } else {
        writeJson(context.stdout, events, false);
      }
      return;
    }

    if (action === "append") {
      const stream = requiredToken(context.parsed, 2, "stream");
      const type = requiredToken(context.parsed, 3, "event type");
      const event = buildMemoryEvent(context.parsed, type);
      writeJson(context.stdout, await db.events.append(stream, event), context.pretty);
      return;
    }

    throw new Error(`Unknown events action: ${action}`);
  });
}

async function runCollections(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "collections action");
  await withDb(context, async (db) => {
    if (action === "list") {
      const collections = await db.listCollections();
      if (context.pretty) {
        writeLogBullets(
          context.stdout,
          collections.map((c) => ({ text: pc.cyan(c) })),
          "thingd  collections  list"
        );
      } else {
        writeJson(context.stdout, collections, false);
      }
      return;
    }
    throw new Error(`Unknown collections action: ${action}`);
  });
}

async function runStreams(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "streams action");
  await withDb(context, async (db) => {
    if (action === "list") {
      const streams = await db.listStreams();
      if (context.pretty) {
        writeLogBullets(
          context.stdout,
          streams.map((s) => ({ text: pc.green(s), icon: pc.green("●") })),
          "thingd  streams  list"
        );
      } else {
        writeJson(context.stdout, streams, false);
      }
      return;
    }
    throw new Error(`Unknown streams action: ${action}`);
  });
}

async function runMetrics(context: CliContext): Promise<void> {
  await withDb(context, async (db) => {
    const [objects, events, activeJobs, deadJobs] = await Promise.all([
      db.countObjects(),
      db.countEvents(),
      db.countActiveJobs(),
      db.countDeadJobs(),
    ]);
    if (context.pretty) {
      writeLog(
        context.stdout,
        [
          { label: "Objects", value: pc.cyan(String(objects)) },
          { label: "Events", value: pc.green(String(events)) },
          { label: "Active Jobs", value: pc.yellow(String(activeJobs)) },
          { label: "Dead Jobs", value: pc.red(String(deadJobs)) },
        ],
        "thingd  metrics"
      );
      return;
    }
    writeJson(
      context.stdout,
      {
        objects,
        events,
        activeJobs,
        deadJobs,
      },
      context.pretty
    );
  });
}

async function runQueues(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "queues action");

  await withDb(context, async (db) => {
    if (action === "list-all") {
      const queues = await db.listQueues();
      if (context.pretty) {
        writeLogBullets(
          context.stdout,
          queues.map((q) => ({ text: pc.magenta(q), icon: pc.magenta("◇") })),
          "thingd  queues  list-all"
        );
      } else {
        writeJson(context.stdout, queues, false);
      }
      return;
    }

    const queueName = requiredToken(context.parsed, 2, "queue");
    const queue = db.queue(queueName);

    if (action === "stats") {
      const [activeJobs, deadJobs] = await Promise.all([queue.list(), queue.dead()]);

      const totalActive = activeJobs.length;
      const totalDead = deadJobs.length;
      const leasedJobs = activeJobs.filter((job) => job.status === "leased");
      const readyJobs = activeJobs.filter((job) => job.status === "ready");

      if (context.pretty) {
        writeLog(
          context.stdout,
          [
            { label: "Queue", value: pc.magenta(queueName) },
            { label: "Ready", value: pc.cyan(String(readyJobs.length)) },
            { label: "Leased", value: pc.yellow(String(leasedJobs.length)) },
            { label: "Dead", value: pc.red(String(totalDead)) },
            { label: "Total Active", value: String(totalActive) },
          ],
          "thingd  queues  stats"
        );
        return;
      }

      writeJson(
        context.stdout,
        {
          queue: queueName,
          totalActive,
          ready: readyJobs.length,
          leased: leasedJobs.length,
          dead: totalDead,
        },
        false
      );
      return;
    }

    if (action === "push") {
      const payload = parseJsonRecord(requiredFlag(context.parsed, "payload"));
      const options: QueueJobOptions = {
        idempotencyKey: stringFlag(context.parsed, "idempotency-key"),
        maxAttempts: optionalInt(context.parsed, "max-attempts"),
        delayMs: optionalInt(context.parsed, "delay-ms"),
      };
      writeJson(context.stdout, await queue.push(payload, compactOptions(options)), context.pretty);
      return;
    }

    if (action === "claim") {
      const options: QueueClaimOptions = {
        leaseMs: optionalInt(context.parsed, "lease-ms"),
      };
      writeJson(context.stdout, await queue.claim(compactOptions(options)), context.pretty);
      return;
    }

    if (action === "ack") {
      writeJson(
        context.stdout,
        await queue.ack(requiredToken(context.parsed, 3, "job id")),
        context.pretty
      );
      return;
    }

    if (action === "nack") {
      const options: QueueNackOptions = {
        delayMs: optionalInt(context.parsed, "delay-ms"),
        error: stringFlag(context.parsed, "error"),
      };
      writeJson(
        context.stdout,
        await queue.nack(requiredToken(context.parsed, 3, "job id"), compactOptions(options)),
        context.pretty
      );
      return;
    }

    if (action === "list") {
      const jobs = limitItems(await queue.list(), optionalInt(context.parsed, "limit"));
      if (context.pretty) {
        const bullets = jobs.map((job) => {
          const statusColor = job.status === "leased" ? pc.yellow : pc.cyan;
          return `${pc.dim(job.id)} ${statusColor(job.status)} ${pc.dim(`${job.attempts}/${job.maxAttempts}`)}`;
        });
        writeLogBullets(
          context.stdout,
          bullets.map((t) => ({ text: t, icon: pc.cyan("●") })),
          `thingd  queues  list  ${queueName}`
        );
      } else {
        writeJson(context.stdout, jobs, false);
      }
      return;
    }

    if (action === "dead") {
      const jobs = limitItems(await queue.dead(), optionalInt(context.parsed, "limit"));
      if (context.pretty) {
        const bullets = jobs.map((job) => {
          const err = job.lastError ? ` ${pc.dim(job.lastError)}` : "";
          return `${pc.dim(job.id)} ${pc.dim(`${job.attempts}/${job.maxAttempts}`)}${err}`;
        });
        writeLogBullets(
          context.stdout,
          bullets.map((t) => ({ text: t, icon: pc.red("○") })),
          `thingd  queues  dead  ${queueName}`
        );
      } else {
        writeJson(context.stdout, jobs, false);
      }
      return;
    }

    throw new Error(`Unknown queues action: ${action}`);
  });
}

async function runLinks(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "links action");

  await withDb(context, async (db) => {
    if (action === "count") {
      const count = await db.countLinks();
      if (context.pretty) {
        writeLog(
          context.stdout,
          [{ label: "Links", value: String(count) }],
          "thingd  links  count"
        );
      } else {
        writeJson(context.stdout, { count }, false);
      }
      return;
    }

    if (action === "create") {
      const fromRef = requiredToken(context.parsed, 2, "from reference");
      const linkType = requiredToken(context.parsed, 3, "link type");
      const toRef = requiredToken(context.parsed, 4, "to reference");
      const weight = optionalInt(context.parsed, "weight");
      const metadata = stringFlag(context.parsed, "metadata");
      writeJson(
        context.stdout,
        await db.links.create(fromRef, linkType, toRef, weight ?? undefined, metadata),
        context.pretty
      );
      return;
    }

    if (action === "get") {
      const id = requiredToken(context.parsed, 2, "link id");
      writeJson(context.stdout, await db.links.get(id), context.pretty);
      return;
    }

    if (action === "delete") {
      const id = requiredToken(context.parsed, 2, "link id");
      writeJson(context.stdout, { deleted: await db.links.delete(id) }, context.pretty);
      return;
    }

    if (action === "neighbors") {
      const reference = requiredToken(context.parsed, 2, "reference");
      const direction = (stringFlag(context.parsed, "direction") ?? "Both") as
        | "Outgoing"
        | "Incoming"
        | "Both";
      const linkType = stringFlag(context.parsed, "type");
      const limit = optionalInt(context.parsed, "limit");
      const neighbors = await db.links.neighbors(reference, direction, {
        linkType: linkType ?? undefined,
        limit: limit ?? undefined,
      });
      if (context.pretty) {
        const bullets = neighbors.map(
          (l) =>
            `${pc.dim(l.id)} ${pc.green(l.fromRef)} ${pc.magenta(l.linkType)} ${pc.green(l.toRef)}`
        );
        writeLogBullets(
          context.stdout,
          bullets.map((t) => ({ text: t })),
          `thingd  links  neighbors  ${reference}`
        );
      } else {
        writeJson(context.stdout, neighbors, false);
      }
      return;
    }

    throw new Error(`Unknown links action: ${action}`);
  });
}

async function runSchema(context: CliContext): Promise<void> {
  const action = context.parsed.tokens[1];
  if (action === "check") {
    const file = resolve(context.parsed.tokens[2] ?? "schema.thingd");
    const source = readFileSync(file, "utf8");
    const result = await parseSchema(source);
    writeJson(context.stdout, { file, ...result }, context.pretty);
    return;
  }
  const collection = stringFlag(context.parsed, "collection");
  await withDb(context, async (db) => {
    const schemas = await db.schema(collection ?? undefined);
    writeJson(context.stdout, schemas, context.pretty);
  });
}

type ExplicitSchema = {
  collections: Array<{
    name: string;
    fields: Array<{
      name: string;
      field_type?: { kind?: string };
      annotations?: Array<{ name: string }>;
    }>;
  }>;
  links: Array<{ name: string }>;
};

type MigrationChange = {
  kind:
    | "collection_added"
    | "collection_missing"
    | "field_added"
    | "field_missing"
    | "field_type_changed";
  collection: string;
  field?: string;
  from?: string;
  to?: string;
  destructive: boolean;
};

async function runMigrate(context: CliContext): Promise<void> {
  const action = context.parsed.tokens[1] ?? "status";
  const migrationDirectory = resolve("thingd", "migrations");

  if (action === "status") {
    const files = existsSync(migrationDirectory)
      ? readdirSync(migrationDirectory, { withFileTypes: true })
          .filter((entry) => entry.isFile() && entry.name.endsWith(".thingd"))
          .map((entry) => entry.name)
          .sort()
      : [];
    await withDb(context, async (db) => {
      const applied = await db.listMigrations();
      writeJson(
        context.stdout,
        { directory: migrationDirectory, migrations: files, applied },
        context.pretty
      );
    });
    return;
  }

  if (action === "create") {
    const name = requiredToken(context.parsed, 2, "migration name");
    const sourceFile = resolve(stringFlag(context.parsed, "schema") ?? "schema.thingd");
    const source = readFileSync(sourceFile, "utf8");
    await parseSchema(source);
    mkdirSync(migrationDirectory, { recursive: true });
    const existing = readdirSync(migrationDirectory)
      .filter((file) => /^\d{4}_.+\.thingd$/.test(file))
      .sort();
    const sequence = String(
      existing.reduce((max, file) => Math.max(max, Number(file.slice(0, 4))), 0) + 1
    ).padStart(4, "0");
    const safeName = name
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "_")
      .replace(/^_|_$/g, "");
    if (!safeName) {
      throw new Error("migration name must contain letters or numbers");
    }
    const destination = resolve(migrationDirectory, `${sequence}_${safeName}.thingd`);
    writeFileSync(destination, source, "utf8");
    writeJson(context.stdout, { created: destination, source: sourceFile }, context.pretty);
    return;
  }

  if (action === "plan") {
    const sourceFile = resolve(context.parsed.tokens[2] ?? "schema.thingd");
    const source = readFileSync(sourceFile, "utf8");
    const parsed = (await parseSchema(source)) as { schema: ExplicitSchema; hash: string };
    const changes: MigrationChange[] = [];
    await withDb(context, async (db) => {
      const current = await db.schema();
      const currentByName = new Map(current.map((collection) => [collection.name, collection]));
      const declaredNames = new Set(parsed.schema.collections.map((collection) => collection.name));
      for (const collection of parsed.schema.collections) {
        const existing = currentByName.get(collection.name);
        if (!existing) {
          changes.push({
            kind: "collection_added",
            collection: collection.name,
            destructive: false,
          });
          continue;
        }
        const fields = new Set(existing.fields.map((field) => field.name));
        for (const field of collection.fields) {
          if (!fields.has(field.name)) {
            changes.push({
              kind: "field_added",
              collection: collection.name,
              field: field.name,
              destructive: false,
            });
          } else {
            const currentField = existing.fields.find((candidate) => candidate.name === field.name);
            const from = currentField?.type?.toLowerCase();
            const to = field.field_type?.kind?.toLowerCase();
            if (from && to && from !== to) {
              changes.push({
                kind: "field_type_changed",
                collection: collection.name,
                field: field.name,
                from,
                to,
                destructive: true,
              });
            }
          }
        }
        const declaredFields = new Set(collection.fields.map((field) => field.name));
        for (const field of existing.fields) {
          if (!declaredFields.has(field.name)) {
            changes.push({
              kind: "field_missing",
              collection: collection.name,
              field: field.name,
              destructive: true,
            });
          }
        }
      }
      for (const collection of current) {
        if (!declaredNames.has(collection.name)) {
          changes.push({
            kind: "collection_missing",
            collection: collection.name,
            destructive: true,
          });
        }
      }
    });
    writeJson(
      context.stdout,
      {
        file: sourceFile,
        hash: parsed.hash,
        changes,
        destructive: changes.some((change) => change.destructive),
      },
      context.pretty
    );
    return;
  }

  if (action === "apply") {
    const sourceFile = resolve(context.parsed.tokens[2] ?? "schema.thingd");
    const source = readFileSync(sourceFile, "utf8");
    const parsed = (await parseSchema(source)) as { schema: ExplicitSchema; hash: string };
    const migrationId = sourceFile.split("/").pop() ?? sourceFile;
    await withDb(context, async (db) => {
      const applied = await db.listMigrations();
      if (applied.some((migration) => migration.id === migrationId)) {
        writeJson(context.stdout, { alreadyApplied: true, migrationId }, context.pretty);
        return;
      }
      const current = await db.schema();
      if (hasDestructiveSchemaChanges(parsed.schema, current)) {
        throw new Error(
          "Destructive schema changes are not supported by migrate apply yet; review migrate plan and keep the migration unapplied"
        );
      }
      const indexes: string[] = [];
      for (const collection of parsed.schema.collections) {
        for (const field of collection.fields) {
          if (
            field.annotations?.some((annotation) => ["index", "unique"].includes(annotation.name))
          ) {
            if (field.annotations?.some((annotation) => annotation.name === "unique")) {
              await db.createUniqueIndex(collection.name, field.name);
            } else {
              await db.createIndex(collection.name, field.name);
            }
            indexes.push(`${collection.name}.${field.name}`);
          }
        }
      }
      const appliedAt = new Date().toISOString();
      await db.putSchemaDocument({
        schemaJson: JSON.stringify(parsed.schema),
        hash: parsed.hash,
        updatedAt: appliedAt,
      });
      await db.recordMigration({ id: migrationId, hash: parsed.hash, appliedAt });
      writeJson(
        context.stdout,
        { applied: migrationId, hash: parsed.hash, indexes, destructiveChangesApplied: false },
        context.pretty
      );
    });
    return;
  }

  throw new Error(`Unknown migrate action: ${action}. Use create, plan, or status.`);
}

function hasDestructiveSchemaChanges(
  declared: ExplicitSchema,
  current: Array<{ name: string; fields: Array<{ name: string; type: string }> }>
): boolean {
  const currentByName = new Map(current.map((collection) => [collection.name, collection]));
  const declaredNames = new Set(declared.collections.map((collection) => collection.name));
  for (const collection of declared.collections) {
    const existing = currentByName.get(collection.name);
    if (!existing) {
      continue;
    }
    const declaredFields = new Map(
      collection.fields.map((field) => [field.name, field.field_type?.kind?.toLowerCase()])
    );
    for (const field of existing.fields) {
      const desired = declaredFields.get(field.name);
      if (!desired || (desired !== field.type.toLowerCase() && field.type !== "unknown")) {
        return true;
      }
    }
  }
  return current.some((collection) => !declaredNames.has(collection.name));
}

async function runNlq(context: CliContext): Promise<void> {
  const question = context.parsed.tokens.slice(1).join(" ").trim();
  if (!question) {
    throw new Error("nlq requires a question. Usage: thingd nlq <question>");
  }
  const collection = stringFlag(context.parsed, "collection");
  await withDb(context, async (db) => {
    const result = await db.nlq.query(question, { collection: collection ?? undefined });
    writeJson(context.stdout, result, context.pretty);
  });
}

async function runAggregate(context: CliContext): Promise<void> {
  const function_ = requiredToken(context.parsed, 1, "aggregate function (count|sum|avg|min|max)");
  const collection = requiredToken(context.parsed, 2, "collection name");
  const field = stringFlag(context.parsed, "field");
  const groupBy = stringFlag(context.parsed, "group-by");
  const filterRaw = stringFlag(context.parsed, "filter");
  const filter = filterRaw ? JSON.parse(filterRaw) : undefined;

  await withDb(context, async (db) => {
    let result: unknown;
    switch (function_) {
      case "sum":
        result = await db.aggregate.sum(collection, field ?? "", { groupBy, filter });
        break;
      case "avg":
        result = await db.aggregate.avg(collection, field ?? "", { groupBy, filter });
        break;
      case "min":
        result = await db.aggregate.min(collection, field ?? "", { groupBy, filter });
        break;
      case "max":
        result = await db.aggregate.max(collection, field ?? "", { groupBy, filter });
        break;
      default:
        result = await db.aggregate.count(collection, { groupBy, filter });
        break;
    }
    writeJson(context.stdout, result, context.pretty);
  });
}

async function runTimeseries(context: CliContext): Promise<void> {
  const function_ = requiredToken(context.parsed, 1, "aggregate function (count|sum|avg|min|max)");
  const collection = requiredToken(context.parsed, 2, "collection name");
  const bucket = requiredToken(context.parsed, 3, "time bucket (hour|day|week|month)");
  const field = stringFlag(context.parsed, "field");
  const filterRaw = stringFlag(context.parsed, "filter");
  const filter = filterRaw ? JSON.parse(filterRaw) : undefined;
  const from = stringFlag(context.parsed, "from");
  const to = stringFlag(context.parsed, "to");

  await withDb(context, async (db) => {
    const result = await db.timeseries(collection, {
      function: function_ as "count" | "sum" | "avg" | "min" | "max",
      bucket: bucket as "hour" | "day" | "week" | "month",
      field,
      filter,
      from,
      to,
    });
    writeJson(context.stdout, result, context.pretty);
  });
}

export async function withDb(
  context: CliContext,
  callback: (db: ThingD) => Promise<void>
): Promise<void> {
  const connection = resolveConnection(context);
  const db = await ThingD.open({
    path: connection.path,
    url: connection.cloud ? connection.path : undefined,
    driver: connection.driver,
    authToken: connection.authToken,
    instanceSlug: connection.instanceSlug,
    encryption: connection.encryptionKey ? { key: connection.encryptionKey } : undefined,
  });

  try {
    await callback(db);
  } finally {
    await db.close();
  }
}

function buildMemoryObject(parsed: ParsedArgs, id: string): MemoryObject {
  const data = stringFlag(parsed, "data");
  const text = stringFlag(parsed, "text");

  if (data === undefined && text === undefined) {
    throw new Error("objects put requires --text or --data");
  }

  return {
    ...(data === undefined ? {} : parseJsonRecord(data)),
    id,
    ...(text === undefined ? {} : { text }),
  };
}

function buildMemoryEvent(parsed: ParsedArgs, type: string): MemoryEvent {
  const data = stringFlag(parsed, "data");
  const text = stringFlag(parsed, "text");

  return {
    ...(data === undefined ? {} : parseJsonRecord(data)),
    type,
    ...(text === undefined ? {} : { text }),
  };
}

export function resolveConnection(context: CliContext): ConnectionOptions {
  const explicitUrl = stringFlag(context.parsed, "url");
  const environmentUrl = context.env.THINGD_URL;
  const url = explicitUrl ?? environmentUrl;
  const path =
    url ?? stringFlag(context.parsed, "path") ?? context.env.THINGD_PATH ?? defaultThingdDbPath();
  let cloud = isCloudPath(path);
  let driver = parseDriver(stringFlag(context.parsed, "driver") ?? context.env.THINGD_DRIVER);

  if (!driver) {
    if (cloud) {
      driver = "cloud";
    } else if (path !== ":memory:") {
      driver = "native";
    } else {
      driver = "memory";
    }
  }

  if (driver === "cloud") {
    cloud = true;
  }

  if (!cloud && path === defaultThingdDbPath()) {
    ensureThingdDir();
  }

  // Fall back to saved cloud config when no explicit URL/token is provided
  // An environment URL commonly points at the Cloud API base. It must not
  // disable the saved project/instance routing; only an explicit --url is a
  // request to bypass that routing.
  const cloudCfg = cloud && !explicitUrl ? readCloudConfig() : null;

  if (driver === "cloud" && !url && !cloudCfg) {
    context.stderr.write(
      `${pc.red("Not logged in.")} Run ${pc.cyan("thingd cloud login")} first, or use ${pc.cyan("--url")} and ${pc.cyan("--auth-token")} to connect directly.\n`
    );
    throw new Error("not_logged_in");
  }

  const resolvedAuthToken =
    stringFlag(context.parsed, "auth-token") ??
    context.env.THINGD_AUTH_TOKEN ??
    cloudCfg?.userToken ??
    cloudCfg?.apiKey ??
    cloudCfg?.token;

  // Prefer instanceUrl (resolved MCP endpoint) over raw cloudCfg.url (API base)
  const resolvedCloudUrl = cloudCfg ? resolveCloudUrl(cloudCfg) : undefined;
  const effectiveCloudUrl =
    resolvedCloudUrl && driver === "cloud" ? deriveRestUrl(resolvedCloudUrl) : resolvedCloudUrl;
  const normalized = (value: string | undefined): string | undefined => {
    if (value === undefined) {
      return undefined;
    }
    let end = value.length;
    while (end > 0 && value.charCodeAt(end - 1) === 47) {
      end -= 1;
    }
    return value.slice(0, end).toLowerCase();
  };
  const useSavedInstance = Boolean(
    effectiveCloudUrl &&
      !explicitUrl &&
      (!environmentUrl || !cloudCfg?.url || normalized(environmentUrl) === normalized(cloudCfg.url))
  );
  const savedInstanceUrl = useSavedInstance ? effectiveCloudUrl : undefined;

  return {
    path: savedInstanceUrl ?? path,
    driver,
    authToken: resolvedAuthToken,
    cloud,
    instanceSlug: cloudCfg?.instanceSlug,
    encryptionKey: context.env.THINGD_ENCRYPTION_KEY,
  };
}

function parseArgs(args: string[]): ParsedArgs {
  const tokens: string[] = [];
  const flags = new Map<string, string[]>();
  const booleans = new Set<string>();

  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];

    if (arg === undefined) {
      continue;
    }

    if (arg === "-" || !arg.startsWith("-")) {
      tokens.push(arg);
      continue;
    }

    const name = arg.replace(/^-+/, "");
    const next = args[index + 1];

    if (BOOLEAN_FLAGS.has(name)) {
      booleans.add(name);
      continue;
    }

    if (next === undefined || (next !== "-" && next.startsWith("-"))) {
      booleans.add(name);
      continue;
    }

    addFlagValue(flags, name, next);
    index += 1;
  }

  return {
    tokens,
    flags,
    booleans,
  };
}

function addFlagValue(flags: Map<string, string[]>, name: string, value: string): void {
  const values = flags.get(name) ?? [];
  values.push(value);
  flags.set(name, values);
}

export function hasFlag(parsed: ParsedArgs, name: string): boolean {
  return parsed.booleans.has(name) || parsed.flags.has(name);
}

export function stringFlag(parsed: ParsedArgs, name: string): string | undefined {
  return parsed.flags.get(name)?.at(-1);
}

export function stringFlags(parsed: ParsedArgs, name: string): string[] | undefined {
  const values = parsed.flags.get(name);
  return values && values.length > 0 ? values : undefined;
}

export function requiredFlag(parsed: ParsedArgs, name: string): string {
  const value = stringFlag(parsed, name);
  if (value === undefined) {
    throw new Error(`Missing required flag: --${name}`);
  }
  return value;
}

export function optionalToken(parsed: ParsedArgs, index: number): string | undefined {
  return parsed.tokens[index];
}

export function requiredToken(parsed: ParsedArgs, index: number, name: string): string {
  const value = optionalToken(parsed, index);
  if (!value) {
    throw new Error(`Missing required argument: ${name}`);
  }
  return value;
}

function optionalInt(parsed: ParsedArgs, name: string): number | undefined {
  const value = stringFlag(parsed, name);
  if (value === undefined) {
    return undefined;
  }

  const parsedValue = Number.parseInt(value, 10);
  if (!Number.isSafeInteger(parsedValue) || parsedValue < 0) {
    throw new Error(`--${name} must be a non-negative integer`);
  }
  return parsedValue;
}

function parseDriver(value: string | undefined): ThingDDriver | undefined {
  if (value === undefined) {
    return undefined;
  }

  if (value === "memory" || value === "native" || value === "cloud") {
    return value;
  }

  throw new Error(`Unsupported driver: ${value}`);
}

function parseJsonRecord(value: string): Record<string, unknown> {
  const parsed = JSON.parse(value) as unknown;
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("Expected a JSON object");
  }
  return parsed as Record<string, unknown>;
}

function compactOptions<T extends Record<string, unknown>>(options: T): T {
  return Object.fromEntries(
    Object.entries(options).filter(([, value]) => value !== undefined)
  ) as T;
}

function limitItems<T>(items: T[], limit: number | undefined): T[] {
  return limit === undefined ? items : items.slice(0, limit);
}

function isCloudPath(path: string): boolean {
  return path.startsWith("http://") || path.startsWith("https://") || path.startsWith("thingd://");
}

function resolveCloudMcpUrl(value: string): string {
  const url = new URL(normalizeCloudUrl(value));

  if (url.pathname === "" || url.pathname === "/") {
    url.pathname = "/mcp";
  }

  return url.toString();
}

function resolveCloudBaseUrl(value: string): string {
  const url = new URL(normalizeCloudUrl(value));

  if (url.pathname === "/mcp") {
    url.pathname = "/";
  }

  return url.toString();
}

function normalizeCloudUrl(value: string): string {
  return value.startsWith("thingd://") ? `http://${value.slice("thingd://".length)}` : value;
}

async function fetchJson(url: URL, authToken: string | undefined): Promise<unknown> {
  validateCredentialUrl(url.toString(), Boolean(authToken));
  const response = await fetch(url, {
    redirect: authToken ? "error" : "follow",
    headers: authToken
      ? {
          Authorization: `Bearer ${authToken}`,
        }
      : undefined,
  });

  if (!response.ok) {
    throw new Error(`HTTP ${response.status} from ${url.toString()}`);
  }

  return response.json() as Promise<unknown>;
}

export function writeJson(target: WritableLike, data: unknown, pretty: boolean): void {
  target.write(`${JSON.stringify(data, null, pretty ? 2 : 0)}\n`);
}

export function writeText(target: WritableLike, text: string): void {
  target.write(text.endsWith("\n") ? text : `${text}\n`);
}

function resolveCliPath(): string {
  const scriptPath = process.argv[1];
  if (!scriptPath) {
    throw new Error("Could not detect thingd CLI path from process.argv[1].");
  }
  try {
    return realpathSync(resolve(scriptPath));
  } catch {
    return resolve(scriptPath);
  }
}

async function runDashboard(context: CliContext): Promise<void> {
  const portStr = stringFlag(context.parsed, "port");
  const port = portStr ? Number.parseInt(portStr, 10) : 8758;

  if (Number.isNaN(port) || port <= 0) {
    throw new Error("--port must be a positive integer");
  }

  const connection = resolveConnection(context);
  context.stderr.write(
    `\n${pc.bold(pc.blue("thingd Inspector Dashboard"))}\n` +
      `Starting local REST server on ${pc.cyan(`http://localhost:${port}`)}...\n` +
      `Database path: ${pc.green(connection.path)}\n` +
      `Storage engine: ${pc.cyan(connection.driver || "memory")}\n\n`
  );

  const { startDashboardServer } = await import("./dashboard/server.js");
  const { server: _server, accessToken, close } = await startDashboardServer(connection, port);

  context.stderr.write(
    `${pc.green("✔ Dashboard successfully loaded.")}\n` +
      `Opening browser... (Press ${pc.yellow("Ctrl+C")} to stop the server)\n\n`
  );

  await openBrowser(`http://localhost:${port}/#access_token=${accessToken}`);

  return new Promise<void>((_resolve) => {
    process.on("SIGINT", async () => {
      await close();
      process.exit(0);
    });
    process.on("SIGTERM", async () => {
      await close();
      process.exit(0);
    });
  });
}

async function openBrowser(url: string): Promise<void> {
  const { execFile } = await import("node:child_process");
  if (process.platform === "darwin") {
    execFile("open", [url], () => {});
  } else if (process.platform === "win32") {
    execFile("cmd", ["/c", "start", "", url], () => {});
  } else {
    execFile("xdg-open", [url], () => {});
  }
}

let isMain = false;
if (process.argv[1]) {
  try {
    isMain = import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href;
  } catch {
    // Ignore realpath resolution errors.
  }
}

if (isMain) {
  runCli()
    .then((code) => {
      if (code !== 0) {
        process.exit(code);
      }
    })
    .catch((error) => {
      console.error(error);
      process.exit(1);
    });
}
