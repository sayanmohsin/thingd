//! Storage traits implemented by thingd storage adapters.

use crate::model::{
    AggregateOptions, AggregateResult, CollectionSchema, EventPage, IndexDefinition,
    ListEventsOptions, ListEventsPageOptions, ListObjectsOptions, MigrationRecord,
    PutObjectOptions, SchemaOptions, StoredSchema, TimeSeriesOptions, TimeSeriesResult,
};
use crate::{
    MemoryEvent, MemoryObject, QueueClaimOptions, QueueJob, QueueNackOptions, ThingdError,
    ThingdResult, VectorSearchHit, VectorSearchOptions,
};

/// Maximum number of jobs accepted by a single queue batch operation.
pub const MAX_QUEUE_BATCH_ITEMS: usize = 1_000;

#[allow(clippy::redundant_pub_crate)]
pub(crate) fn validate_atomic_write(
    writes: &[crate::ConditionalObjectWrite],
    deletes: &[crate::ConditionalObjectDelete],
    events: &[MemoryEvent],
) -> ThingdResult<()> {
    let count = writes
        .len()
        .saturating_add(deletes.len())
        .saturating_add(events.len());
    if count == 0 || count > 1_000 {
        return Err(ThingdError::InvalidInput(
            "atomic write must contain 1 to 1000 items".into(),
        ));
    }
    let mut keys = std::collections::HashSet::new();
    for write in writes {
        if write.object.key.collection.is_empty()
            || write.object.key.collection.starts_with("__thingd")
            || write.object.key.id.is_empty()
            || !keys.insert(write.object.key.clone())
        {
            return Err(ThingdError::InvalidInput(
                "empty or duplicate object key".into(),
            ));
        }
    }
    for delete in deletes {
        if delete.key.collection.is_empty()
            || delete.key.collection.starts_with("__thingd")
            || delete.key.id.is_empty()
            || delete.expected_version == 0
            || !keys.insert(delete.key.clone())
        {
            return Err(ThingdError::InvalidInput(
                "invalid or duplicate object deletion".into(),
            ));
        }
    }
    let mut event_keys = std::collections::HashSet::new();
    for event in events {
        if event.stream.is_empty()
            || event.stream.starts_with("__thingd")
            || event.event_type.is_empty()
        {
            return Err(ThingdError::InvalidInput(
                "invalid or protected event stream or type".into(),
            ));
        }
        if !event.idempotency_key.is_empty()
            && !event_keys.insert((event.stream.clone(), event.idempotency_key.clone()))
        {
            return Err(ThingdError::InvalidInput(
                "duplicate event idempotency key".into(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::redundant_pub_crate)]
pub(crate) fn atomic_replication_events(
    config: &crate::ReplicationConfig,
    objects: &[MemoryObject],
    deleted: &[crate::ObjectKey],
    events: &[MemoryEvent],
) -> ThingdResult<Vec<MemoryEvent>> {
    use serde_json::json;
    if config.role != crate::ReplicationRole::Source {
        return Err(ThingdError::InvalidInput(
            "atomic replication requires a source".into(),
        ));
    }
    let mut changes = Vec::new();
    let mut add = |operation: &str,
                   collection: Option<&str>,
                   id: Option<&str>,
                   payload: serde_json::Value| {
        let body = json!({"sourceId": config.source_id, "operation": operation,
            "collection": collection, "id": id, "payload": payload});
        changes.push(MemoryEvent::new(
            crate::REPLICATION_STREAM,
            operation,
            body.to_string(),
        ));
    };
    for object in objects
        .iter()
        .filter(|object| config.allowed(&object.key.collection))
    {
        add(
            "object.upsert",
            Some(&object.key.collection),
            Some(&object.key.id),
            json!({
                "id": object.key.id, "collection": object.key.collection,
                "body": serde_json::from_str::<serde_json::Value>(&object.body).unwrap_or(serde_json::Value::Null),
                "version": object.version, "createdAt": object.created_at, "updatedAt": object.updated_at
            }),
        );
    }
    for key in deleted.iter().filter(|key| config.allowed(&key.collection)) {
        add(
            "object.delete",
            Some(&key.collection),
            Some(&key.id),
            serde_json::Value::Null,
        );
    }
    for event in events {
        add(
            "event.append",
            None,
            None,
            json!({"stream": event.stream, "type": event.event_type,
            "body": serde_json::from_str::<serde_json::Value>(&event.body).unwrap_or(serde_json::Value::Null),
            "idempotencyKey": event.idempotency_key}),
        );
    }
    Ok(changes)
}

const EVENT_PAGE_CURSOR_VERSION: &str = "ep1";
const MAX_EVENT_PAGE_SIZE: u64 = 1_000;

/// Clamp an optional event-page limit to the supported range.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn event_page_limit(limit: Option<u64>) -> usize {
    usize::try_from(limit.unwrap_or(100).clamp(1, MAX_EVENT_PAGE_SIZE)).unwrap_or(100)
}

/// Encode an opaque cursor scoped to a stream and optional creation-time filter.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn encode_event_page_cursor(
    stream: &str,
    since: Option<&str>,
    high_water: u64,
    before_sequence: u64,
) -> String {
    format!(
        "{EVENT_PAGE_CURSOR_VERSION}.{:016x}.{high_water}.{before_sequence}",
        event_page_scope(stream, since)
    )
}

/// Decode and validate a cursor for its stream and optional creation-time filter.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn decode_event_page_cursor(
    cursor: &str,
    stream: &str,
    since: Option<&str>,
) -> ThingdResult<(u64, u64)> {
    let mut parts = cursor.split('.');
    let version = parts.next();
    let scope = parts.next();
    let expected_scope = format!("{:016x}", event_page_scope(stream, since));
    let high_water = parts.next().and_then(|part| part.parse::<u64>().ok());
    let before_sequence = parts.next().and_then(|part| part.parse::<u64>().ok());
    if version != Some(EVENT_PAGE_CURSOR_VERSION)
        || scope != Some(expected_scope.as_str())
        || high_water.is_none()
        || before_sequence.is_none()
        || parts.next().is_some()
    {
        return Err(ThingdError::InvalidInput(
            "invalid or mismatched event page cursor".to_string(),
        ));
    }
    let high_water = high_water.unwrap_or_default();
    let before_sequence = before_sequence.unwrap_or_default();
    if before_sequence > high_water {
        return Err(ThingdError::InvalidInput(
            "event page cursor sequence exceeds its high-water mark".to_string(),
        ));
    }
    Ok((high_water, before_sequence))
}

fn event_page_scope(stream: &str, since: Option<&str>) -> u64 {
    // A stable, non-cryptographic scope tag prevents accidentally reusing a
    // cursor with another stream or timestamp filter.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in stream
        .as_bytes()
        .iter()
        .copied()
        .chain([0xff])
        .chain(since.unwrap_or_default().as_bytes().iter().copied())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Read-only storage counts used by diagnostics and operator tooling.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageDiagnostics {
    /// Number of stored objects.
    pub objects: u64,
    /// Number of stored events.
    pub events: u64,
    /// Number of stored links.
    pub links: u64,
    /// Number of queues.
    pub queues: u64,
    /// Number of active queue jobs.
    pub active_jobs: u64,
    /// Number of dead-letter jobs.
    pub dead_jobs: u64,
    /// Current primary-storage journal bytes, when available.
    pub journal_bytes: u64,
    /// Number of journals currently retained by the backend, when available.
    pub journal_count: u64,
}

/// Runtime maintenance state for a durable store.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageMaintenanceStatus {
    /// `idle`, `rebuilding_search`, `compacting`, `degraded`, or `failed`.
    pub state: String,
    /// Rebuild generation currently being processed, if any.
    pub generation: u64,
    /// Number of bounded recovery retries attempted.
    pub retry_count: u64,
    /// Last maintenance error, when recovery is degraded or failed.
    pub error: Option<String>,
    /// Current recovery phase, such as `primary`, `search`, or `complete`.
    pub phase: String,
    /// Number of records processed by the current recovery phase.
    pub processed: u64,
    /// Total records observed by the current recovery phase.
    pub total: u64,
    /// Current primary journal bytes.
    pub journal_bytes: u64,
    /// Current retained journal count.
    pub journal_count: u64,
    /// Configured journal ceiling; zero means no ceiling for this store.
    pub journal_limit_bytes: u64,
    /// Number of pending asynchronous search mutations.
    pub search_queue_depth: u64,
    /// Maximum distinct keys retained by the asynchronous search queue.
    pub search_queue_capacity: u64,
    /// Total search mutations accepted after durable primary commits.
    pub search_mutations_queued: u64,
    /// Number of mutations coalesced by document key.
    pub search_mutations_coalesced: u64,
    /// Number of mutations included in successful Tantivy commits.
    pub search_mutations_committed: u64,
    /// Unix milliseconds of the most recent successful Tantivy commit.
    pub search_last_commit_unix_ms: Option<i64>,
    /// Duration of the most recent Tantivy commit in milliseconds.
    pub search_last_commit_duration_ms: Option<u64>,
    /// Most recent asynchronous search error.
    pub search_last_error: Option<String>,
    /// Number of asynchronous search retries.
    pub search_retry_count: u64,
    /// Whether fallback search is required because the derived index is stale.
    pub search_stale: bool,
}

impl Default for StorageMaintenanceStatus {
    fn default() -> Self {
        Self {
            state: "idle".to_string(),
            generation: 0,
            retry_count: 0,
            error: None,
            phase: "complete".to_string(),
            processed: 0,
            total: 0,
            journal_bytes: 0,
            journal_count: 0,
            journal_limit_bytes: 0,
            search_queue_depth: 0,
            search_queue_capacity: 0,
            search_mutations_queued: 0,
            search_mutations_coalesced: 0,
            search_mutations_committed: 0,
            search_last_commit_unix_ms: None,
            search_last_commit_duration_ms: None,
            search_last_error: None,
            search_retry_count: 0,
            search_stale: false,
        }
    }
}

/// Bounded work budget used by background storage recovery.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryBudget {
    /// Maximum records processed per search-rebuild batch.
    pub batch_size: usize,
    /// Milliseconds to yield between batches.
    pub pause_ms: u64,
    /// Maximum automatic retries after a degraded rebuild.
    pub max_retries: u64,
    /// Optional resident-memory ceiling in bytes.
    pub memory_limit_bytes: Option<u64>,
}

