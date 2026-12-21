import os from "node:os";
import process from "node:process";
import { performance } from "node:perf_hooks";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { HttpThingStore } from "../dist/client/http-thing-store.js";

const baseUrl = process.env.THINGD_BENCH_URL ?? "http://127.0.0.1:17777";
const authToken = process.env.THINGD_BENCH_TOKEN;
const iterations = readPositiveInt("THINGD_BENCH_ITERS", 300);
const repetitions = readPositiveInt("THINGD_BENCH_REPETITIONS", 3);
const concurrency = readPositiveInt("THINGD_BENCH_CONCURRENCY", 1);
const objectCount = readPositiveInt("THINGD_BENCH_OBJECTS", 1_000);
const adapterSelection = process.env.THINGD_BENCH_ADAPTER ?? "both";
const selectedOperations = new Set((process.env.THINGD_BENCH_OPERATIONS ?? "").split(",").filter(Boolean));
const warmup = Math.min(25, iterations);
const stream = "api-benchmark-events";
const queue = "api-benchmark-jobs";

if (!authToken) {
  throw new Error("Set THINGD_BENCH_TOKEN to the isolated local server token.");
}

const results = [];
const rest = await HttpThingStore.open({ url: baseUrl, authToken });
for (const name of adapterSelection === "both" ? ["rest", "mcp"] : [adapterSelection]) {
  await seed(rest, name);
}
if (adapterSelection !== "mcp") { results.push(...(await measureRest(rest))); }

const client = new Client({ name: "thingd-api-benchmark", version: "1.0.0" });
const transport = new StreamableHTTPClientTransport(new URL(`${baseUrl}/mcp`), {
  requestInit: { headers: { Authorization: `Bearer ${authToken}` } },
});
await client.connect(transport);
try {
  if (adapterSelection !== "rest") { results.push(...(await measureMcp(client))); }
} finally {
  await client.close();
}

const report = {
  benchmark: "thingd-sidecar-api",
  generatedAt: new Date().toISOString(),
  target: new URL(baseUrl).origin,
  scope: "local Thingd sidecar REST SDK and MCP protocol SDK callTool paths; excludes Cloud gateway/auth/proxy",
  mcpResultParsing: "excluded; MCP is measured through the protocol SDK",
  comparisonNotes: [
    "REST and MCP list object shapes and response envelopes differ.",
    "Writes include the sidecar's REST replication or MCP audit bookkeeping.",
  ],
  dataset: { objectsPerAdapter: objectCount, objectPayloadBytes: 256 },
  settings: { iterations, repetitions, warmupPerOperation: warmup, concurrency },
  selection: { adapter: adapterSelection, operations: [...selectedOperations] },
  server: {
    revision: process.env.THINGD_BENCH_SERVER_REV ?? "unknown",
    storage: process.env.THINGD_BENCH_STORAGE ?? "unknown",
    searchMode: process.env.THINGD_BENCH_SEARCH_MODE ?? "unknown",
    rateLimit: process.env.THINGD_BENCH_RATE_LIMIT ?? "unknown",
    journalMaxBytes: process.env.THINGD_BENCH_JOURNAL_MAX_BYTES ?? "unknown",
  },
  host: { platform: os.platform(), arch: os.arch(), cpus: os.cpus().length },
  results,
};

process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);

async function seed(store, adapter) {
  const namespace = `bench-${adapter}`;
  const collection = collectionFor(adapter);
  const batchSize = 100;
  for (let offset = 0; offset < objectCount; offset += batchSize) {
    const objects = Array.from({ length: Math.min(batchSize, objectCount - offset) }, (_, i) => ({
      id: `${namespace}-${offset + i}`,
      content: `thingd performance benchmark synthetic record ${offset + i}`,
      category: offset % 8,
      payload: "x".repeat(256),
    }));
    await putSeedBatchWithMaintenanceRetry(store, collection, objects);
  }

  const needsQueueSeed =
    selectedOperations.size === 0 || [...selectedOperations].some((operation) => operation.startsWith("queue_"));
  if (needsQueueSeed) {
    const queueJobs = warmup + iterations * repetitions;
    for (let offset = 0; offset < queueJobs; offset += batchSize) {
      const count = Math.min(batchSize, queueJobs - offset);
      await Promise.all(
        Array.from({ length: count }, (_, i) =>
          store.pushJob(`${queue}-${adapter}`, { sequence: offset + i, payload: "x".repeat(64) })
        )
      );
    }
  }
}

async function putSeedBatchWithMaintenanceRetry(store, collection, objects) {
  const retryDeadline = performance.now() + 120_000;
  while (true) {
    try {
      await store.putBatch(collection, objects);
      return;
    } catch (error) {
      if (!error.message.includes("storage maintenance is active") || performance.now() >= retryDeadline) {
        throw error;
      }
      await new Promise((resolve) => setTimeout(resolve, 250));
    }
  }
}

