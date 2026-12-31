import { decodeAtomicWriteResult } from "../atomic-write.js";
import { type ChangeSubscriptionOptions, subscribeHttpChanges } from "../change-subscription.js";
import { validateCredentialUrl } from "../credential-url.js";
import { normalizeQueueJob } from "../queue-record.js";
import type {
  MigrationRecord,
  SchemaDocument,
  StoredSchema,
} from "../stores/native-thing-store.js";
import type { ThingDShadowStatus } from "../thingd.js";
import type {
  AggregateOptions,
  AggregateResult,
  AtomicWriteRequest,
  AtomicWriteResult,
  CollectionSchema,
  ConnectorAuth,
  ConnectorSchema,
  ConnectorSyncOptions,
  ConnectorSyncResult,
  EventPage,
  ListEventsOptions,
  ListEventsPageOptions,
  ListObjectsOptions,
  MemoryEvent,
  MemoryObject,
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
  ThingStore,
  TimeSeriesOptions,
  TimeSeriesResult,
  VectorSearchHit,
  VectorSearchOptions,
} from "../types.js";

export type HttpThingStoreOptions = {
  url: string;
  authToken?: string;
  /** Cloud instance slug for multi-instance routing. Sent as X-Instance-Slug header. */
  instanceSlug?: string;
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

export class HttpThingStore implements ThingStore {
  subscribeChanges(options: ChangeSubscriptionOptions) {
    const headers: Record<string, string> = {};
    if (this.options.authToken) {
      headers.authorization = `Bearer ${this.options.authToken}`;
    }
    if (this.options.instanceSlug) {
      headers["x-instance-slug"] = this.options.instanceSlug;
    }
    return subscribeHttpChanges(this.base, options, headers);
  }
  async atomicWrite(request: AtomicWriteRequest): Promise<AtomicWriteResult> {
    return decodeAtomicWriteResult(await this.request("POST", "/transactions/atomic", request));
  }
  static async open(urlOrOptions: string | HttpThingStoreOptions): Promise<HttpThingStore> {
    const options = typeof urlOrOptions === "string" ? { url: urlOrOptions } : urlOrOptions;
    return new HttpThingStore(options);
  }

  constructor(private readonly options: HttpThingStoreOptions) {
    validateCredentialUrl(options.url, Boolean(options.authToken));
  }

  async shadowStatus(): Promise<ThingDShadowStatus | null> {
    const diagnostics = await this.request<{ shadow?: ThingDShadowStatus | null }>(
      "GET",
      "/diagnostics"
    );
    return diagnostics.shadow ?? null;
  }

  private get base(): string {
    const base = trimTrailingSlashes(this.options.url);
    return base.endsWith("/v1") ? base : `${base}/v1`;
  }

  private async request<T>(method: string, path: string, body?: unknown): Promise<T> {
    validateCredentialUrl(this.base, Boolean(this.options.authToken));
    const headers: Record<string, string> = {};
    if (body) {
      headers["content-type"] = "application/json";
    }
    if (this.options.authToken) {
      headers.authorization = `Bearer ${this.options.authToken}`;
    }
    if (this.options.instanceSlug) {
      headers["x-instance-slug"] = this.options.instanceSlug;
    }
    const res = await fetch(`${this.base}${path}`, {
      method,
      headers,
      redirect: this.options.authToken ? "error" : "follow",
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

  async getBatch<T = StoredMemoryObject>(collection: string, ids: string[]): Promise<(T | null)[]> {
    return this.request<(T | null)[]>(
      "POST",
      `/objects/batch?collection=${encodeURIComponent(collection)}`,
      ids
    );
  }

  async delete(collection: string, id: string): Promise<ThingDeleteResult> {
    const result = await this.request<ThingDeleteResult>(
      "DELETE",
      `/objects/${encodeURIComponent(collection)}/${encodeURIComponent(id)}`
    );
    return result;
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
    return this.request<T[]>("GET", `/objects?${params}`);
  }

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
    if (options?.since) {
      params.set("since", options.since);
    }
    return this.request<T[]>("GET", `/events?${params}`);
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
    return this.request<EventPage<T>>("GET", `/events/page?${params}`);
  }

  async pushJob(
    queue: string,
    payload: QueueJobPayload,
    options: QueueJobOptions = {}
  ): Promise<QueueJob> {
    return normalizeQueueJob(
      await this.request("POST", `/queues/${encodeURIComponent(queue)}/push`, {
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
        ...(leaseId !== undefined ? { leaseId } : {}),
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
    return (
      await this.request<QueueJob[]>("POST", `/queues/${encodeURIComponent(queue)}/ack-batch`, {
        jobIds,
      })
    ).map(normalizeQueueJob);
  }

  async nackJob(
    queue: string,
    jobId: string,
    options: QueueNackOptions = {}
  ): Promise<QueueJobResult> {
    try {
      const job = await this.request<QueueJob>(
        "POST",
        `/queues/${encodeURIComponent(queue)}/nack`,
        { jobId, ...options }
      );
      return { ok: true, job: normalizeQueueJob(job) };
    } catch (error) {
      if (
        options.leaseId !== undefined &&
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

  async search(query: string, options: MemorySearchOptions = {}): Promise<MemorySearchResult[]> {
    return this.request("POST", "/search", { query, ...options });
  }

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

  async createLink(
    fromRef: string,
    linkType: string,
    toRef: string,
    weight?: number,
    metadataJson?: string
  ): Promise<import("../types.js").Link> {
    return this.request("POST", "/links", { fromRef, linkType, toRef, weight, metadataJson });
  }

  async deleteLink(id: string): Promise<boolean> {
    const result = await this.request<{ deleted: boolean }>(
      "DELETE",
      `/links/${encodeURIComponent(id)}`
    );
    return result.deleted;
  }

  async getLink(id: string): Promise<import("../types.js").Link | null> {
    try {
      return await this.request<import("../types.js").Link>(
        "GET",
        `/links/${encodeURIComponent(id)}`
      );
    } catch (err) {
      if (err instanceof HttpResponseError && err.status === 404) {
        return null;
      }
      throw err;
    }
  }

  async getNeighbors(
    reference: string,
    direction: import("../types.js").LinkDirection = "Both",
    options: import("../types.js").LinkQueryOptions = {}
  ): Promise<import("../types.js").Link[]> {
    const params = new URLSearchParams({ reference, direction });
    if (options.linkType) {
      params.set("linkType", options.linkType);
    }
    if (options.limit) {
      params.set("limit", String(options.limit));
    }
    return this.request("GET", `/links?${params}`);
  }

  async countObjects(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/objects");
    return result.count;
  }

  async countObjectsInCollection(collection: string): Promise<number> {
    const result = await this.request<{ count: number }>(
      "GET",
      `/counts/objects/${encodeURIComponent(collection)}`
    );
    return result.count;
  }

  async countEvents(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/events");
    return result.count;
  }

  async countActiveJobs(): Promise<number> {
    const res = await this.request<unknown>("GET", "/health");
    const counts = res as { queues?: number } | undefined;
    return counts?.queues ?? 0;
  }

  async countDeadJobs(): Promise<number> {
    return 0;
  }

  async countLinks(): Promise<number> {
    const result = await this.request<{ count: number }>("GET", "/counts/links");
    return result.count;
  }

  async listCollections(): Promise<string[]> {
    return this.request("GET", "/collections");
  }

  async listStreams(): Promise<string[]> {
    return this.request("GET", "/streams");
  }

  async listQueues(): Promise<string[]> {
    return this.request("GET", "/queues");
  }

  async createIndex(collection: string, field: string): Promise<void> {
    await this.request("POST", "/indexes", { collection, field, unique: false });
  }

  async createUniqueIndex(collection: string, field: string): Promise<void> {
    await this.request("POST", "/indexes", { collection, field, unique: true });
  }

  async deleteIndex(collection: string, field: string): Promise<boolean> {
    const result = await this.request<{ deleted: boolean }>("DELETE", "/indexes", {
      collection,
      field,
    });
    return result.deleted;
  }

  async listIndexes(): Promise<Array<[string, string]>> {
    return this.request("GET", "/indexes");
  }

  async close(): Promise<void> {}

  async listConnectors(): Promise<string[]> {
    return this.request<string[]>("GET", "/connectors");
  }

  async discoverConnectorSchema(
    type: string,
    query: string,
    auth?: ConnectorAuth
  ): Promise<ConnectorSchema> {
    const body: Record<string, unknown> = { query };
    if (auth) {
      body.auth = auth;
    }
    return this.request<ConnectorSchema>(
      "POST",
      `/connectors/${encodeURIComponent(type)}/schema`,
      body
    );
  }

  async connectorSync(type: string, options: ConnectorSyncOptions): Promise<ConnectorSyncResult> {
    return this.request<ConnectorSyncResult>(
      "POST",
      `/connectors/${encodeURIComponent(type)}/pull`,
      options as Record<string, unknown>
    );
  }

  async aggregate(collection: string, options: AggregateOptions): Promise<AggregateResult> {
    return this.request("POST", "/aggregate", { collection, ...options });
  }

  async timeseries(collection: string, options: TimeSeriesOptions): Promise<TimeSeriesResult> {
    return this.request("POST", "/aggregate/timeseries", { collection, ...options });
  }

  async schema(collection?: string, _options?: SchemaOptions): Promise<CollectionSchema[]> {
    if (collection) {
      return this.request("GET", `/collections/${encodeURIComponent(collection)}/schema`);
    }
    return this.request("GET", "/collections/schema");
  }

  async validateSchema(source: string): Promise<SchemaDocument> {
    return this.request("POST", "/schema/validate", { source });
  }

  async getSchemaDocument(): Promise<StoredSchema | null> {
    return this.request("GET", "/schema/current");
  }

  async listMigrations(): Promise<MigrationRecord[]> {
    return this.request("GET", "/migrations");
  }

  async nlqQuery(question: string, options?: NlqOptions): Promise<NlqResult> {
    return this.request("POST", "/nlq", { question, ...options });
  }
}