/// Explicit retention request. No records are deleted when `dry_run` is true.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionOptions {
    /// Delete eligible records older than this Unix timestamp in milliseconds.
    pub before_unix_ms: i64,
    /// Report eligible records without modifying the store.
    #[serde(default)]
    pub dry_run: bool,
    /// Run a major storage compaction after deletion.
    #[serde(default)]
    pub compact: bool,
    /// Permit pruning the protected replication change stream up to the safe
    /// checkpoint shared by active replicas.
    #[serde(default)]
    pub include_replication: bool,
}

/// Result of an explicit retention operation.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionReport {
    /// Events eligible for or removed by retention.
    pub events: u64,
    /// Completed queue jobs eligible for or removed by retention.
    pub completed_jobs: u64,
    /// Dead-letter jobs eligible for or removed by retention.
    pub dead_jobs: u64,
    /// Replication events skipped because no safe checkpoint was available.
    pub skipped_replication_events: u64,
    /// Minimum active replica checkpoint used for safe pruning, if available.
    pub safe_replication_cursor: Option<u64>,
    /// Whether compaction was requested and completed.
    pub compacted: bool,
    /// Whether this was a dry run.
    pub dry_run: bool,
}

/// Object storage operations.
///
/// # Examples
///
/// ```rust
/// use thingd::{MemoryEngine, ObjectStore, MemoryObject};
///
/// let mut store = MemoryEngine::new();
/// let obj = MemoryObject::new("users", "alice", r#"{"name":"Alice"}"#);
/// store.put_object(obj).unwrap();
///
/// let user = store.get_object("users", "alice").unwrap();
/// assert!(user.is_some());
/// assert_eq!(store.count_objects().unwrap(), 1);
/// ```
pub trait ObjectStore {
    /// Insert or replace an object.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist the object.
    fn put_object(&mut self, object: MemoryObject) -> ThingdResult<MemoryObject>;

