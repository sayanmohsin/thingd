import { type ChangeSubscriptionOptions, subscribeHttpChanges } from "./change-subscription.js";
import { validateCredentialUrl } from "./credential-url.js";
import { type EventSubscriptionOptions, subscribeHttpEvents } from "./event-subscription.js";
import type {
  AggregateOptions,
  AggregateResult,
  AtomicWriteRequest,
  AtomicWriteResult,
  CollectionSchema,
  EventPage,
  Link,
  LinkDirection,
  LinkQueryOptions,
  ListEventsOptions,
  ListEventsPageOptions,
  ListObjectsOptions,
  MemoryEvent,
  MemoryObject,
  MemoryQueue,
  MemorySearchOptions,
  MemorySearchResult,
  NlqOptions,
  NlqResult,
  QueueClaimOptions,
  QueueJob,
  QueueJobOptions,
  QueueJobPayload,
  QueueJobResult,
  QueueNackOptions,
  SchemaOptions,
  StoredMemoryEvent,
  StoredMemoryObject,
  ThingDeleteResult,
  TimeSeriesOptions,
  TimeSeriesResult,
  VectorSearchHit,
  VectorSearchOptions,
} from "./types.js";

export type ThingdClientOptions = {
  url: string;
  authToken?: string;
};

class HttpResponseError extends Error {
  constructor(
    readonly status: number,
    message: string
  ) {
    super(message);
    this.name = "HttpResponseError";
  }
}

function trimTrailingSlashes(s: string): string {
  let end = s.length;
  while (end > 0 && s.charCodeAt(end - 1) === 47) {
    end--;
  }
  return s.slice(0, end);
}

// The Rust sidecar returns serialized queue bodies and millisecond timestamps.
function normalizeQueueJob(
  value: QueueJob & {
    body?: string;
    availableAtMs?: number;
    leasedAtMs?: number;
    leaseExpiresAtMs?: number;
    completedAtMs?: number;
    deadAtMs?: number;
  }
): QueueJob {
  if (typeof value.body !== "string") {
    return value;
  }
  const iso = (timestamp: number | null | undefined) =>
    timestamp == null ? undefined : new Date(timestamp).toISOString();
  return {
    ...value,
    payload: JSON.parse(value.body) as QueueJobPayload,
    availableAt: iso(value.availableAtMs) ?? value.availableAt,
    leasedAt: iso(value.leasedAtMs),
    leaseExpiresAt: iso(value.leaseExpiresAtMs),
    completedAt: iso(value.completedAtMs),
    deadAt: iso(value.deadAtMs),
  };
}

/**
 * Zero-dependency HTTP client for thingd REST API.
 *
 * Works in any runtime with `fetch()` — browsers, Cloudflare Workers,
 * AWS Lambda, Bun, Deno, Node.js 18+.
 *
 * @example
 * ```ts
 * const client = new ThingdClient({
 *   url: "https://api.thingd.cloud",
 *   authToken: "sk-...",
 * });
 * await client.put("notes", { id: "1", text: "hello" });
 * ```
 */
export class ThingdClient {
  private readonly base: string;

  /** Commit conditional object mutations and events in a single transaction. */
  async atomicWrite(request: AtomicWriteRequest): Promise<AtomicWriteResult> {
    const result = await this.request<{
      objects: Array<{
        key: { collection: string; id: string };
        body: string;
        version: number;
        createdAt: string;
        updatedAt: string;
      }>;
      deleted: Array<{ collection: string; id: string }>;
      events: Array<{
        stream: string;
        eventType: string;
        body: string;
        sequence: number;
        createdAt: string;
        idempotencyKey: string;
      }>;
    }>("POST", "/transactions/atomic", request);
    return {
      objects: result.objects.map((object) => ({
        ...JSON.parse(object.body),
        ...object.key,
        version: object.version,
        createdAt: object.createdAt,
        updatedAt: object.updatedAt,
      })),
      deleted: result.deleted,
      events: result.events.map((event) => ({
        ...JSON.parse(event.body),
        type: event.eventType,
        stream: event.stream,
        id: String(event.sequence),
        sequence: event.sequence,
        createdAt: event.createdAt,
        ...(event.idempotencyKey ? { idempotencyKey: event.idempotencyKey } : {}),
      })),
    };
  }

  constructor(private readonly options: ThingdClientOptions) {
    validateCredentialUrl(options.url, Boolean(options.authToken));
    const base = trimTrailingSlashes(options.url);
    this.base = base.endsWith("/v1") ? base : `${base}/v1`;
  }

  private get token(): string | undefined {
    return this.options.authToken;
  }

