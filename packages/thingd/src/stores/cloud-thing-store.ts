import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import type { CallToolResult } from "@modelcontextprotocol/sdk/types.js";
import { decodeAtomicWriteResult } from "../atomic-write.js";
import { validateCredentialUrl } from "../credential-url.js";
import { normalizeQueueJob } from "../queue-record.js";
import type {
  AtomicWriteRequest,
  AtomicWriteResult,
  EventPage,
  ListEventsOptions,
  ListEventsPageOptions,
  ListObjectsOptions,
  MemoryEvent,
  MemoryObject,
  MemorySearchOptions,
  MemorySearchResult,
  PutOptions,
  QueueClaimOptions,
  QueueJob,
  QueueJobOptions,
  QueueJobPayload,
  QueueJobResult,
  QueueNackOptions,
  StoredMemoryEvent,
  StoredMemoryObject,
  ThingDeleteResult,
  ThingStore,
  VectorSearchHit,
  VectorSearchOptions,
} from "../types.js";
import { SDK_VERSION } from "../version.js";

export type CloudThingStoreOptions = {
  url: string;
  authToken?: string;
  clientName?: string;
  clientVersion?: string;
};

export class CloudThingStore implements ThingStore {
  async atomicWrite(request: AtomicWriteRequest): Promise<AtomicWriteResult> {
    // A lost response has an unknown outcome. Never replay a write automatically.
    return decodeAtomicWriteResult(await this.callToolOnce("thing_atomic_write", request, false));
  }
  static async open(urlOrOptions: string | CloudThingStoreOptions): Promise<CloudThingStore> {
    const options =
      typeof urlOrOptions === "string"
        ? {
            url: urlOrOptions,
          }
        : urlOrOptions;
    const client = new Client({
      name: options.clientName ?? "thingd-node-sdk",
      version: options.clientVersion ?? SDK_VERSION,
    });
    const transport = new StreamableHTTPClientTransport(
      validateCredentialUrl(resolveMcpUrl(options.url), Boolean(options.authToken)),
      {
        requestInit: options.authToken
          ? {
              redirect: "error",
              headers: {
                Authorization: `Bearer ${options.authToken}`,
              },
            }
          : undefined,
      }
    );

    await client.connect(transport);

    return new CloudThingStore(client, options);
  }

  private constructor(
    private client: Client,
    private readonly connectOptions: CloudThingStoreOptions
  ) {}

  /**
   * Explicitly reconnect the transport — useful if you detect the connection
   * has dropped and want to recover without recreating the store.
   */
  async reconnect(): Promise<void> {
    try {
      await this.client.close();
    } catch {
      // ignore close errors
    }
    const client = new Client({
      name: this.connectOptions.clientName ?? "thingd-node-sdk",
      version: this.connectOptions.clientVersion ?? SDK_VERSION,
    });
    const transport = new StreamableHTTPClientTransport(
      validateCredentialUrl(
        resolveMcpUrl(this.connectOptions.url),
        Boolean(this.connectOptions.authToken)
      ),
      {
        requestInit: this.connectOptions.authToken
          ? {
              redirect: "error",
              headers: { Authorization: `Bearer ${this.connectOptions.authToken}` },
            }
          : undefined,
      }
    );
    await client.connect(transport);
    this.client = client;
  }

  put(collection: string, object: MemoryObject, options?: PutOptions): Promise<StoredMemoryObject> {
    return this.callTool("thing_put", {
      collection,
      object,
      ...(options?.expectedVersion !== undefined
        ? { expectedVersion: options.expectedVersion }
        : {}),
    });
  }

  get<T = StoredMemoryObject>(collection: string, id: string): Promise<T | null> {
    return this.callTool("thing_get", {
      collection,
      id,
    });
  }

  getBatch<T = StoredMemoryObject>(collection: string, ids: string[]): Promise<(T | null)[]> {
    return this.callTool("thing_objects_get_batch", { collection, ids });
  }

  delete(collection: string, id: string): Promise<ThingDeleteResult> {
    return this.callTool("thing_delete", {
      collection,
      id,
    });
  }