    /// Insert or replace multiple objects in a single transaction.
    ///
    /// This is significantly faster than calling `put_object` in a loop
    /// because it avoids per-object transaction overhead.
    ///
    /// **Atomicity:** Durable adapters should wrap all writes in one atomic
    /// batch. The in-memory default implementation loops calling `put_object`
    /// without a transaction, so a partial failure may leave some objects
    /// written.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist any object.
    fn put_objects_batch(&mut self, objects: Vec<MemoryObject>) -> ThingdResult<Vec<MemoryObject>> {
        let mut results = Vec::with_capacity(objects.len());
        for object in objects {
            results.push(self.put_object(object)?);
        }
        Ok(results)
    }

    /// Insert or replace an object with explicit options.
    ///
    /// When `options.index` is `false`, the FTS search index is not updated.
    /// Use this when only metadata changes (e.g. timestamp dedup) and the body
    /// text is identical — avoids wasted FTS DELETE + INSERT.
    ///
    /// When `options.expected_version` is `Some(v)`, the operation succeeds only
    /// if the current version equals `v` (optimistic locking / CAS). Version `0`
    /// means the object must not exist; positive versions must match an existing
    /// object's version. Returns `ThingdError::Conflict` on mismatch. Adapters
    /// must override this method to provide an atomic check-and-write; the
    /// default implementation rejects conditional writes rather than silently
    /// performing an unconditional write.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist the object.
    fn put_object_with_options(
        &mut self,
        object: MemoryObject,
        options: PutObjectOptions,
    ) -> ThingdResult<MemoryObject> {
        if options.expected_version.is_some() {
            return Err(ThingdError::Storage(
                "conditional object writes are not supported by this storage adapter".to_string(),
            ));
        }
        self.put_object(object)
    }

    /// Apply an object received from a replication source while preserving the
    /// source metadata carried by the object. Normal application writes should
    /// continue to use `put_object` so the local store owns versioning.
    ///
    /// # Errors
    ///
    /// Returns a storage error or a conflict when the target version does not
    /// match the supplied optimistic-locking expectation.
    fn put_object_with_source_metadata(
        &mut self,
        object: MemoryObject,
        options: PutObjectOptions,
    ) -> ThingdResult<MemoryObject> {
        self.put_object_with_options(object, options)
    }

    /// Read an object by collection and id.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read the object.
    fn get_object(&self, collection: &str, id: &str) -> ThingdResult<Option<MemoryObject>>;