  private async request<T>(method: string, path: string, body?: unknown): Promise<T> {
    validateCredentialUrl(this.base, Boolean(this.token));
    const headers: Record<string, string> = {};
    if (body) {
      headers["content-type"] = "application/json";
    }
    if (this.token) {
      headers.authorization = `Bearer ${this.token}`;
    }

    const res = await fetch(`${this.base}${path}`, {
      method,
      headers,
      redirect: this.token ? "error" : "follow",
      body: body ? JSON.stringify(body) : undefined,
    });

    if (!res.ok) {
      const json = await res.json().catch(() => null);
      const error = json?.error;
      const message =
        typeof error === "string" ? error : error?.detail || error?.message || error?.title;
      throw new HttpResponseError(
        res.status,
        typeof message === "string" && message ? message : `HTTP ${res.status}`
      );
    }

    const json = await res.json();
    return json.data as T;
  }

  // ── Objects ──────────────────────────────────────────

  async put(collection: string, object: MemoryObject): Promise<StoredMemoryObject> {
    return this.request(
      "PUT",
      `/objects/${encodeURIComponent(collection)}/${encodeURIComponent(object.id)}`,
      object
    );
  }

  async get<T = StoredMemoryObject>(collection: string, id: string): Promise<T | null> {
    try {
      return await this.request<T>(
        "GET",
        `/objects/${encodeURIComponent(collection)}/${encodeURIComponent(id)}`
      );
    } catch (err) {
      if (err instanceof HttpResponseError && err.status === 404) {
        return null;
      }
      throw err;
    }
  }

  async delete(collection: string, id: string): Promise<ThingDeleteResult> {
    return this.request(
      "DELETE",
      `/objects/${encodeURIComponent(collection)}/${encodeURIComponent(id)}`
    );
  }

  async listObjects<T = StoredMemoryObject>(
    collection: string,
    options?: ListObjectsOptions
  ): Promise<T[]> {
    const params = new URLSearchParams({ collection });
    if (options?.limit) {
      params.set("limit", String(options.limit));
    }
    if (options?.offset) {
      params.set("offset", String(options.offset));
    }
    if (options?.filter) {
      for (const [k, v] of Object.entries(options.filter)) {
        params.set(`filter.${k}`, String(v));
      }
    }
    if (options?.sortBy) {
      params.set("sortBy", options.sortBy.field);
      if (options.sortBy.direction) {
        params.set("sortDir", options.sortBy.direction);
      }
    }
    return this.request("GET", `/objects?${params}`);
  }

  async putBatch(collection: string, objects: MemoryObject[]): Promise<StoredMemoryObject[]> {
    return this.request(
      "PUT",
      `/objects/batch?collection=${encodeURIComponent(collection)}`,
      objects
    );
  }

  async deleteBatch(collection: string, ids: string[]): Promise<number> {
    const result = await this.request<{ deleted: number }>(
      "DELETE",
      `/objects/batch?collection=${encodeURIComponent(collection)}`,
      ids
    );
    return result.deleted;
  }

  // ── Search ───────────────────────────────────────────

  async search(query: string, options: MemorySearchOptions = {}): Promise<MemorySearchResult[]> {
    return this.request("POST", "/search", { query, ...options });
  }

  /** Search objects by vector similarity (cosine similarity). */
  async vectorSearch(
    collection: string,
    queryVector: number[],
    options: VectorSearchOptions = {}
  ): Promise<VectorSearchHit[]> {
    return this.request("POST", "/search/vector", {
      collection,
      vector: queryVector,
      topK: options.topK,
      filter: options.filter,
    });
  }

  // ── Events ───────────────────────────────────────────

  async appendEvent(stream: string, event: MemoryEvent): Promise<StoredMemoryEvent> {
    return this.request("POST", `/events/${encodeURIComponent(stream)}`, event);
  }

  async listEvents<T = StoredMemoryEvent>(
    stream?: string,
    options?: ListEventsOptions
  ): Promise<T[]> {
    const params = new URLSearchParams();
    if (stream) {
      params.set("stream", stream);
    }
    if (options?.fromSequence) {
      params.set("fromSequence", String(options.fromSequence));
    }
    if (options?.limit) {
      params.set("limit", String(options.limit));
    }
    return this.request("GET", `/events?${params}`);
  }

  async listEventsPage<T = StoredMemoryEvent>(
    stream: string,
    options?: ListEventsPageOptions
  ): Promise<EventPage<T>> {
    const params = new URLSearchParams({ stream });
    if (options?.cursor) {
      params.set("cursor", options.cursor);
    }
    if (options?.limit) {
      params.set("limit", String(options.limit));
    }
    if (options?.since) {
      params.set("since", options.since);
    }
    return this.request("GET", `/events/page?${params}`);
  }

  readonly changes = {
    subscribe: (options: ChangeSubscriptionOptions) =>
      subscribeHttpChanges(
        this.base,
        options,
        this.token ? { authorization: `Bearer ${this.token}` } : {}
      ),
  };

