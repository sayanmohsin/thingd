import { type ChangeSubscriptionOptions, subscribeLocalChanges } from "./change-subscription.js";
import { HttpThingStore } from "./client/http-thing-store.js";
import { Scheduler } from "./scheduler.js";
import { InMemoryThingStore } from "./stores/in-memory-thing-store.js";
import type { MigrationRecord, SchemaDocument, StoredSchema } from "./stores/native-thing-store.js";
import { NativeThingStore } from "./stores/native-thing-store.js";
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
  LocalThingDConnection,
  MemoryEvent,
  MemoryObject,
  MemoryQueue,
  MemorySearchOptions,
  MemorySearchResult,
  NlqOptions,
  NlqResult,
  PutOptions,
  QueueClaimOptions,
  QueueJobOptions,
  QueueJobPayload,
  QueueNackOptions,
  SchedulerFacade,
  SchemaOptions,
  StoredMemoryEvent,
  StoredMemoryObject,
  ThingDeleteResult,
  ThingStore,
  TimeSeriesOptions,
  TimeSeriesResult,
  VectorSearchHit,
  VectorSearchOptions,
} from "./types.js";

export type ThingDDriver = "memory" | "native" | "cloud";

export type ThingDEncryptionOptions = {
  /** 64 hexadecimal characters representing a 32-byte key. */
  key?: string;
};

export type ThingDShadowProviderOptions = {
  postgres: {
    /** PostgreSQL connection string. Treat it as a secret. */
    connectionString: string;
  };
};

export type ThingDShadowProvider = keyof ThingDShadowProviderOptions;

export type ThingDShadowOptions = {
  [Provider in ThingDShadowProvider]: {
    /** Selects the provider adapter used by the shadow worker. */
    provider: Provider;
  } & ThingDShadowProviderOptions[Provider];
}[ThingDShadowProvider] & {
  /** Stable identifier for this local Thingd database at the shadow provider. */
  instanceId: string;
  /** Poll interval after the worker catches up. Defaults to 200 ms. */
  pollIntervalMs?: number;
  /** Maximum unsynced local and per-generation remote journal bytes. Defaults to 64 MiB. */
  maxBacklogBytes?: number;
};

export type ThingDShadowStatus = {
  instanceId: string | null;
  state: "disabled" | "starting" | "syncing" | "ready" | "degraded" | "rebuild_required" | "failed";
  /** Last cursor known to be committed by the selected provider. */
  committedCursor: string | null;
  /** True when local data is ahead of PostgreSQL or the worker is degraded. */
  unsyncedTailAtRisk: boolean;
  lastError: string | null;
};

export type ThingDShadowRestoreOptions = {
  provider: ThingDShadowProvider;
  connectionString: string;
  instanceId: string;
  destination: string;
  backend: "rocksdb" | "thingdb";
  encryptionKey?: string;
};

export type ThingDShadowRestoreResult = {
  /** Last cursor confirmed by the selected provider and restored locally. */
  restoredCursor: string;
  /** The unsynchronized local tail may be absent from this restored copy. */
  unsyncedTailAtRisk: true;
};

export type ThingDOpenOptions = {
  driver?: ThingDDriver;
  store?: ThingStore;
  authToken?: string;
  /** Alias for authToken. If both are set, authToken takes precedence. */
  apiKey?: string;
  /** Cloud instance slug for multi-instance routing. Passed as X-Instance-Slug header. */
  instanceSlug?: string;
  /** Reject direct writes when this embedded client represents a replica. */
  syncRole?: "source" | "replica";
  encryption?: ThingDEncryptionOptions;
  /** Optional background shadow for a durable native database. */
  shadow?: ThingDShadowOptions;
};

export type ThingDOpenConfig = ThingDOpenOptions & {
  path?: string;
  url?: string;
};

export class ThingD implements LocalThingDConnection {
  static async restoreShadow(
    options: ThingDShadowRestoreOptions
  ): Promise<ThingDShadowRestoreResult> {
    return NativeThingStore.restoreShadow(options);
  }

  static async open(
    pathOrConfig?: string | ThingDOpenConfig,
    options: ThingDOpenOptions = {}
  ): Promise<ThingD> {
    const resolvedOptions = resolveOpenOptions(pathOrConfig, options);

    return new ThingD(
      resolvedOptions.path,
      await openStore(resolvedOptions.path, resolvedOptions),
      resolvedOptions.syncRole ?? "source"
    );
  }

  readonly scheduler: SchedulerFacade;