async function measureRest(store) {
  const collection = collectionFor("rest");
  return measureAdapter("rest", (sequence) => ({
    object_put: () =>
      store.put(collection, {
        id: `rest-write-${sequence()}`,
        content: "synthetic benchmark write",
        payload: "x".repeat(256),
      }),
    object_put_batch_50: () =>
      store.putBatch(
        collection,
        Array.from({ length: 50 }, (_, i) => ({
          id: `rest-batch-${sequence() * 50 + i}`,
          content: "synthetic benchmark batch write",
          payload: "x".repeat(256),
        }))
      ),
    object_get: () => store.get(collection, `bench-rest-${sequence() % objectCount}`),
    object_list_100: () => store.listObjects(collection, { limit: 100 }),
    search_top_20: () =>
      store.search("performance benchmark synthetic", { collections: [collection], limit: 20 }),
    event_append: () =>
      store.appendEvent(`${stream}-rest`, {
        type: "benchmark.event",
        text: "synthetic event payload",
        payload: "x".repeat(128),
      }),
    event_list_100: () => store.listEvents(`${stream}-rest`, { limit: 100 }),
    queue_push: () => store.pushJob(`${queue}-rest`, { payload: "x".repeat(64) }),
    queue_claim: () => store.claimJob(`${queue}-rest`),
  }));
}

async function measureMcp(client) {
  const collection = collectionFor("mcp");
  const call = (name, args) => client.callTool({ name, arguments: args }).then((result) => {
    if (result.isError) {
      throw new Error(`${name} returned an MCP tool error`);
    }
    return result;
  });
  return measureAdapter("mcp", (sequence) => ({
    object_put: () =>
      call("thing_put", {
        collection,
        object: {
          id: `mcp-write-${sequence()}`,
          content: "synthetic benchmark write",
          payload: "x".repeat(256),
        },
      }),
    object_put_batch_50: () =>
      call("thing_objects_put_batch", {
        collection,
        objects: Array.from({ length: 50 }, (_, i) => ({
          id: `mcp-batch-${sequence() * 50 + i}`,
          content: "synthetic benchmark batch write",
          payload: "x".repeat(256),
        })),
      }),
    object_get: () => call("thing_get", { collection, id: `bench-mcp-${sequence() % objectCount}` }),
    object_list_100: () => call("thing_objects_list", { collection, limit: 100 }),
    search_top_20: () =>
      call("thing_search", {
        query: "performance benchmark synthetic",
        collections: [collection],
        limit: 20,
      }),
    event_append: () =>
      call("thing_events_append", {
        stream: `${stream}-mcp`,
        event: {
          type: "benchmark.event",
          text: "synthetic event payload",
          payload: "x".repeat(128),
        },
      }),
    event_list_100: () => call("thing_events_list", { stream: `${stream}-mcp`, limit: 100 }),
    queue_push: () => call("thing_queue_push", { queue: `${queue}-mcp`, payload: { payload: "x".repeat(64) } }),
    queue_claim: () => call("thing_queue_claim", { queue: `${queue}-mcp` }),
  }));
}

async function measureAdapter(adapter, makeOperations) {
  let sequence = 0;
  const operations = makeOperations(() => sequence++);

  const measured = [];
  for (const [operation, run] of Object.entries(operations)) {
    if (selectedOperations.size > 0 && !selectedOperations.has(operation)) { continue; }
    for (let i = 0; i < warmup; i++) {
      try {
        await run();
      } catch (error) {
        throw new Error(`${adapter} ${operation} warmup failed: ${error.message}`, { cause: error });
      }
    }
    for (let repetition = 0; repetition < repetitions; repetition++) {
      let latencies;
      try {
        latencies = await runSamples(run, iterations, concurrency);
      } catch (error) {
        throw new Error(`${adapter} ${operation} measurement failed: ${error.message}`, {
          cause: error,
        });
      }
      measured.push({
        adapter,
        operation,
        samples: latencies.latencies.length,
        concurrency,
        throughputOpsPerSec: round((latencies.latencies.length * 1_000) / latencies.elapsedMs),
        latencyMs: {
          p50: round(percentile(latencies.latencies, 0.5)),
          p95: round(percentile(latencies.latencies, 0.95)),
          p99: round(percentile(latencies.latencies, 0.99)),
          max: round(Math.max(...latencies.latencies)),
        },
      });
    }
  }
  return measured;
}

async function runSamples(run, count, workers) {
  const latencies = new Array(count);
  let cursor = 0;
  const started = performance.now();
  await Promise.all(
    Array.from({ length: Math.min(workers, count) }, async () => {
      while (true) {
        const index = cursor++;
        if (index >= count) {
          return;
        }
        const started = performance.now();
        await run();
        latencies[index] = performance.now() - started;
      }
    })
  );
  return { latencies, elapsedMs: performance.now() - started };
}

function percentile(values, fraction) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.ceil(sorted.length * fraction) - 1)];
}

function round(value) {
  return Number(value.toFixed(3));
}

function collectionFor(adapter) {
  return `api-benchmark-${adapter}`;
}

function readPositiveInt(name, fallback) {
  const value = process.env[name];
  if (!value) {
    return fallback;
  }
  const parsed = Number.parseInt(value, 10);
  if (!Number.isSafeInteger(parsed) || parsed < 1) {
    throw new Error(`${name} must be a positive integer.`);
  }
  return parsed;
}