  listObjects<T = StoredMemoryObject>(
    collection: string,
    options?: ListObjectsOptions
  ): Promise<T[]> {
    const params: Record<string, unknown> = { collection };
    if (options?.filter) {
      params.filter = options.filter;
    }
    if (options?.sortBy) {
      params.sortBy = options.sortBy;
    }
    if (options?.limit) {
      params.limit = options.limit;
    }
    if (options?.offset) {
      params.offset = options.offset;
    }
    return this.callTool("thing_objects_list", params);
  }

  appendEvent(stream: string, event: MemoryEvent): Promise<StoredMemoryEvent> {
    return this.callTool("thing_events_append", {
      stream,
      event,
    });
  }

  listEvents<T = StoredMemoryEvent>(stream?: string, options?: ListEventsOptions): Promise<T[]> {
    const params: Record<string, unknown> = {};
    if (stream) {
      params.stream = stream;
    }
    if (options?.fromSequence) {
      params.fromSequence = options.fromSequence;
    }
    if (options?.limit) {
      params.limit = options.limit;
    }
    if (options?.since) {
      params.since = options.since;
    }
    return this.callTool("thing_events_list", params);
  }

  listEventsPage<T = StoredMemoryEvent>(
    stream: string,
    options?: ListEventsPageOptions
  ): Promise<EventPage<T>> {
    return this.callTool("thing_events_page", {
      stream,
      cursor: options?.cursor,
      limit: options?.limit,
      since: options?.since,
    });
  }

  async pushJob(
    queue: string,
    payload: QueueJobPayload,
    options: QueueJobOptions = {}
  ): Promise<QueueJob> {
    const job = await this.callTool<QueueJob>("thing_queue_push", {
      queue,
      payload,
      idempotencyKey: options.idempotencyKey,
      maxAttempts: options.maxAttempts,
      delayMs: options.delayMs,
      priority: options.priority,
    });
    return normalizeQueueJob(job);
  }

  async claimJob(queue: string, options: QueueClaimOptions = {}): Promise<QueueJob | null> {
    const job = await this.callTool<QueueJob | null>("thing_queue_claim", {
      queue,
      leaseMs: options.leaseMs,
    });
    return job ? normalizeQueueJob(job) : null;
  }

  async claimJobs(
    queue: string,
    limit: number,
    options: QueueClaimOptions = {}
  ): Promise<QueueJob[]> {
    const jobs = await this.callTool<QueueJob[]>("thing_queue_claim_batch", {
      queue,
      limit,
      leaseMs: options.leaseMs,
    });
    return jobs.map(normalizeQueueJob);
  }

  async ackJob(queue: string, jobId: string, leaseId?: string): Promise<QueueJobResult> {
    const result = await this.callTool<QueueJob | QueueJobResult>("thing_queue_ack", {
      queue,
      id: jobId,
      leaseId,
    });
    return "ok" in result ? result : { ok: true, job: normalizeQueueJob(result) };
  }

  async ackJobs(queue: string, jobIds: string[]): Promise<QueueJob[]> {
    const jobs = await this.callTool<QueueJob[]>("thing_queue_ack_batch", {
      queue,
      ids: jobIds,
    });
    return jobs.map(normalizeQueueJob);
  }

  async nackJob(
    queue: string,
    jobId: string,
    options: QueueNackOptions = {}
  ): Promise<QueueJobResult> {
    const result = await this.callTool<QueueJob | QueueJobResult>("thing_queue_nack", {
      queue,
      id: jobId,
      delayMs: options.delayMs,
      error: options.error,
      leaseId: options.leaseId,
    });
    return "ok" in result ? result : { ok: true, job: normalizeQueueJob(result) };
  }

  async listJobs(queue: string): Promise<QueueJob[]> {
    const jobs = await this.callTool<QueueJob[]>("thing_queue_list", {
      queue,
    });
    return jobs.map(normalizeQueueJob);
  }

  async listDeadJobs(queue: string): Promise<QueueJob[]> {
    const jobs = await this.callTool<QueueJob[]>("thing_queue_dead", {
      queue,
    });
    return jobs.map(normalizeQueueJob);
  }

  search(query: string, options: MemorySearchOptions = {}): Promise<MemorySearchResult[]> {
    return this.callTool("thing_search", {
      query,
      collections: options.collections,
      limit: options.limit,
      filter: options.filter,
    });
  }

  vectorSearch(
    collection: string,
    queryVector: number[],
    options: VectorSearchOptions = {}
  ): Promise<VectorSearchHit[]> {
    return this.callTool("thing_vector_search", {
      collection,
      vector: queryVector,
      topK: options.topK,
      filter: options.filter,
    });
  }