  readonly changes = {
    configure: async (retention: number | null): Promise<void> => {
      this.ensureWritable();
      if (!this.store.configureChanges) {
        throw new Error("Configure change capture on the underlying engine");
      }
      return this.store.configureChanges(retention);
    },
    subscribe: (options: ChangeSubscriptionOptions) => {
      if (this.store.subscribeChanges) {
        return this.store.subscribeChanges(options);
      }
      const { readChanges, changeSnapshot } = this.store;
      if (!readChanges || !changeSnapshot) {
        throw new Error("Change capture is unsupported by this driver");
      }
      return subscribeLocalChanges(
        {
          readChanges: readChanges.bind(this.store),
          changeSnapshot: changeSnapshot.bind(this.store),
          wakeups: this.store.changeWakeups,
        },
        options
      );
    },
  };

  /** Return the native PostgreSQL shadow health and last committed cursor. */
  async shadowStatus(): Promise<ThingDShadowStatus | null> {
    return this.store.shadowStatus?.() ?? null;
  }

  private constructor(
    readonly path: string,
    private readonly store: ThingStore,
    private readonly syncRole: "source" | "replica"
  ) {
    this.scheduler = new Scheduler(store);
  }

  atomicWrite(request: AtomicWriteRequest): Promise<AtomicWriteResult> {
    this.ensureWritable();
    if (!this.store.atomicWrite) {
      return Promise.reject(new Error("Atomic writes are not supported by this driver"));
    }
    return this.store.atomicWrite(request);
  }

  put(collection: string, object: MemoryObject, options?: PutOptions): Promise<StoredMemoryObject> {
    this.ensureWritable();
    return this.store.put(collection, object, options);
  }

  get<T = StoredMemoryObject>(collection: string, id: string): Promise<T | null> {
    return this.store.get(collection, id);
  }

  delete(collection: string, id: string): Promise<ThingDeleteResult> {
    this.ensureWritable();
    return this.store.delete(collection, id);
  }

  /** Internal replication path; bypasses the public replica write guard. */
  putFromReplication(collection: string, object: MemoryObject): Promise<StoredMemoryObject> {
    return this.store.put(collection, object);
  }

  /** Internal replication path; bypasses the public replica write guard. */
  deleteFromReplication(collection: string, id: string): Promise<ThingDeleteResult> {
    return this.store.delete(collection, id);
  }

  /** Internal replication path; bypasses the public replica write guard. */
  appendEventFromReplication(stream: string, event: MemoryEvent): Promise<StoredMemoryEvent> {
    return this.store.appendEvent(stream, event);
  }

  listObjects<T = StoredMemoryObject>(
    collection: string,
    options?: ListObjectsOptions
  ): Promise<T[]> {
    return this.store.listObjects?.<T>(collection, options) ?? Promise.resolve([]);
  }

  search(query: string, options: MemorySearchOptions = {}): Promise<MemorySearchResult[]> {
    return this.store.search(query, options);
  }

  async searchObjects<T = StoredMemoryObject>(
    query: string,
    options: MemorySearchOptions = {}
  ): Promise<T[]> {
    const results = await this.search(query, options);
    return results
      .filter((r): r is Extract<MemorySearchResult, { kind: "object" }> => r.kind === "object")
      .map((r) => r.value as T);
  }

  vectorSearch(
    collection: string,
    queryVector: number[],
    options: VectorSearchOptions = {}
  ): Promise<VectorSearchHit[]> {
    return (
      this.store.vectorSearch?.(collection, queryVector, options) ??
      Promise.reject(new Error("Vector search not supported by this driver"))
    );
  }

  async putBatch(collection: string, objects: MemoryObject[]): Promise<StoredMemoryObject[]> {
    this.ensureWritable();
    return (
      this.store.putBatch?.(collection, objects) ??
      Promise.reject(new Error("Batch put not supported by this driver"))
    );
  }

  async deleteBatch(collection: string, ids: string[]): Promise<number> {
    this.ensureWritable();
    return (
      this.store.deleteBatch?.(collection, ids) ??
      Promise.reject(new Error("Batch delete not supported by this driver"))
    );
  }

  async getBatch<T = StoredMemoryObject>(collection: string, ids: string[]): Promise<(T | null)[]> {
    return (
      (this.store.getBatch?.(collection, ids) as Promise<(T | null)[]>) ??
      Promise.reject(new Error("Batch get not supported by this driver"))
    );
  }