  readonly events = {
    append: (stream: string, event: MemoryEvent) => this.appendEvent(stream, event),
    list: <T = StoredMemoryEvent>(stream?: string, options?: ListEventsOptions) =>
      this.listEvents<T>(stream, options),
    listPage: <T = StoredMemoryEvent>(stream: string, options?: ListEventsPageOptions) =>
      this.listEventsPage<T>(stream, options),
    subscribe: (stream: string, options?: EventSubscriptionOptions) =>
      subscribeHttpEvents(
        this.base,
        stream,
        options,
        this.token ? { authorization: `Bearer ${this.token}` } : {}
      ),
  };

  // ── Queues ───────────────────────────────────────────

  async pushJob(
    queue: string,
    payload: QueueJobPayload,
    options: QueueJobOptions = {}
  ): Promise<QueueJob> {
    return normalizeQueueJob(
      await this.request<QueueJob>("POST", `/queues/${encodeURIComponent(queue)}/push`, {
        payload,
        ...options,
      })
    );
  }

  async claimJob(queue: string, options: QueueClaimOptions = {}): Promise<QueueJob | null> {
    const job = await this.request<QueueJob | null>(
      "POST",
      `/queues/${encodeURIComponent(queue)}/claim`,
      options
    );
    return job ? normalizeQueueJob(job) : null;
  }

  async claimJobs(
    queue: string,
    limit: number,
    options: QueueClaimOptions = {}
  ): Promise<QueueJob[]> {
    if (!Number.isSafeInteger(limit) || limit < 0 || limit > 1_000) {
      throw new Error("Queue batch limit must be an integer between 0 and 1000");
    }
    const jobs = await this.request<QueueJob[]>(
      "POST",
      `/queues/${encodeURIComponent(queue)}/claim-batch`,
      {
        ...options,
        limit,
      }
    );
    return jobs.map(normalizeQueueJob);
  }

  async ackJob(queue: string, jobId: string, leaseId?: string): Promise<QueueJobResult> {
    try {
      const job = await this.request<QueueJob>("POST", `/queues/${encodeURIComponent(queue)}/ack`, {
        jobId,
        leaseId,
      });
      return { ok: true, job: normalizeQueueJob(job) };
    } catch (error) {
      if (leaseId !== undefined && error instanceof HttpResponseError && error.status === 409) {
        return { ok: false, reason: "lease_mismatch" };
      }
      throw error;
    }
  }

  async ackJobs(queue: string, jobIds: string[]): Promise<QueueJob[]> {
    if (jobIds.length > 1_000 || new Set(jobIds).size !== jobIds.length) {
      throw new Error("Queue batch ack requires at most 1000 unique job IDs");
    }
    const jobs = await this.request<QueueJob[]>(
      "POST",
      `/queues/${encodeURIComponent(queue)}/ack-batch`,
      {
        jobIds,
      }
    );
    return jobs.map(normalizeQueueJob);
  }

  async nackJob(
    queue: string,
    jobId: string,
    nackOptions: QueueNackOptions = {}
  ): Promise<QueueJobResult> {
    try {
      const job = await this.request<QueueJob>(
        "POST",
        `/queues/${encodeURIComponent(queue)}/nack`,
        {
          jobId,
          ...nackOptions,
        }
      );
      return { ok: true, job: normalizeQueueJob(job) };
    } catch (error) {
      if (
        nackOptions.leaseId !== undefined &&
        error instanceof HttpResponseError &&
        error.status === 409
      ) {
        return { ok: false, reason: "lease_mismatch" };
      }
      throw error;
    }
  }

  async listJobs(queue: string): Promise<QueueJob[]> {
    return (await this.request<QueueJob[]>("GET", `/queues/${encodeURIComponent(queue)}/jobs`)).map(
      normalizeQueueJob
    );
  }

  async listDeadJobs(queue: string): Promise<QueueJob[]> {
    return (await this.request<QueueJob[]>("GET", `/queues/${encodeURIComponent(queue)}/dead`)).map(
      normalizeQueueJob
    );
  }

  queue(name: string): MemoryQueue {
    return {
      push: (payload, options) => this.pushJob(name, payload, options),
      claim: (options) => this.claimJob(name, options),
      claimMany: (limit, options) => this.claimJobs(name, limit, options),
      ack: (jobId, leaseId) => this.ackJob(name, jobId, leaseId),
      ackMany: (jobIds) => this.ackJobs(name, jobIds),
      nack: (jobId, opts) => this.nackJob(name, jobId, opts),
      list: () => this.listJobs(name),
      dead: () => this.listDeadJobs(name),
    };
  }

  // ── Links ────────────────────────────────────────────