  async countObjects(): Promise<number> {
    return this.callTool("thing_count_objects", {});
  }

  async countObjectsInCollection(collection: string): Promise<number> {
    return this.callTool("thing_count_objects_in_collection", { collection });
  }

  async countEvents(): Promise<number> {
    return this.callTool("thing_count_events", {});
  }

  async countActiveJobs(): Promise<number> {
    return this.callTool("thing_count_active_jobs", {});
  }

  async countDeadJobs(): Promise<number> {
    return this.callTool("thing_count_dead_jobs", {});
  }

  async countLinks(): Promise<number> {
    const res = (await this.restGet("/v1/counts/links")) as { data?: { count?: number } };
    return res.data?.count ?? 0;
  }

  async putBatch(
    collection: string,
    objects: import("../types.js").MemoryObject[]
  ): Promise<import("../types.js").StoredMemoryObject[]> {
    return this.callTool("thing_objects_put_batch", { collection, objects });
  }

  async deleteBatch(collection: string, ids: string[]): Promise<number> {
    const res = await this.callTool<{ deleted: number }>("thing_objects_delete_batch", {
      collection,
      ids,
    });
    return res.deleted;
  }

  async createLink(
    fromRef: string,
    linkType: string,
    toRef: string,
    weight?: number,
    metadataJson?: string
  ): Promise<import("../types.js").Link> {
    const body: Record<string, unknown> = { fromRef, linkType, toRef };
    if (weight !== undefined) {
      body.weight = weight;
    }
    if (metadataJson !== undefined) {
      body.metadataJson = metadataJson;
    }
    const res = (await this.restPost("/v1/links", body)) as { data: import("../types.js").Link };
    return res.data;
  }

  async deleteLink(id: string): Promise<boolean> {
    try {
      await this.restDelete(`/v1/links/${encodeURIComponent(id)}`);
      return true;
    } catch (err) {
      if (err instanceof Error && err.message.includes("404")) {
        return false;
      }
      throw err;
    }
  }

  async getLink(id: string): Promise<import("../types.js").Link | null> {
    try {
      const res = (await this.restGet(`/v1/links/${encodeURIComponent(id)}`)) as {
        data?: import("../types.js").Link;
      };
      return res.data ?? null;
    } catch (err) {
      if (err instanceof Error && err.message.includes("404")) {
        return null;
      }
      throw err;
    }
  }

  async getNeighbors(
    reference: string,
    direction: import("../types.js").LinkDirection,
    options: import("../types.js").LinkQueryOptions
  ): Promise<import("../types.js").Link[]> {
    const params = new URLSearchParams({ reference, direction: direction || "Both" });
    if (options.linkType) {
      params.set("linkType", options.linkType);
    }
    if (options.limit !== undefined) {
      params.set("limit", String(options.limit));
    }
    const res = (await this.restGet(`/v1/links?${params.toString()}`)) as {
      data?: import("../types.js").Link[];
    };
    return res.data ?? [];
  }

  async listCollections(): Promise<string[]> {
    return this.callTool("thing_list_collections", {});
  }

  async listStreams(): Promise<string[]> {
    return this.callTool("thing_list_streams", {});
  }

  async listQueues(): Promise<string[]> {
    return this.callTool("thing_list_queues", {});
  }

  async createIndex(collection: string, field: string): Promise<void> {
    await this.callTool("thing_create_index", { collection, field });
  }

  async createUniqueIndex(collection: string, field: string): Promise<void> {
    await this.callTool("thing_create_index", { collection, field, unique: true });
  }

  async deleteIndex(collection: string, field: string): Promise<boolean> {
    return this.callTool("thing_delete_index", { collection, field });
  }

  async listIndexes(): Promise<Array<[string, string]>> {
    return this.callTool("thing_list_indexes", {});
  }

  async close(): Promise<void> {
    await this.client.close();
  }

  walCheckpoint(): import("../types.js").WalCheckpointResult {
    throw new Error("WAL checkpoint is not supported for cloud storage driver");
  }

  private async callTool<T>(name: string, args: Record<string, unknown>): Promise<T> {
    return this.callToolOnce<T>(name, args, true);
  }