  readonly events = {
    append: (stream: string, event: MemoryEvent): Promise<StoredMemoryEvent> => {
      this.ensureWritable();
      return this.store.appendEvent(stream, event);
    },
    list: <T = StoredMemoryEvent>(stream?: string, options?: ListEventsOptions): Promise<T[]> =>
      this.store.listEvents<T>(stream, options),
    listPage: <T = StoredMemoryEvent>(
      stream: string,
      options?: ListEventsPageOptions
    ): Promise<EventPage<T>> => this.store.listEventsPage<T>(stream, options),
  };

  queue(name: string): MemoryQueue {
    return {
      push: (payload: QueueJobPayload, options?: QueueJobOptions) => {
        this.ensureWritable();
        return this.store.pushJob(name, payload, options);
      },
      claim: (options?: QueueClaimOptions) => this.store.claimJob(name, options),
      claimMany: (limit: number, options?: QueueClaimOptions) =>
        this.store.claimJobs(name, limit, options),
      ack: (jobId: string, leaseId?: string) => {
        this.ensureWritable();
        return this.store.ackJob(name, jobId, leaseId);
      },
      ackMany: (jobIds: string[]) => {
        this.ensureWritable();
        return this.store.ackJobs(name, jobIds);
      },
      nack: (jobId: string, options?: QueueNackOptions) => {
        this.ensureWritable();
        return this.store.nackJob(name, jobId, options);
      },
      list: () => this.store.listJobs(name),
      dead: () => this.store.listDeadJobs(name),
    };
  }

  readonly links = {
    create: (
      fromRef: string,
      linkType: string,
      toRef: string,
      weight?: number,
      metadataJson?: string
    ) => {
      this.ensureWritable();
      return (
        this.store.createLink?.(fromRef, linkType, toRef, weight, metadataJson) ??
        Promise.reject(new Error("Graph links not supported by this driver"))
      );
    },
    delete: (id: string) => {
      this.ensureWritable();
      return this.store.deleteLink?.(id) ?? Promise.resolve(false);
    },
    get: (id: string) => this.store.getLink?.(id) ?? Promise.resolve(null),
    list: (options: import("./types.js").LinkListOptions = {}) => {
      const offset = options.offset ?? 0;
      const limit = options.limit ?? 250;
      if (
        !Number.isSafeInteger(offset) ||
        offset < 0 ||
        !Number.isSafeInteger(limit) ||
        limit < 0
      ) {
        return Promise.reject(
          new Error("Link list offset and limit must be non-negative integers")
        );
      }
      return (
        this.store.listLinks?.(offset, limit) ??
        Promise.reject(new Error("Link listing is not supported by this driver"))
      );
    },
    import: (link: import("./types.js").Link) => {
      this.ensureWritable();
      return (
        this.store.importLink?.(link) ??
        Promise.reject(new Error("Stable link import is not supported by this driver"))
      );
    },
    neighbors: (
      reference: string,
      direction: import("./types.js").LinkDirection = "Both",
      options: import("./types.js").LinkQueryOptions = {}
    ) => this.store.getNeighbors?.(reference, direction, options) ?? Promise.resolve([]),
  };

  private ensureWritable(): void {
    if (this.syncRole === "replica") {
      throw new Error("Thingd is configured as a replication replica; direct writes are disabled");
    }
  }

  readonly aggregate = {
    count: (
      collection: string,
      options: Omit<AggregateOptions, "function"> = {}
    ): Promise<AggregateResult> =>
      this.store.aggregate?.(collection, { ...options, function: "count" }) ??
      Promise.reject(new Error("Aggregation not supported by this driver")),
    sum: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.store.aggregate?.(collection, { ...options, function: "sum", field }) ??
      Promise.reject(new Error("Aggregation not supported by this driver")),
    avg: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.store.aggregate?.(collection, { ...options, function: "avg", field }) ??
      Promise.reject(new Error("Aggregation not supported by this driver")),
    min: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.store.aggregate?.(collection, { ...options, function: "min", field }) ??
      Promise.reject(new Error("Aggregation not supported by this driver")),
    max: (
      collection: string,
      field: string,
      options: Omit<AggregateOptions, "function" | "field"> = {}
    ): Promise<AggregateResult> =>
      this.store.aggregate?.(collection, { ...options, function: "max", field }) ??
      Promise.reject(new Error("Aggregation not supported by this driver")),
  };

  timeseries(collection: string, options: TimeSeriesOptions): Promise<TimeSeriesResult> {
    return (
      this.store.timeseries?.(collection, options) ??
      Promise.reject(new Error("Time-series aggregation not supported by this driver"))
    );
  }