  async createLink(
    fromRef: string,
    linkType: string,
    toRef: string,
    weight?: number,
    metadataJson?: string
  ): Promise<Link> {
    return this.request("POST", "/links", {
      fromRef,
      linkType,
      toRef,
      weight,
      metadataJson,
    });
  }

  async deleteLink(id: string): Promise<boolean> {
    const result = await this.request<{ deleted: boolean }>(
      "DELETE",
      `/links/${encodeURIComponent(id)}`
    );
    return result.deleted;
  }

  async getLink(id: string): Promise<Link | null> {
    try {
      return await this.request<Link>("GET", `/links/${encodeURIComponent(id)}`);
    } catch (err) {
      if (err instanceof HttpResponseError && err.status === 404) {
        return null;
      }
      throw err;
    }
  }

  async getNeighbors(
    reference: string,
    direction: LinkDirection = "Both",
    options: LinkQueryOptions = {}
  ): Promise<Link[]> {
    const params = new URLSearchParams({ reference, direction });
    if (options.linkType) {
      params.set("linkType", options.linkType);
    }
    if (options.limit) {
      params.set("limit", String(options.limit));
    }
    return this.request("GET", `/links?${params}`);
  }

  readonly links = {
    create: (
      fromRef: string,
      linkType: string,
      toRef: string,
      weight?: number,
      metadataJson?: string
    ) => this.createLink(fromRef, linkType, toRef, weight, metadataJson),
    delete: (id: string) => this.deleteLink(id),
    get: (id: string) => this.getLink(id),
    neighbors: (reference: string, direction?: LinkDirection, options?: LinkQueryOptions) =>
      this.getNeighbors(reference, direction, options),
  };

  // ── Counts ───────────────────────────────────────────

  async countObjects(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/objects");
    return result.count;
  }

  async countEvents(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/events");
    return result.count;
  }

  async countActiveJobs(): Promise<number> {
    return 0;
  }

  async countDeadJobs(): Promise<number> {
    return 0;
  }

  async countLinks(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/links");
    return result.count;
  }

  // ── Discovery ────────────────────────────────────────

  async listCollections(): Promise<string[]> {
    return this.request("GET", "/collections");
  }

  async listStreams(): Promise<string[]> {
    return this.request("GET", "/streams");
  }

  async listQueues(): Promise<string[]> {
    return this.request("GET", "/queues");
  }

  // ── Aggregate ────────────────────────────────────────

  private async sendAggregateRequest(
    collection: string,
    options: AggregateOptions
  ): Promise<AggregateResult> {
    return this.request("POST", "/aggregate", { collection, ...options });
  }

  readonly aggregate = {
    count: (
      collection: string,
      options: Omit<AggregateOptions, "function"> = {}
    ): Promise<AggregateResult> =>
      this.sendAggregateRequest(collection, { ...options, function: "count" }),

    sum: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.sendAggregateRequest(collection, { ...options, function: "sum", field }),

    avg: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.sendAggregateRequest(collection, { ...options, function: "avg", field }),

    min: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.sendAggregateRequest(collection, { ...options, function: "min", field }),

    max: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.sendAggregateRequest(collection, { ...options, function: "max", field }),
  };

  async timeseries(collection: string, options: TimeSeriesOptions): Promise<TimeSeriesResult> {
    return this.request("POST", "/aggregate/timeseries", {
      collection,
      ...options,
    });
  }

  // ── Schema ───────────────────────────────────────────

  async schema(collection?: string, _options?: SchemaOptions): Promise<CollectionSchema[]> {
    if (collection) {
      return this.request("GET", `/collections/${encodeURIComponent(collection)}/schema`);
    }
    return this.request("GET", "/collections/schema");
  }

  /** Parse and validate a schema source without modifying the database. */
  async validateSchema(source: string): Promise<{ schema: unknown; hash: string }> {
    return this.request("POST", "/schema/validate", { source });
  }

  /** Read the last applied canonical schema metadata. */
  async getSchemaDocument(): Promise<{
    schemaJson: string;
    hash: string;
    updatedAt: string;
  } | null> {
    return this.request("GET", "/schema/current");
  }

  /** Read durable migration records. */
  async listMigrations(): Promise<Array<{ id: string; hash: string; appliedAt: string }>> {
    return this.request("GET", "/migrations");
  }

  // ── NLQ ──────────────────────────────────────────────

  async nlqQuery(question: string, options?: NlqOptions): Promise<NlqResult> {
    return this.request("POST", "/nlq", { question, ...options });
  }

  readonly nlq = {
    query: (question: string, options?: NlqOptions) => this.nlqQuery(question, options),
  };

  // ── Lifecycle ────────────────────────────────────────

  async close(): Promise<void> {}
}