  private restBaseUrl(): string {
    const url = resolveMcpUrl(this.connectOptions.url);
    validateCredentialUrl(url, Boolean(this.connectOptions.authToken));
    return url.replace(/\/mcp$/, "");
  }

  private authHeaders(): Record<string, string> {
    if (this.connectOptions.authToken) {
      return { Authorization: `Bearer ${this.connectOptions.authToken}` };
    }
    return {};
  }

  private async restGet(path: string): Promise<unknown> {
    const base = this.restBaseUrl();
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 30_000);
    try {
      const res = await fetch(`${base}${path}`, {
        redirect: this.connectOptions.authToken ? "error" : "follow",
        headers: this.authHeaders(),
        signal: controller.signal,
      });
      if (!res.ok) {
        throw new Error(`REST request failed: ${res.status} ${res.statusText}`);
      }
      return res.json();
    } finally {
      clearTimeout(timeout);
    }
  }

  private async restPost(path: string, body: unknown): Promise<unknown> {
    const base = this.restBaseUrl();
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 30_000);
    try {
      const res = await fetch(`${base}${path}`, {
        redirect: this.connectOptions.authToken ? "error" : "follow",
        method: "POST",
        headers: { ...this.authHeaders(), "Content-Type": "application/json" },
        body: JSON.stringify(body),
        signal: controller.signal,
      });
      if (!res.ok) {
        throw new Error(`REST request failed: ${res.status} ${res.statusText}`);
      }
      return res.json();
    } finally {
      clearTimeout(timeout);
    }
  }

  private async restDelete(path: string): Promise<unknown> {
    const base = this.restBaseUrl();
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 30_000);
    try {
      const res = await fetch(`${base}${path}`, {
        redirect: this.connectOptions.authToken ? "error" : "follow",
        method: "DELETE",
        headers: this.authHeaders(),
        signal: controller.signal,
      });
      if (!res.ok) {
        throw new Error(`REST request failed: ${res.status} ${res.statusText}`);
      }
      const text = await res.text();
      return text ? JSON.parse(text) : null;
    } finally {
      clearTimeout(timeout);
    }
  }

  private async callToolOnce<T>(
    name: string,
    args: Record<string, unknown>,
    retryOnTransportError: boolean
  ): Promise<T> {
    let result: CallToolResult;
    try {
      result = (await this.client.callTool({ name, arguments: args })) as CallToolResult;
    } catch (error) {
      // Transport-level error (connection dropped, ECONNRESET, etc.).
      // Only reconnect+retry for network errors, not API errors.
      if (retryOnTransportError && isTransportError(error)) {
        try {
          await this.reconnect();
        } catch (reconnectError) {
          throw new Error(
            `thingd cloud: transport error calling "${name}" and reconnect failed: ${reconnectError instanceof Error ? reconnectError.message : String(reconnectError)}`
          );
        }
        return this.callToolOnce<T>(name, args, false);
      }
      throw error;
    }

    if (result.isError) {
      const text = result.content.find(
        (part): part is { type: "text"; text: string } => part.type === "text"
      )?.text;
      throw new Error(text ?? `thingd cloud tool "${name}" returned an error`);
    }

    return parseJsonToolResult<T>(result);
  }
}

function resolveMcpUrl(value: string): string {
  const normalized = value.startsWith("thingd://")
    ? `http://${value.slice("thingd://".length)}`
    : value;
  const url = new URL(normalized);

  if (url.pathname === "" || url.pathname === "/") {
    url.pathname = "/mcp";
  }

  return url.toString();
}

function parseJsonToolResult<T>(result: CallToolResult): T {
  const text = result.content.find(
    (part): part is { type: "text"; text: string } =>
      part.type === "text" && typeof part.text === "string"
  )?.text;

  if (!text) {
    throw new Error("thingd cloud tool did not return JSON text content");
  }

  return JSON.parse(text) as T;
}

function isTransportError(error: unknown): boolean {
  if (error instanceof TypeError) {
    return true;
  }
  if (error instanceof Error) {
    const msg = error.message.toLowerCase();
    return (
      msg.includes("econnreset") ||
      msg.includes("econnrefused") ||
      msg.includes("eof") ||
      msg.includes("fetch failed") ||
      msg.includes("network") ||
      msg.includes("timed out") ||
      msg.includes("abort")
    );
  }
  return false;
}