  async schema(collection?: string, options?: SchemaOptions): Promise<CollectionSchema[]> {
    return (
      this.store.schema?.(collection, options) ??
      Promise.reject(new Error("schema not supported by this driver"))
    );
  }

  /** Validate a schema document through the active native or HTTP driver. */
  async validateSchema(source: string): Promise<SchemaDocument> {
    const store = this.store as ThingStore & {
      validateSchema?: (value: string) => Promise<SchemaDocument>;
    };
    return (
      store.validateSchema?.(source) ??
      Promise.reject(new Error("Schema validation is not supported by this driver"))
    );
  }

  /** Read persisted schema metadata from a driver that supports it. */
  async getSchemaDocument(): Promise<StoredSchema | null> {
    const store = this.store as ThingStore & {
      getSchemaDocument?: () => Promise<StoredSchema | null>;
    };
    return (
      store.getSchemaDocument?.() ??
      Promise.reject(new Error("Schema metadata is not supported by this driver"))
    );
  }

  /** Persist canonical schema metadata in a driver that supports it. */
  async putSchemaDocument(schema: StoredSchema): Promise<void> {
    const store = this.store as ThingStore & {
      putSchemaDocument?: (value: StoredSchema) => Promise<void>;
    };
    if (!store.putSchemaDocument) {
      throw new Error("Schema metadata is not supported by this driver");
    }
    await store.putSchemaDocument(schema);
  }

  /** List durable migration records from a driver that supports them. */
  async listMigrations(): Promise<MigrationRecord[]> {
    const store = this.store as ThingStore & {
      listMigrations?: () => Promise<MigrationRecord[]>;
    };
    return (
      store.listMigrations?.() ??
      Promise.reject(new Error("Migration metadata is not supported by this driver"))
    );
  }

  /** Record an applied migration in a driver that supports it. */
  async recordMigration(migration: MigrationRecord): Promise<void> {
    const store = this.store as ThingStore & {
      recordMigration?: (value: MigrationRecord) => Promise<void>;
    };
    if (!store.recordMigration) {
      throw new Error("Migration metadata is not supported by this driver");
    }
    await store.recordMigration(migration);
  }

  readonly nlq = {
    query: (question: string, options?: NlqOptions): Promise<NlqResult> => {
      return (
        this.store.nlqQuery?.(question, options) ??
        Promise.reject(new Error("NLQ not supported by this driver"))
      );
    },
  };

  async close(): Promise<void> {
    await this.store.close?.();
  }

  backupTo(path: string): void {
    if (this.store.backupTo) {
      this.store.backupTo(path);
    } else {
      throw new Error("Backup is only supported on the native durable storage driver");
    }
  }

  walCheckpoint(): import("./types.js").WalCheckpointResult {
    if (this.store.walCheckpoint) {
      return this.store.walCheckpoint();
    }
    throw new Error("Checkpoint is only supported on the native durable storage driver");
  }

  async countObjects(): Promise<number> {
    return this.store.countObjects?.() ?? 0;
  }

  async countObjectsInCollection(collection: string): Promise<number> {
    return this.store.countObjectsInCollection?.(collection) ?? 0;
  }

  async countEvents(): Promise<number> {
    return this.store.countEvents?.() ?? 0;
  }

  async countActiveJobs(): Promise<number> {
    return this.store.countActiveJobs?.() ?? 0;
  }

  async countDeadJobs(): Promise<number> {
    return this.store.countDeadJobs?.() ?? 0;
  }

  async countLinks(): Promise<number> {
    return this.store.countLinks?.() ?? 0;
  }

  async listCollections(): Promise<string[]> {
    return this.store.listCollections?.() ?? [];
  }

  async listStreams(): Promise<string[]> {
    return this.store.listStreams?.() ?? [];
  }

  async listQueues(): Promise<string[]> {
    return this.store.listQueues?.() ?? [];
  }

  /** Create a functional index on a JSON body field for a collection. */
  async createIndex(collection: string, field: string): Promise<void> {
    await this.store.createIndex?.(collection, field);
  }

  async createUniqueIndex(collection: string, field: string): Promise<void> {
    await this.store.createUniqueIndex?.(collection, field);
  }

  async deleteIndex(collection: string, field: string): Promise<boolean> {
    return (await this.store.deleteIndex?.(collection, field)) ?? false;
  }

  /** List all custom functional indexes. */
  async listIndexes(): Promise<Array<[string, string]>> {
    return this.store.listIndexes?.() ?? [];
  }

  /** List available connector types. Requires sidecar/HTTP store (returns [] for in-memory/native). */
  async listConnectors(): Promise<string[]> {
    return this.store.listConnectors?.() ?? [];
  }