    /// Read multiple objects by collection and id in a single query.
    ///
    /// Returns objects in the same order as the input keys. Missing IDs
    /// produce `None` entries, preserving the order of the request.
    ///
    /// The default implementation loops calling `get_object`. Durable
    /// adapters may override this with a batched point-read implementation.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read the objects.
    fn get_objects_batch(
        &self,
        collection: &str,
        ids: &[String],
    ) -> ThingdResult<Vec<Option<MemoryObject>>> {
        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            results.push(self.get_object(collection, id)?);
        }
        Ok(results)
    }

    /// List objects in one or more collections, with optional filtering, limit, and offset.
    ///
    /// Pass an empty `ListObjectsOptions` to return all objects across all collections.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list objects.
    fn list_objects(
        &self,
        collections: Option<&[String]>,
        options: &ListObjectsOptions,
    ) -> ThingdResult<Vec<MemoryObject>>;

    /// Delete an object by collection and id.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot delete the object.
    fn delete_object(&mut self, collection: &str, id: &str) -> ThingdResult<bool>;

    /// Delete multiple objects in a single transaction.
    ///
    /// Returns the number of deleted objects. Durable adapters may execute the
    /// deletion as one atomic batch. The default implementation loops calling
    /// `delete_object`.
    ///
    /// **Atomicity:** Durable adapters should wrap all deletes in one atomic
    /// batch. The in-memory default implementation loops calling
    /// `delete_object` without a transaction, so a partial failure may leave
    /// some objects deleted and others not.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot delete any object.
    fn delete_objects_batch(&mut self, keys: &[(String, String)]) -> ThingdResult<u64> {
        let mut count = 0u64;
        for (collection, id) in keys {
            if self.delete_object(collection, id)? {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Count total objects across all collections.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot count objects.
    fn count_objects(&self) -> ThingdResult<u64>;

    /// Apply explicit retention. Adapters that cannot safely compact return an
    /// unsupported-operation error rather than deleting records by default.
    ///
    /// # Errors
    ///
    /// Returns an error when retention is unsupported or the backing store
    /// cannot read or delete records.
    fn retain(&mut self, _options: RetentionOptions) -> ThingdResult<RetentionReport> {
        Err(ThingdError::Storage(
            "retention is not supported by this adapter".to_string(),
        ))
    }

    /// Count objects in a specific collection.
    ///
    /// Uses `SELECT COUNT(*) FROM objects WHERE collection = ?` for O(log n)
    /// performance via the existing `idx_objects_collection` index.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot count objects.
    fn count_objects_in_collection(&self, _collection: &str) -> ThingdResult<u64> {
        self.count_objects()
    }

    /// List all unique collection names.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list collections.
    fn list_collections(&self) -> ThingdResult<Vec<String>>;

    /// Create a functional index on a JSON body field for a collection.
    ///
    /// Creates a backend-specific expression index for the requested field and
    /// collection. Subsequent filtered `list_objects` calls may use this index
    /// instead of full scans.
    ///
    /// This is a no-op for in-memory stores (they already scan in-memory maps).
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot create the index.
    fn create_index(&mut self, _collection: &str, _field: &str) -> ThingdResult<()> {
        Ok(())
    }

    /// List all custom functional indexes.
    ///
    /// Returns `(collection, field)` pairs for each created index.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list indexes.
    fn list_indexes(&self) -> ThingdResult<Vec<(String, String)>> {
        Ok(vec![])
    }

    /// Create or replace a functional index definition.
    ///
    /// # Errors
    ///
    /// Returns an error when the definition is invalid or existing data
    /// violates a unique definition.
    fn create_index_definition(&mut self, index: IndexDefinition) -> ThingdResult<()> {
        if index.collection.is_empty() || index.field.is_empty() {
            return Err(ThingdError::InvalidInput(
                "index collection and field are required".to_string(),
            ));
        }
        if index.unique {
            return Err(ThingdError::InvalidInput(
                "unique indexes are not supported by this adapter".to_string(),
            ));
        }
        self.create_index(&index.collection, &index.field)
    }

    /// Remove a functional index definition.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot remove the definition.
    fn delete_index(&mut self, _collection: &str, _field: &str) -> ThingdResult<bool> {
        Ok(false)
    }

    /// List index definitions, including uniqueness semantics.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list definitions.
    fn list_index_definitions(&self) -> ThingdResult<Vec<IndexDefinition>> {
        Ok(self
            .list_indexes()?
            .into_iter()
            .map(|(collection, field)| IndexDefinition {
                collection,
                field,
                unique: false,
            })
            .collect())
    }

    /// Reflect the schema of all or one collection by sampling stored objects.
    ///
    /// Returns inferred field names, types, and sample values. When `collection`
    /// is `None`, returns schemas for all collections. When `Some(name)`, returns
    /// the schema for that collection or an empty vec if not found.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read objects.
    fn schema(
        &self,
        collection: Option<&str>,
        options: &SchemaOptions,
    ) -> ThingdResult<Vec<CollectionSchema>>;
}

/// Append-only event log operations.
///
/// # Examples
///
/// ```rust
/// use thingd::{MemoryEngine, EventLog, MemoryEvent, ListEventsOptions};
///
/// let mut store = MemoryEngine::new();
/// let event = MemoryEvent::new("audit", "user.created", r#"{"user":"alice"}"#);
/// store.append_event(event).unwrap();
///
/// let events = store.list_events(None, ListEventsOptions::default()).unwrap();
/// assert_eq!(events.len(), 1);
/// assert_eq!(events[0].event_type, "user.created");
/// ```
pub trait EventLog {
    /// Returns `true` if the stream is protected from deletion and external
    /// mutation. Protected streams (e.g. `"__thingd:mcp:audit"`) reject
    /// `delete_last_event` and `delete_stream` calls.
    fn is_protected_stream(&self, stream: &str) -> bool {
        let _ = stream;
        false
    }
    /// Append an event to a stream.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot append the event.
    fn append_event(&mut self, event: MemoryEvent) -> ThingdResult<MemoryEvent>;

    /// Append multiple events to a stream in a single transaction.
    ///
    /// This is significantly faster than calling `append_event` in a loop.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot append any event.
    fn append_events_batch(&mut self, events: Vec<MemoryEvent>) -> ThingdResult<Vec<MemoryEvent>> {
        let mut results = Vec::with_capacity(events.len());
        for event in events {
            results.push(self.append_event(event)?);
        }
        Ok(results)
    }

    /// List events, optionally filtered by stream, with pagination.
    ///
    /// Events are returned in ascending sequence order (oldest first).
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read events.
    fn list_events(
        &self,
        stream: Option<&str>,
        options: ListEventsOptions,
    ) -> ThingdResult<Vec<MemoryEvent>>;

    /// Read a stable bounded newest-first page from one stream.
    ///
    /// # Errors
    ///
    /// Returns an error when the stream, cursor, or backing-store read is invalid.
    fn list_events_page(
        &self,
        stream: &str,
        options: ListEventsPageOptions,
    ) -> ThingdResult<EventPage>;

    /// Delete the most recent event from a stream.
    ///
    /// Returns the deleted event, or `None` if the stream was empty or
    /// did not exist. This is useful for implementing undo patterns in
    /// event-sourced applications.
    ///
    /// Returns `ThingdError::Protected` when the stream is protected.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot delete the event.
    fn delete_last_event(&mut self, stream: &str) -> ThingdResult<Option<MemoryEvent>> {
        if self.is_protected_stream(stream) {
            return Err(ThingdError::Protected(format!(
                "stream '{stream}' is protected and cannot be modified"
            )));
        }
        Err(ThingdError::Storage(
            "delete_last_event is not supported by this adapter".into(),
        ))
    }

    /// Delete all events in a stream.
    ///
    /// Returns the number of events deleted. This is useful for cleaning
    /// up completed or expired event streams (e.g. finished game matches).
    ///
    /// Returns `ThingdError::Protected` when the stream is protected.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot delete the events.
    fn delete_stream(&mut self, stream: &str) -> ThingdResult<u64> {
        if self.is_protected_stream(stream) {
            return Err(ThingdError::Protected(format!(
                "stream '{stream}' is protected and cannot be modified"
            )));
        }
        Err(ThingdError::Storage(
            "delete_stream is not supported by this adapter".into(),
        ))
    }

    /// Count total events across all streams.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot count events.
    fn count_events(&self) -> ThingdResult<u64>;

    /// List all unique stream names.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list streams.
    fn list_streams(&self) -> ThingdResult<Vec<String>>;
}

/// Queue storage operations.
///
/// # Examples
///
/// ```rust
/// use thingd::{MemoryEngine, QueueStore, QueueJob, QueueJobStatus};
///
/// let mut store = MemoryEngine::new();
/// let job = QueueJob::new("emails", "job-1", r#"{"to":"alice@example.com"}"#, 3);
/// store.push_job(job).unwrap();
///
/// let claimed = store.claim_job("emails").unwrap();
/// assert!(claimed.is_some());
/// let job = claimed.unwrap();
/// assert_eq!(job.status, QueueJobStatus::Leased);
///
/// let completed = store.ack_job("emails", &job.id).unwrap();
/// assert_eq!(completed.unwrap().status, QueueJobStatus::Completed);
/// ```
pub trait QueueStore {
    /// Push a job onto a queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist the job.
    fn push_job(&mut self, job: QueueJob) -> ThingdResult<QueueJob>;

    /// Push multiple jobs onto a queue in a single transaction.
    ///
    /// This is significantly faster than calling `push_job` in a loop.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist any job.
    fn push_jobs_batch(&mut self, jobs: Vec<QueueJob>) -> ThingdResult<Vec<QueueJob>> {
        let mut results = Vec::with_capacity(jobs.len());
        for job in jobs {
            results.push(self.push_job(job)?);
        }
        Ok(results)
    }

    /// Claim the next ready job from a queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot claim a job.
    fn claim_job(&mut self, queue: &str) -> ThingdResult<Option<QueueJob>> {
        self.claim_job_with_options(queue, QueueClaimOptions::default())
    }

    /// Claim the next ready job from a queue with explicit options.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot claim a job.
    fn claim_job_with_options(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
    ) -> ThingdResult<Option<QueueJob>>;

    /// Claim up to `limit` ready jobs in one atomic storage batch.
    ///
    /// All returned jobs are leased before the method returns. If the batch
    /// fails, none of its claims are visible. The result may contain fewer
    /// than `limit` jobs when the queue has fewer currently available jobs.
    ///
    /// # Errors
    ///
    /// Returns an error when `limit` exceeds [`MAX_QUEUE_BATCH_ITEMS`] or the
    /// backing store cannot atomically claim the jobs.
    fn claim_jobs_with_options(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
        limit: usize,
    ) -> ThingdResult<Vec<QueueJob>> {
        let _ = (queue, options, limit);
        Err(ThingdError::Storage(
            "this store does not support atomic queue batch claims".to_string(),
        ))
    }

    /// Acknowledge a leased job as completed.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot update the job.
    fn ack_job(&mut self, queue: &str, id: &str) -> ThingdResult<Option<QueueJob>>;

    /// Complete a job only while the supplied claim still owns its lease.
    ///
    /// # Errors
    ///
    /// Returns a conflict if the lease has expired or belongs to another claim.
    fn ack_job_with_lease(
        &mut self,
        queue: &str,
        id: &str,
        lease_id: &str,
    ) -> ThingdResult<Option<QueueJob>> {
        let _ = (queue, id, lease_id);
        Err(ThingdError::Storage(
            "this store does not support lease-safe acknowledgements".to_string(),
        ))
    }

    /// Reject a job only while the supplied claim still owns its lease.
    ///
    /// # Errors
    ///
    /// Returns a conflict if the lease has expired or belongs to another claim.
    fn nack_job_with_lease(
        &mut self,
        queue: &str,
        id: &str,
        lease_id: &str,
        options: QueueNackOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        let _ = (queue, id, lease_id, options);
        Err(ThingdError::Storage(
            "this store does not support lease-safe rejection".to_string(),
        ))
    }

    /// Verify a claim before modifying its job.
    ///
    /// # Errors
    ///
    /// Returns a conflict for missing, expired or mismatched leases.
    fn check_queue_lease(&self, queue: &str, id: &str, lease_id: &str) -> ThingdResult<()> {
        let valid = self.list_jobs(queue)?.iter().any(|job| {
            job.id == id
                && job.status == crate::QueueJobStatus::Leased
                && job.lease_id.as_deref() == Some(lease_id)
                && job
                    .lease_expires_at_ms
                    .is_some_and(|expiry| expiry > crate::unix_timestamp_millis())
        });
        if valid {
            Ok(())
        } else {
            Err(ThingdError::Conflict(
                "queue lease is no longer active".to_string(),
            ))
        }
    }

    /// Acknowledge multiple leased jobs in one atomic storage batch.
    ///
    /// IDs must be unique. Every ID must identify a currently leased job; if
    /// any job is missing or not leased, the entire operation fails without
    /// acknowledging any of them.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate IDs, more than
    /// [`MAX_QUEUE_BATCH_ITEMS`] IDs, an unleased or missing job, or storage
    /// failure.
    fn ack_jobs(&mut self, queue: &str, ids: &[String]) -> ThingdResult<Vec<QueueJob>> {
        let _ = (queue, ids);
        Err(ThingdError::Storage(
            "this store does not support atomic queue batch acknowledgements".to_string(),
        ))
    }

    /// Claim and immediately ack a job in a single transaction.
    ///
    /// This is faster than calling `claim_job` + `ack_job` separately
    /// because it avoids per-operation transaction overhead.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot claim or ack the job.
    fn claim_and_ack(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        if let Some(job) = self.claim_job_with_options(queue, options)? {
            self.ack_job(queue, &job.id)
        } else {
            Ok(None)
        }
    }

    /// Claim and immediately complete up to `limit` jobs in one atomic batch.
    ///
    /// This operation is intended for consumers whose work is complete at
    /// claim time. It has one durability boundary for the whole returned set;
    /// use [`Self::claim_job`] followed by [`Self::ack_job`] when processing
    /// must remain independently acknowledged per job.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot atomically claim and
    /// complete the requested jobs.
    fn claim_and_ack_batch(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
        limit: usize,
    ) -> ThingdResult<Vec<QueueJob>> {
        let mut completed = Vec::with_capacity(limit);
        for _ in 0..limit {
            let Some(job) = self.claim_and_ack(queue, options)? else {
                break;
            };
            completed.push(job);
        }
        Ok(completed)
    }

    /// Reject a leased job for retry or dead-letter routing.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot update the job.
    fn nack_job(&mut self, queue: &str, id: &str) -> ThingdResult<Option<QueueJob>> {
        self.nack_job_with_options(queue, id, QueueNackOptions::default())
    }

    /// Reject a leased job for retry or dead-letter routing with explicit options.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot update the job.
    fn nack_job_with_options(
        &mut self,
        queue: &str,
        id: &str,
        options: QueueNackOptions,
    ) -> ThingdResult<Option<QueueJob>>;

    /// List all jobs in a queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read queue jobs.
    fn list_jobs(&self, queue: &str) -> ThingdResult<Vec<QueueJob>>;

    /// List dead-letter jobs in a queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read dead-letter jobs.
    fn list_dead_jobs(&self, queue: &str) -> ThingdResult<Vec<QueueJob>>;

    /// List all unique queue names.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot list queues.
    fn list_queues(&self) -> ThingdResult<Vec<String>>;

    /// Count total active jobs across all queues.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot count active jobs.
    fn count_active_jobs(&self) -> ThingdResult<u64>;

    /// Count total dead-letter jobs across all queues.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot count dead jobs.
    fn count_dead_jobs(&self) -> ThingdResult<u64>;
}

/// Search operations.
///
/// # Examples
///
/// ```rust
/// use thingd::{MemoryEngine, ObjectStore, Searcher, MemoryObject, SearchOptions};
///
/// let mut store = MemoryEngine::new();
/// store.put_object(MemoryObject::new("docs", "readme", "Getting started guide")).unwrap();
///
/// let results = store.search("getting started", SearchOptions::default()).unwrap();
/// assert!(!results.is_empty());
/// ```
pub trait Searcher {
    /// Search memory objects and event logs by query text.
    ///
    /// # Errors
    ///
    /// Returns an error when search query fails.
    fn search(
        &self,
        query: &str,
        options: crate::SearchOptions,
    ) -> ThingdResult<Vec<crate::SearchHit>>;
}

/// Graph link operations.
pub trait LinkStore {
    /// Create a new graph link.
    ///
    /// # Errors
    ///
    /// Returns an error when the link cannot be persisted.
    fn create_link(&mut self, link: crate::Link) -> ThingdResult<crate::Link>;

    /// Import a link while preserving its stable identifier.
    /// Identical existing records are accepted; conflicting records fail.
    ///
    /// # Errors
    ///
    /// Returns an error when the link is invalid or its identifier conflicts.
    fn import_link(&mut self, link: crate::Link) -> ThingdResult<crate::Link>;

    /// List links in stable identifier order using offset pagination.
    ///
    /// # Errors
    ///
    /// Returns an error when links cannot be read.
    fn list_links(&self, offset: usize, limit: usize) -> ThingdResult<Vec<crate::Link>>;

    /// Delete a graph link by id.
    ///
    /// # Errors
    ///
    /// Returns an error when the link cannot be deleted.
    fn delete_link(&mut self, id: &str) -> ThingdResult<bool>;

    /// Get a graph link by id.
    ///
    /// # Errors
    ///
    /// Returns an error when the link cannot be read.
    fn get_link(&self, id: &str) -> ThingdResult<Option<crate::Link>>;

    /// Get neighbors of a reference (outgoing, incoming, or both).
    ///
    /// # Errors
    ///
    /// Returns an error when neighbors cannot be queried.
    fn get_neighbors(
        &self,
        reference: &str,
        direction: crate::LinkDirection,
        options: crate::LinkQueryOptions,
    ) -> ThingdResult<Vec<crate::Link>>;

    /// Count total links.
    ///
    /// # Errors
    ///
    /// Returns an error when count fails.
    fn count_links(&self) -> ThingdResult<u64>;
}

/// Aggregation operations.
pub trait AggregateStore {
    /// Run a general aggregation query over objects in a collection.
    ///
    /// Supports count, sum, avg, min, max with optional `group_by`.
    ///
    /// # Errors
    ///
    /// Returns an error when the aggregation query fails.
    fn aggregate(
        &self,
        collection: &str,
        options: &AggregateOptions,
    ) -> ThingdResult<AggregateResult>;

    /// Run a time-bucketed aggregation query.
    ///
    /// Groups objects by hour/day/week/month and applies an aggregation function.
    ///
    /// # Errors
    ///
    /// Returns an error when the time-series query fails.
    fn timeseries(
        &self,
        collection: &str,
        options: &TimeSeriesOptions,
    ) -> ThingdResult<TimeSeriesResult>;
}

/// Vector search operations.
///
/// # Examples
///
/// ```rust
/// use thingd::{MemoryEngine, ObjectStore, VectorStore, MemoryObject, VectorSearchOptions};
///
/// let mut store = MemoryEngine::new();
/// store.put_object(
///     MemoryObject::new("docs", "a", r#"{"text":"hello"}"#)
///         .with_vector(vec![1.0, 0.0, 0.0]),
/// ).unwrap();
///
/// let results = store.vector_search("docs", &[0.9, 0.1, 0.0], VectorSearchOptions::default()).unwrap();
/// assert_eq!(results.len(), 1);
/// ```
pub trait VectorStore {
    /// Search objects by cosine similarity to the query vector.
    ///
    /// Returns results sorted by descending score (highest similarity first).
    /// When no vectors exist in the collection, returns an empty vec.
    ///
    /// # Errors
    ///
    /// Returns an error when the query vector is empty or its dimension does
    /// not match stored vectors.
    fn vector_search(
        &self,
        collection: &str,
        query_vector: &[f32],
        options: VectorSearchOptions,
    ) -> ThingdResult<Vec<VectorSearchHit>>;

    /// Add or update a vector for an object.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot persist the vector.
    fn add_vector(&mut self, collection: &str, id: &str, vector: &[f32]) -> ThingdResult<()>;

    /// Remove a vector for an object.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot remove the vector.
    fn remove_vector(&mut self, collection: &str, id: &str) -> ThingdResult<()>;
}

/// Full storage interface expected from thingd engine adapters.
pub trait ThingStore:
    EventLog
    + ObjectStore
    + QueueStore
    + Searcher
    + LinkStore
    + AggregateStore
    + VectorStore
    + SchemaStore
{
    /// Return an in-process wakeup handle when supported. The journal remains
    /// the source of truth, and wakeups may be coalesced.
    fn change_notifier(&self) -> Option<crate::ChangeNotifier> {
        None
    }

    /// Enable retained change capture with a bounded number of transaction groups,
    /// or disable it with `None`. Disabling invalidates existing cursors.
    ///
    /// # Errors
    /// Returns an error if the backend does not support capture or cannot persist it.
    fn configure_changes(&mut self, _retention: Option<u64>) -> ThingdResult<()> {
        Err(ThingdError::Storage(
            "change capture is unsupported by this backend".into(),
        ))
    }

    /// Read complete committed groups after an exclusive cursor. Without a cursor,
    /// reading starts at the retained floor. Expired cursors return a conflict.
    ///
    /// # Errors
    /// Returns an error when capture is disabled, the cursor is invalid, or storage fails.
    fn read_changes(
        &self,
        _cursor: Option<&crate::ChangeCursor>,
        _limit: usize,
    ) -> ThingdResult<crate::ChangePage> {
        Err(ThingdError::Storage(
            "change capture is unsupported by this backend".into(),
        ))
    }

    /// Capture a consistent object snapshot and its subsequent change cursor.
    /// The returned objects are owned and may be paged by the caller.
    ///
    /// # Errors
    /// Returns an error when capture is disabled or storage cannot read the snapshot.
    fn change_snapshot(
        &self,
        collections: Option<&[String]>,
    ) -> ThingdResult<(crate::ChangeCursor, Vec<MemoryObject>)> {
        let head = self.read_changes(None, 0)?.head;
        let objects = self.list_objects(collections, &ListObjectsOptions::default())?;
        Ok((head, objects))
    }
    /// Commit conditional object writes and events together, or commit nothing.
    /// A zero expected version means the object must not exist. Duplicate object
    /// keys, protected streams and reused event idempotency keys are rejected.
    /// A caller can include a create-only receipt object to fence retries.
    ///
    /// # Errors
    /// Returns a conflict on a failed precondition, or a storage error when the
    /// backend cannot provide atomic writes. The default fails closed.
    fn atomic_write(
        &mut self,
        _writes: Vec<crate::ConditionalObjectWrite>,
        _deletes: Vec<crate::ConditionalObjectDelete>,
        _events: Vec<MemoryEvent>,
        _replication: Option<&crate::ReplicationConfig>,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        Err(ThingdError::Storage(
            "atomic writes are unsupported by this backend".into(),
        ))
    }
    /// Execute a JSON-compatible atomic write request.
    ///
    /// # Errors
    /// Rejects non-object bodies, invalid input, conflicts and storage failures.
    fn execute_atomic_write(
        &mut self,
        request: crate::AtomicWriteRequest,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        self.execute_atomic_write_with_replication(request, None)
    }
    /// Execute an atomic request with optional source replication in the same commit.
    ///
    /// # Errors
    /// Returns an error for invalid input, conflicts or unsupported storage.
    fn execute_atomic_write_with_replication(
        &mut self,
        request: crate::AtomicWriteRequest,
        replication: Option<&crate::ReplicationConfig>,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        if request.writes.iter().any(|write| !write.body.is_object())
            || request.events.iter().any(|event| !event.body.is_object())
        {
            return Err(ThingdError::InvalidInput(
                "atomic write bodies must be JSON objects".into(),
            ));
        }
        let writes = request
            .writes
            .into_iter()
            .map(|write| crate::ConditionalObjectWrite {
                object: MemoryObject::new(write.collection, write.id, write.body.to_string()),
                expected_version: write.expected_version,
            })
            .collect();
        let events = request
            .events
            .into_iter()
            .map(|event| {
                let mut stored =
                    MemoryEvent::new(event.stream, event.event_type, event.body.to_string());
                stored.idempotency_key = event.idempotency_key;
                stored
            })
            .collect();
        self.atomic_write(writes, request.deletes, events, replication)
    }
    /// Return the optional background shadow state when this engine supports it.
    #[cfg(feature = "shadow-postgres")]
    fn shadow_status(&self) -> Option<crate::ShadowStatus> {
        None
    }

    /// Create a consistent physical checkpoint of this store when its backend supports it.
    ///
    /// The destination must not already exist. Backends that cannot create a
    /// reopenable physical checkpoint return an error rather than a logical export.
    ///
    /// # Errors
    ///
    /// Returns an error when physical checkpoints are unsupported or fail.
    fn backup_to(&self, _destination: &std::path::Path) -> ThingdResult<()> {
        Err(ThingdError::Storage(
            "physical backup is unavailable for this storage backend".to_string(),
        ))
    }

    /// Return the configured bounded recovery budget.
    fn recovery_budget(&self) -> crate::RecoveryBudget {
        crate::RecoveryBudget {
            batch_size: 32,
            pause_ms: 50,
            max_retries: 3,
            memory_limit_bytes: None,
        }
    }

    /// Mark recovery failed without dropping durable data.
    fn fail_storage_recovery(&mut self, message: String) {
        let _ = message;
    }

    /// Return whether the adapter has an asynchronous derived search rebuild
    /// that should be progressed by the hosting runtime.
    fn search_rebuild_required(&self) -> bool {
        false
    }

    /// Process one bounded asynchronous search rebuild batch.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the adapter cannot advance the rebuild.
    fn search_rebuild_step(&mut self, _batch_size: usize) -> ThingdResult<bool> {
        Ok(true)
    }

    /// Retry a degraded search rebuild when bounded recovery permits another generation.
    fn retry_search_rebuild(&mut self) -> bool {
        false
    }

    /// Return backend-specific asynchronous search rebuild status, when supported.
    #[cfg(feature = "persistent-engine")]
    fn search_rebuild_status(&self) -> Option<crate::SearchRebuildStatus> {
        None
    }

    /// Return backend-specific storage maintenance state.
    fn storage_maintenance_status(&self) -> crate::StorageMaintenanceStatus {
        crate::StorageMaintenanceStatus::default()
    }

    /// Request bounded durable maintenance when the backend has reached its
    /// configured journal ceiling. Returns `true` when the request changed
    /// the backend state and a recovery worker should be started.
    fn request_storage_recovery(&mut self) -> bool {
        false
    }

    /// Compact the primary durable store when supported.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend cannot persist or compact its data.
    fn compact_storage(&mut self) -> ThingdResult<()> {
        Err(ThingdError::Storage(
            "storage compaction is unavailable".to_string(),
        ))
    }

    /// Return bounded storage diagnostics. Adapters may add backend-specific
    /// details through their own APIs without changing this stable summary.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing store cannot read its counts.
    fn storage_diagnostics(&self) -> ThingdResult<StorageDiagnostics> {
        Ok(StorageDiagnostics {
            objects: self.count_objects()?,
            events: self.count_events()?,
            links: self.count_links()?,
            queues: self.list_queues()?.len() as u64,
            active_jobs: self.count_active_jobs()?,
            dead_jobs: self.count_dead_jobs()?,
            journal_bytes: 0,
            journal_count: 0,
        })
    }
}

#[cfg(feature = "persistent-engine")]
impl ThingStore for crate::PersistentEngine {
    fn change_notifier(&self) -> Option<crate::ChangeNotifier> {
        Some(self.change_notifier_handle())
    }

    fn configure_changes(&mut self, retention: Option<u64>) -> ThingdResult<()> {
        self.configure_change_feed(retention)
    }

    fn read_changes(
        &self,
        cursor: Option<&crate::ChangeCursor>,
        limit: usize,
    ) -> ThingdResult<crate::ChangePage> {
        self.read_change_feed(cursor, limit)
    }

    fn atomic_write(
        &mut self,
        writes: Vec<crate::ConditionalObjectWrite>,
        deletes: Vec<crate::ConditionalObjectDelete>,
        events: Vec<MemoryEvent>,
        replication: Option<&crate::ReplicationConfig>,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        self.write_objects_and_events(writes, deletes, events, replication)
    }
    #[cfg(feature = "shadow-postgres")]
    fn shadow_status(&self) -> Option<crate::ShadowStatus> {
        let status = self.shadow_status();
        (status.state != crate::ShadowState::Disabled).then_some(status)
    }

    fn backup_to(&self, destination: &std::path::Path) -> ThingdResult<()> {
        Self::backup_to(self, destination)
    }

    fn recovery_budget(&self) -> crate::RecoveryBudget {
        self.recovery_budget()
    }

    fn fail_storage_recovery(&mut self, message: String) {
        self.fail_storage_recovery(message);
    }

    fn search_rebuild_required(&self) -> bool {
        self.search_rebuild_required()
    }

    fn search_rebuild_step(&mut self, batch_size: usize) -> ThingdResult<bool> {
        self.search_rebuild_step(batch_size)
    }

    fn retry_search_rebuild(&mut self) -> bool {
        self.retry_search_rebuild()
    }

    fn search_rebuild_status(&self) -> Option<crate::SearchRebuildStatus> {
        self.search_rebuild_status()
    }

    fn storage_maintenance_status(&self) -> crate::StorageMaintenanceStatus {
        self.storage_maintenance_status()
    }

    fn request_storage_recovery(&mut self) -> bool {
        self.request_storage_recovery()
    }

    fn compact_storage(&mut self) -> ThingdResult<()> {
        self.compact_storage()
    }

    fn storage_diagnostics(&self) -> ThingdResult<StorageDiagnostics> {
        Ok(StorageDiagnostics {
            objects: self.count_objects()?,
            events: self.count_events()?,
            links: self.count_links()?,
            queues: self.list_queues()?.len() as u64,
            active_jobs: self.count_active_jobs()?,
            dead_jobs: self.count_dead_jobs()?,
            journal_bytes: self.journal_bytes(),
            journal_count: self.journal_count(),
        })
    }
}

/// Durable schema and migration metadata operations.
pub trait SchemaStore {
    /// Read the last applied canonical schema, if any.
    ///
    /// # Errors
    ///
    /// Returns an error when metadata cannot be read.
    fn get_schema_document(&self) -> ThingdResult<Option<StoredSchema>>;

    /// Store the canonical schema metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when metadata cannot be written.
    fn put_schema_document(&mut self, schema: StoredSchema) -> ThingdResult<()>;

    /// List applied migrations in deterministic order.
    ///
    /// # Errors
    ///
    /// Returns an error when migration metadata cannot be read.
    fn list_migrations(&self) -> ThingdResult<Vec<MigrationRecord>>;

    /// Record an applied migration.
    ///
    /// # Errors
    ///
    /// Returns an error when migration metadata cannot be written.
    fn record_migration(&mut self, migration: MigrationRecord) -> ThingdResult<()>;
}