  /**
   * Discover the schema of an external table or file source.
   * Requires sidecar/HTTP store — throws on in-memory/native stores.
   */
  async discoverConnectorSchema(
    type: string,
    query: string,
    auth?: ConnectorAuth
  ): Promise<ConnectorSchema> {
    const result = await this.store.discoverConnectorSchema?.(type, query, auth);
    if (!result) {
      throw new Error(`Connector '${type}' not supported by this store`);
    }
    return result;
  }

  /**
   * Import data from an external source into a thingd collection.
   * Requires sidecar/HTTP store — throws on in-memory/native stores.
   */
  async connectorSync(type: string, options: ConnectorSyncOptions): Promise<ConnectorSyncResult> {
    const result = await this.store.connectorSync?.(type, options);
    if (!result) {
      throw new Error(`Connector '${type}' not supported by this store`);
    }
    return result;
  }
}

type ResolvedThingDOpenOptions = ThingDOpenOptions & {
  path: string;
};

function resolveOpenOptions(
  pathOrConfig: string | ThingDOpenConfig | undefined,
  options: ThingDOpenOptions
): ResolvedThingDOpenOptions {
  const config =
    typeof pathOrConfig === "string"
      ? {
          path: pathOrConfig,
        }
      : (pathOrConfig ?? {});
  const path = config.url ?? config.path ?? process.env.THINGD_URL ?? ":memory:";
  const driver = options.driver ?? config.driver ?? inferDriver(path);

  return {
    ...config,
    ...options,
    path,
    driver,
    authToken:
      options.authToken ??
      config.authToken ??
      config.apiKey ??
      options.apiKey ??
      process.env.THINGD_AUTH_TOKEN,
  };
}

function inferDriver(path: string): ThingDDriver | undefined {
  if (isCloudPath(path)) {
    return "cloud";
  }

  return undefined;
}

function isCloudPath(path: string): boolean {
  return path.startsWith("http://") || path.startsWith("https://") || path.startsWith("thingd://");
}

async function openStore(path: string, options: ResolvedThingDOpenOptions): Promise<ThingStore> {
  if (options.store) {
    if (options.encryption || options.shadow) {
      throw new Error("Encryption and Shadow Mode require the native persistent driver");
    }
    return options.store;
  }

  if (options.driver === "cloud") {
    if (options.shadow) {
      throw new Error("PostgreSQL Shadow Mode is only supported by the native persistent driver");
    }
    if (options.encryption) {
      throw new Error("Encryption options are only supported by the native persistent driver");
    }
    return HttpThingStore.open({
      url: path,
      authToken: options.authToken,
      instanceSlug: options.instanceSlug,
    });
  }

  const isMemoryPath = path === ":memory:" || path === "";
  if (isMemoryPath && options.encryption) {
    throw new Error("Encryption is not supported for non-durable memory storage");
  }
  if (isMemoryPath && options.shadow) {
    throw new Error("PostgreSQL Shadow Mode requires durable native storage");
  }

  const hasNative = await NativeThingStore.isAvailable();

  if (options.encryption?.key !== undefined && !/^[0-9a-fA-F]{64}$/.test(options.encryption.key)) {
    throw new Error("Invalid encryption key: expected 64 hexadecimal characters (32 bytes)");
  }

  if (options.driver === "native") {
    if (!hasNative) {
      throw new Error(
        `The native thingd driver is not available. Install @thingd/native with "npm install @thingd/native". For monorepo development: "pnpm --filter thingd-native build".`
      );
    }
    return NativeThingStore.open(path, options.encryption?.key, options.shadow);
  }

  if (!options.driver && isMemoryPath && hasNative) {
    return NativeThingStore.open(path);
  }

  // Auto-detect and promote file paths to native store when available, with a warning fallback to memory.
  if (!options.driver && path !== ":memory:") {
    if (hasNative) {
      return NativeThingStore.open(path, options.encryption?.key, options.shadow);
    }

    if (options.encryption) {
      throw new Error("Encryption options require the native persistent driver");
    }
    if (options.shadow) {
      throw new Error("PostgreSQL Shadow Mode requires an installed native persistent driver");
    }

    process.emitWarning(
      "The native thingd driver is unavailable; using the temporary in-memory store. " +
        'Data will not persist. Build "@thingd/native" or install it to enable native persistence.',
      { code: "THINGD_NATIVE_DRIVER_UNAVAILABLE" }
    );
  }

  return new InMemoryThingStore();
}
