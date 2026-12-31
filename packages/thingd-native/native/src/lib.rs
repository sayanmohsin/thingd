#![allow(clippy::too_many_arguments)]

#[cfg(not(any(feature = "rocksdb-backend", feature = "thingdb-backend")))]
compile_error!(
    "enable at least one native storage backend: `rocksdb-backend` or `thingdb-backend`"
);

use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard};

use napi::bindgen_prelude::{Error, Result};
use napi_derive::napi;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "shadow-postgres")]
use thingd::ShadowConfig;
use thingd::{
    AggregateFunction, AggregateOptions, AggregateStore, EncryptionConfig, EventLog,
    IndexDefinition, Link, LinkDirection, LinkQueryOptions, LinkStore, ListEventsOptions,
    ListEventsPageOptions, ListObjectsOptions, MemoryEvent, MemoryObject, MigrationRecord,
    ObjectStore, PersistentBackend, PersistentEngine, PersistentOpenOptions, PutObjectOptions,
    QueueClaimOptions, QueueJob, QueueJobStatus, QueueNackOptions, QueueStore, SchemaOptions,
    SchemaStore, SearchOptions, Searcher, StoredSchema, ThingStore, TimeSeriesOptions,
    VectorSearchOptions, VectorStore,
};
use thingd_schema::parse as parse_schema_source;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchObjectInput {
    collection: String,
    id: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchEventInput {
    stream: String,
    event_type: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchJobInput {
    queue: String,
    id: String,
    body: String,
    max_attempts: u32,
    delay_ms: i64,
}

#[napi(object)]
pub struct NativeShadowConfig {
    pub provider: String,
    pub connection_string: String,
    pub instance_id: String,
    pub poll_interval_ms: Option<u32>,
    pub max_backlog_bytes: Option<u32>,
}

/// Wraps a MutexGuard on `Option<PersistentEngine>`.
/// `lock_store()` guarantees the inner `Option` is `Some` before constructing `EngineGuard`.
struct EngineGuard<'a>(MutexGuard<'a, Option<PersistentEngine>>);

impl<'a> Deref for EngineGuard<'a> {
    type Target = PersistentEngine;
    fn deref(&self) -> &PersistentEngine {
        match self.0.as_ref() {
            Some(engine) => engine,
            None => unreachable!("EngineGuard is only constructed when store is open"),
        }
    }
}

impl<'a> DerefMut for EngineGuard<'a> {
    fn deref_mut(&mut self) -> &mut PersistentEngine {
        match self.0.as_mut() {
            Some(engine) => engine,
            None => unreachable!("EngineGuard is only constructed when store is open"),
        }
    }
}

fn nonnegative_u64(value: i64, field: &str) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| Error::from_reason(format!("{field} must be a non-negative integer")))
}

#[napi]
#[derive(Clone)]
pub struct NativeThingStore {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}

/// Parse a `schema.thingd` source document and return its canonical JSON.
#[napi]
pub fn parse_schema(source: String) -> Result<String> {
    let schema =
        parse_schema_source(&source).map_err(|error| Error::from_reason(error.to_string()))?;
    let hash = schema
        .hash()
        .map_err(|error| Error::from_reason(error.to_string()))?;
    serde_json::to_string(&serde_json::json!({ "schema": schema, "hash": hash }))
        .map_err(|error| Error::from_reason(error.to_string()))
}

fn enforce_native_payload_limit(payload: &str, label: &str) -> Result<()> {
    let limit = std::env::var("THINGD_NATIVE_MAX_PAYLOAD_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if limit > 0 && payload.len() > limit {
        return Err(Error::from_reason(format!(
            "{label} payload exceeds THINGD_NATIVE_MAX_PAYLOAD_BYTES ({limit} bytes)"
        )));
    }
    Ok(())
}

fn enforce_native_batch_limit(count: usize, label: &str) -> Result<()> {
    let limit = std::env::var("THINGD_NATIVE_MAX_BATCH_ITEMS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if limit > 0 && count > limit {
        return Err(Error::from_reason(format!(
            "{label} contains {count} items; maximum is {limit}"
        )));
    }
    Ok(())
}

#[napi]
impl NativeThingStore {
    #[napi(js_name = "configureChanges")]
    pub fn configure_changes(&self, retention: Option<u32>) -> Result<()> {
        self.lock_store()?
            .configure_changes(retention.map(u64::from))
            .map_err(napi_error)
    }

    #[napi(js_name = "readChangesJson")]
    pub fn read_changes_json(&self, cursor_json: Option<String>, limit: u32) -> Result<String> {
        let cursor: Option<thingd::ChangeCursor> = cursor_json
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(napi_error)?;
        let page = self
            .lock_store()?
            .read_changes(cursor.as_ref(), limit as usize)
            .map_err(napi_error)?;
        to_json(&page)
    }

    #[napi(js_name = "changeSnapshotJson")]
    pub fn change_snapshot_json(&self, collections_json: String) -> Result<String> {
        let collections: Vec<String> =
            serde_json::from_str(&collections_json).map_err(napi_error)?;
        let snapshot = self
            .lock_store()?
            .change_snapshot(Some(&collections))
            .map_err(napi_error)?;
        to_json(&snapshot)
    }
    #[napi(js_name = "restoreShadow")]
    pub fn restore_shadow(
        provider: String,
        connection_string: String,
        instance_id: String,
        destination: String,
        backend: String,
        encryption_key: Option<String>,
    ) -> Result<String> {
        let backend = match backend.as_str() {
            "rocksdb" => PersistentBackend::RocksDb,
            "thingdb" => PersistentBackend::ThingDb,
            _ => return Err(Error::from_reason("backend must be rocksdb or thingdb")),
        };
        let encryption = encryption_key
            .as_deref()
            .map(parse_hex_key)
            .transpose()
            .map_err(napi_error)?
            .map(|key| EncryptionConfig::from_key(&key))
            .transpose()
            .map_err(napi_error)?;
        #[cfg(feature = "shadow-postgres")]
        {
            PersistentEngine::restore_shadow_from_provider(
                &provider,
                &connection_string,
                &instance_id,
                destination,
                backend,
                encryption,
            )
            .map(|cursor| cursor.to_string())
            .map_err(napi_error)
        }
        #[cfg(not(feature = "shadow-postgres"))]
        {
            let _ = (
                provider,
                connection_string,
                instance_id,
                destination,
                backend,
                encryption,
            );
            Err(Error::from_reason(
                "this native Thingd build does not include PostgreSQL Shadow Mode",
            ))
        }
    }

    #[napi(js_name = "shadowStatusJson")]
    pub fn shadow_status_json(&self) -> Result<Option<String>> {
        let store = self.lock_store()?;
        #[cfg(feature = "shadow-postgres")]
        {
            let status = store.shadow_status();
            let state = match status.state {
                thingd::ShadowState::Disabled => "disabled",
                thingd::ShadowState::Starting => "starting",
                thingd::ShadowState::Syncing => "syncing",
                thingd::ShadowState::Ready => "ready",
                thingd::ShadowState::Degraded => "degraded",
                thingd::ShadowState::RebuildRequired => "rebuild_required",
                thingd::ShadowState::Failed => "failed",
            };
            serde_json::to_string(&serde_json::json!({
                "instanceId": status.instance_id,
                "state": state,
                "committedCursor": status.committed_cursor.map(|cursor| cursor.to_string()),
                "unsyncedTailAtRisk": status.unsynced_tail_at_risk,
                "lastError": status.last_error,
            }))
            .map(Some)
            .map_err(|error| Error::from_reason(error.to_string()))
        }
        #[cfg(not(feature = "shadow-postgres"))]
        {
            let _ = store;
            Ok(None)
        }
    }

    #[napi]
    pub fn backup_to(&self, path: String) -> Result<()> {
        let store = self.lock_store()?;
        store.backup_to(path).map_err(napi_error)
    }

    #[napi]
    pub fn checkpoint(&self) -> Result<()> {
        let store = self.lock_store()?;
        store.checkpoint().map_err(napi_error)
    }

    #[napi]
    pub fn compact(&self) -> Result<()> {
        let mut store = self.lock_store()?;
        store.compact_storage().map_err(napi_error)
    }

    #[napi(factory)]
    pub fn open(
        path: String,
        encryption_key: Option<String>,
        shadow: Option<NativeShadowConfig>,
    ) -> Result<Self> {
        if (path == ":memory:" || path.is_empty()) && shadow.is_some() {
            return Err(Error::from_reason(
                "PostgreSQL Shadow Mode requires durable native storage",
            ));
        }
        let encryption = encryption_key
            .as_deref()
            .map(parse_hex_key)
            .transpose()
            .map_err(napi_error)?
            .map(|key| EncryptionConfig::from_key(&key))
            .transpose()
            .map_err(napi_error)?;
        let has_encryption = encryption.is_some();
        #[cfg(feature = "shadow-postgres")]
        let shadow = shadow
            .map(|shadow| -> Result<ShadowConfig> {
                let mut config = ShadowConfig::from_provider(
                    &shadow.provider,
                    shadow.connection_string,
                    shadow.instance_id,
                )
                .map_err(napi_error)?;
                if let Some(interval) = shadow.poll_interval_ms {
                    config = config.with_poll_interval_ms(u64::from(interval));
                }
                if let Some(max_backlog_bytes) = shadow.max_backlog_bytes {
                    config = config.with_max_backlog_bytes(u64::from(max_backlog_bytes));
                }
                Ok(config)
            })
            .transpose()?;
        #[cfg(not(feature = "shadow-postgres"))]
        if shadow.is_some() {
            return Err(Error::from_reason(
                "this native Thingd build does not include PostgreSQL Shadow Mode",
            ));
        }
        let options = PersistentOpenOptions {
            backend: match std::env::var("THINGD_STORAGE_BACKEND").as_deref() {
                Ok("thingdb") => PersistentBackend::ThingDb,
                _ => PersistentBackend::RocksDb,
            },
            encryption,
            #[cfg(feature = "shadow-postgres")]
            shadow,
            ..PersistentOpenOptions::default()
        };
        let store = if path == ":memory:" || path.is_empty() {
            if has_encryption {
                return Err(Error::from_reason(
                    "encryption is not supported for non-durable memory storage",
                ));
            }
            PersistentEngine::open_in_memory_with_backend(PersistentBackend::ThingDb)
                .map_err(napi_error)?
        } else {
            PersistentEngine::open_with_options(&path, options).map_err(napi_error)?
        };

        Ok(Self {
            store: Arc::new(Mutex::new(Some(store))),
        })
    }

    #[napi(js_name = "putObjectJson")]
    pub fn put_object_json(
        &self,
        collection: String,
        id: String,
        body: String,
        expected_version: Option<i64>,
    ) -> Result<String> {
        enforce_native_payload_limit(&body, "object")?;
        let mut store = self.lock_store()?;
        let mut object = MemoryObject::new(collection, id, body);
        // Extract optional vector from body JSON
        if let Ok(body_val) = serde_json::from_str::<Value>(&object.body)
            && let Some(vector) = body_val.get("vector").and_then(|v| v.as_array())
        {
            let vec: Vec<f32> = vector
                .iter()
                .filter_map(|v| v.as_f64().map(|f| f as f32))
                .collect();
            if !vec.is_empty() {
                object = object.with_vector(vec);
            }
        }
        let object = if let Some(version) = expected_version {
            let opts = PutObjectOptions {
                expected_version: Some(nonnegative_u64(version, "expectedVersion")?),
                ..Default::default()
            };
            store
                .put_object_with_options(object, opts)
                .map_err(napi_error)?
        } else {
            store.put_object(object).map_err(napi_error)?
        };

        to_json(&object_record(object))
    }

    #[napi(js_name = "getObjectJson")]
    pub fn get_object_json(&self, collection: String, id: String) -> Result<Option<String>> {
        let store = self.lock_store()?;
        let object = store
            .get_object(&collection, &id)
            .map_err(napi_error)?
            .map(object_record)
            .map(|record| to_json(&record))
            .transpose()?;

        Ok(object)
    }

    #[napi(js_name = "getObjectsBatchJson")]
    pub fn get_objects_batch_json(&self, collection: String, ids: Vec<String>) -> Result<String> {
        let store = self.lock_store()?;
        let objects = store
            .get_objects_batch(&collection, &ids)
            .map_err(napi_error)?;
        let records: Vec<Option<NativeObjectRecord>> = objects
            .into_iter()
            .map(|opt| opt.map(object_record))
            .collect();
        to_json(&records)
    }

    #[napi(js_name = "createIndexJson")]
    pub fn create_index_json(&self, collection: String, field: String) -> Result<()> {
        let mut store = self.lock_store()?;
        store.create_index(&collection, &field).map_err(napi_error)
    }

    #[napi(js_name = "createUniqueIndexJson")]
    pub fn create_unique_index_json(&self, collection: String, field: String) -> Result<()> {
        let mut store = self.lock_store()?;
        store
            .create_index_definition(IndexDefinition {
                collection,
                field,
                unique: true,
            })
            .map_err(napi_error)
    }

    #[napi(js_name = "deleteIndexJson")]
    pub fn delete_index_json(&self, collection: String, field: String) -> Result<bool> {
        let mut store = self.lock_store()?;
        store.delete_index(&collection, &field).map_err(napi_error)
    }

    #[napi(js_name = "listIndexesJson")]
    pub fn list_indexes_json(&self) -> Result<String> {
        let store = self.lock_store()?;
        let indexes = store.list_indexes().map_err(napi_error)?;
        to_json(&indexes)
    }

    #[napi(js_name = "listObjectsJson")]
    pub fn list_objects_json(
        &self,
        collections_json: Option<String>,
        filter_json: Option<String>,
        limit: Option<i64>,
        offset: Option<i64>,
        sort_field: Option<String>,
        sort_direction: Option<String>,
    ) -> Result<AsyncTask<ListObjectsTask>> {
        Ok(AsyncTask::new(ListObjectsTask {
            store: self.store.clone(),
            collections_json,
            filter_json,
            limit,
            offset,
            sort_field,
            sort_direction,
        }))
    }

    #[napi(js_name = "deleteObject")]
    pub fn delete_object(&self, collection: String, id: String) -> Result<bool> {
        let mut store = self.lock_store()?;
        store.delete_object(&collection, &id).map_err(napi_error)
    }

    #[napi(js_name = "appendEventJson")]
    pub fn append_event_json(&self, stream: String, body: String) -> Result<String> {
        enforce_native_payload_limit(&body, "event")?;
        let mut store = self.lock_store()?;
        let event_type = event_type_from_body(&body);
        let idempotency_key = extract_idempotency_key(&body);
        let mut event = MemoryEvent::new(stream, event_type, body);
        if let Some(key) = idempotency_key {
            event.idempotency_key = key;
        }
        let event = store.append_event(event).map_err(napi_error)?;

        to_json(&event_record(event))
    }

    #[napi(js_name = "listEventsJson")]
    pub fn list_events_json(
        &self,
        stream: Option<String>,
        from_sequence: Option<i64>,
        limit: Option<i64>,
        since: Option<String>,
    ) -> Result<String> {
        let store = self.lock_store()?;
        let events = store
            .list_events(
                stream.as_deref(),
                ListEventsOptions {
                    from_sequence: from_sequence
                        .map(|v| nonnegative_u64(v, "fromSequence"))
                        .transpose()?,
                    limit: limit.map(|v| nonnegative_u64(v, "limit")).transpose()?,
                    since,
                },
            )
            .map_err(napi_error)?
            .into_iter()
            .map(event_record)
            .collect::<Vec<_>>();

        to_json(&events)
    }

    #[napi(js_name = "listEventsPageJson")]
    pub fn list_events_page_json(
        &self,
        stream: String,
        cursor: Option<String>,
        limit: Option<i64>,
        since: Option<String>,
    ) -> Result<String> {
        let store = self.lock_store()?;
        let page = store
            .list_events_page(
                &stream,
                ListEventsPageOptions {
                    cursor,
                    limit: limit.map(|v| nonnegative_u64(v, "limit")).transpose()?,
                    since,
                },
            )
            .map_err(napi_error)?;
        let events = page
            .events
            .into_iter()
            .map(event_record)
            .collect::<Vec<_>>();
        to_json(&serde_json::json!({
            "events": events,
            "nextCursor": page.next_cursor,
            "hasMore": page.has_more,
        }))
    }

    #[napi(js_name = "pushJobJson")]
    pub fn push_job_json(
        &self,
        queue: String,
        id: String,
        body: String,
        max_attempts: u32,
        delay_ms: i64,
        priority: Option<i32>,
    ) -> Result<String> {
        enforce_native_payload_limit(&body, "queue job")?;
        let mut job = QueueJob::new(queue, id, body, max_attempts);
        if delay_ms > 0 {
            job = job.delay_by_ms(nonnegative_u64(delay_ms, "delayMs")?);
        }
        if let Some(p) = priority {
            job = job.with_priority(p);
        }

        let mut store = self.lock_store()?;
        let stored = store.push_job(job).map_err(napi_error)?;

        to_json(&job_record(stored))
    }

    #[napi(js_name = "claimJobJson")]
    pub fn claim_job_json(&self, queue: String, lease_ms: i64) -> Result<Option<String>> {
        let mut store = self.lock_store()?;
        let job = store
            .claim_job_with_options(&queue, QueueClaimOptions::new(non_negative_u64(lease_ms)?))
            .map_err(napi_error)?
            .map(job_record)
            .map(|record| to_json(&record))
            .transpose()?;

        Ok(job)
    }

    #[napi(js_name = "claimJobsJson")]
    pub fn claim_jobs_json(&self, queue: String, lease_ms: i64, limit: u32) -> Result<String> {
        let mut store = self.lock_store()?;
        let jobs = store
            .claim_jobs_with_options(
                &queue,
                QueueClaimOptions::new(non_negative_u64(lease_ms)?),
                usize::try_from(limit).map_err(napi_error)?,
            )
            .map_err(napi_error)?
            .into_iter()
            .map(job_record)
            .collect::<Vec<_>>();

        to_json(&jobs)
    }

    #[napi(js_name = "ackJobJson")]
    pub fn ack_job_json(
        &self,
        queue: String,
        id: String,
        lease_id: Option<String>,
    ) -> Result<String> {
        let mut store = self.lock_store()?;
        if let Some(ref lease) = lease_id {
            match store.check_queue_lease(&queue, &id, lease) {
                Ok(()) => {},
                Err(thingd::ThingdError::Conflict(_)) => {
                    return to_json(&NativeQueueJobResult::failed("lease_mismatch"));
                },
                Err(error) => return Err(napi_error(error)),
            }
        }
        let result = match current_job_status(&store, &queue, &id)? {
            None => NativeQueueJobResult::failed("not_found"),
            Some(QueueJobStatus::Completed | QueueJobStatus::Dead) => {
                NativeQueueJobResult::failed("terminal")
            },
            Some(QueueJobStatus::Ready) => NativeQueueJobResult::failed("not_leased"),
            Some(QueueJobStatus::Leased) => {
                let job = store
                    .ack_job(&queue, &id)
                    .map_err(napi_error)?
                    .ok_or_else(|| Error::from_reason("leased job disappeared during ack"))?;
                NativeQueueJobResult::ok(job_record(job))
            },
        };

        to_json(&result)
    }

    #[napi(js_name = "ackJobsJson")]
    pub fn ack_jobs_json(&self, queue: String, ids_json: String) -> Result<String> {
        enforce_native_payload_limit(&ids_json, "queue job IDs")?;
        let ids: Vec<String> = serde_json::from_str(&ids_json)
            .map_err(|error| Error::from_reason(format!("Invalid queue job IDs: {error}")))?;
        let mut store = self.lock_store()?;
        let jobs = store.ack_jobs(&queue, &ids).map_err(napi_error)?;

        to_json(&jobs.into_iter().map(job_record).collect::<Vec<_>>())
    }

    #[napi(js_name = "nackJobJson")]
    pub fn nack_job_json(
        &self,
        queue: String,
        id: String,
        delay_ms: i64,
        error: Option<String>,
        lease_id: Option<String>,
    ) -> Result<String> {
        let mut store = self.lock_store()?;
        if let Some(ref lease) = lease_id {
            match store.check_queue_lease(&queue, &id, lease) {
                Ok(()) => {},
                Err(thingd::ThingdError::Conflict(_)) => {
                    return to_json(&NativeQueueJobResult::failed("lease_mismatch"));
                },
                Err(error) => return Err(napi_error(error)),
            }
        }
        let result = match current_job_status(&store, &queue, &id)? {
            None => NativeQueueJobResult::failed("not_found"),
            Some(QueueJobStatus::Completed | QueueJobStatus::Dead) => {
                NativeQueueJobResult::failed("terminal")
            },
            Some(QueueJobStatus::Ready) => NativeQueueJobResult::failed("not_leased"),
            Some(QueueJobStatus::Leased) => {
                let job = store
                    .nack_job_with_options(
                        &queue,
                        &id,
                        QueueNackOptions::with_error(
                            non_negative_u64(delay_ms)?,
                            error.unwrap_or_default(),
                        ),
                    )
                    .map_err(napi_error)?
                    .ok_or_else(|| Error::from_reason("leased job disappeared during nack"))?;
                NativeQueueJobResult::ok(job_record(job))
            },
        };

        to_json(&result)
    }

    #[napi(js_name = "listJobsJson")]
    pub fn list_jobs_json(&self, queue: String) -> Result<String> {
        let store = self.lock_store()?;
        let jobs = store
            .list_jobs(&queue)
            .map_err(napi_error)?
            .into_iter()
            .map(job_record)
            .collect::<Vec<_>>();

        to_json(&jobs)
    }

    #[napi(js_name = "listDeadJobsJson")]
    pub fn list_dead_jobs_json(&self, queue: String) -> Result<String> {
        let store = self.lock_store()?;
        let jobs = store
            .list_dead_jobs(&queue)
            .map_err(napi_error)?
            .into_iter()
            .map(job_record)
            .collect::<Vec<_>>();

        to_json(&jobs)
    }

    #[napi(js_name = "listQueuesJson")]
    pub fn list_queues_json(&self) -> Result<String> {
        let store = self.lock_store()?;
        let queues = store.list_queues().map_err(napi_error)?;
        to_json(&queues)
    }

    #[napi(js_name = "atomicWriteJson")]
    pub fn atomic_write_json(&self, request_json: String) -> Result<String> {
        enforce_native_payload_limit(&request_json, "atomic write")?;
        let request: thingd::AtomicWriteRequest =
            serde_json::from_str(&request_json).map_err(napi_error)?;
        enforce_native_batch_limit(
            request.writes.len() + request.deletes.len() + request.events.len(),
            "atomic write",
        )?;
        let mut store = self.lock_store()?;
        let result = store.execute_atomic_write(request).map_err(napi_error)?;
        to_json(&result)
    }

    #[napi(js_name = "putObjectsBatchJson")]
    pub fn put_objects_batch_json(&self, objects_json: String) -> Result<String> {
        enforce_native_payload_limit(&objects_json, "object batch")?;
        let objects: Vec<BatchObjectInput> =
            serde_json::from_str(&objects_json).map_err(napi_error)?;
        enforce_native_batch_limit(objects.len(), "object batch")?;
        let memory_objects: Vec<MemoryObject> = objects
            .into_iter()
            .map(|o| MemoryObject::new(o.collection, o.id, o.body))
            .collect();

        let mut store = self.lock_store()?;
        let results = store
            .put_objects_batch(memory_objects)
            .map_err(napi_error)?;
        let records: Vec<NativeObjectRecord> = results.into_iter().map(object_record).collect();
        to_json(&records)
    }

    #[napi(js_name = "appendEventsBatchJson")]
    pub fn append_events_batch_json(&self, events_json: String) -> Result<String> {
        enforce_native_payload_limit(&events_json, "event batch")?;
        let events: Vec<BatchEventInput> =
            serde_json::from_str(&events_json).map_err(napi_error)?;
        enforce_native_batch_limit(events.len(), "event batch")?;
        let memory_events: Vec<MemoryEvent> = events
            .into_iter()
            .map(|e| MemoryEvent::new(e.stream, e.event_type, e.body))
            .collect();

        let mut store = self.lock_store()?;
        let results = store
            .append_events_batch(memory_events)
            .map_err(napi_error)?;
        let records: Vec<NativeEventRecord> = results.into_iter().map(event_record).collect();
        to_json(&records)
    }

    #[napi(js_name = "pushJobsBatchJson")]
    pub fn push_jobs_batch_json(&self, jobs_json: String) -> Result<String> {
        enforce_native_payload_limit(&jobs_json, "queue batch")?;
        let jobs: Vec<BatchJobInput> = serde_json::from_str(&jobs_json).map_err(napi_error)?;
        enforce_native_batch_limit(jobs.len(), "queue batch")?;
        let queue_jobs: Vec<QueueJob> = jobs
            .into_iter()
            .map(|j| {
                let mut job = QueueJob::new(j.queue, j.id, j.body, j.max_attempts);
                if j.delay_ms > 0 {
                    job = job.delay_by_ms(j.delay_ms as u64);
                }
                job
            })
            .collect();

        let mut store = self.lock_store()?;
        let results = store.push_jobs_batch(queue_jobs).map_err(napi_error)?;
        let records: Vec<NativeQueueJobRecord> = results.into_iter().map(job_record).collect();
        to_json(&records)
    }

    #[napi(js_name = "searchJson")]
    pub fn search_json(
        &self,
        query: String,
        collections_json: Option<String>,
        limit: Option<u32>,
        filter_json: Option<String>,
    ) -> Result<AsyncTask<SearchTask>> {
        Ok(AsyncTask::new(SearchTask {
            store: self.store.clone(),
            query,
            collections_json,
            limit,
            filter_json,
        }))
    }

    #[napi(js_name = "vectorSearchJson")]
    pub fn vector_search_json(
        &self,
        collection: String,
        query_vector_json: String,
        top_k: Option<u32>,
        filter_json: Option<String>,
    ) -> Result<String> {
        let query_vector: Vec<f32> =
            serde_json::from_str(&query_vector_json).map_err(napi_error)?;
        let top_k = top_k.map(|k| k as usize);
        let filter = filter_json
            .map(|json| serde_json::from_str::<Value>(&json).map_err(napi_error))
            .transpose()?;

        let options = VectorSearchOptions { top_k, filter };
        let store = self.lock_store()?;
        let hits = store
            .vector_search(&collection, &query_vector, options)
            .map_err(napi_error)?;

        to_json(&hits)
    }

    #[napi(js_name = "deleteObjectsBatchJson")]
    pub fn delete_objects_batch_json(&self, keys_json: String) -> Result<u32> {
        let keys: Vec<(String, String)> = serde_json::from_str(&keys_json).map_err(napi_error)?;
        let mut store = self.lock_store()?;
        let count = store.delete_objects_batch(&keys).map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    #[napi(js_name = "createLinkJson")]
    pub fn create_link_json(
        &self,
        from_ref: String,
        link_type: String,
        to_ref: String,
        weight: Option<f64>,
        metadata_json: Option<String>,
    ) -> Result<String> {
        let mut store = self.lock_store()?;
        let mut link = Link::new(from_ref, link_type, to_ref);
        if let Some(w) = weight {
            link = link.with_weight(w);
        }
        if let Some(m) = metadata_json {
            link = link.with_metadata(m);
        }

        let created = store.create_link(link).map_err(napi_error)?;
        to_json(&link_record(created))
    }

    #[napi(js_name = "deleteLink")]
    pub fn delete_link(&self, id: String) -> Result<bool> {
        let mut store = self.lock_store()?;
        store.delete_link(&id).map_err(napi_error)
    }

    #[napi(js_name = "getLinkJson")]
    pub fn get_link_json(&self, id: String) -> Result<Option<String>> {
        let store = self.lock_store()?;
        let link = store
            .get_link(&id)
            .map_err(napi_error)?
            .map(link_record)
            .map(|record| to_json(&record))
            .transpose()?;

        Ok(link)
    }

    #[napi(js_name = "getNeighborsJson")]
    pub fn get_neighbors_json(
        &self,
        reference: String,
        direction: String,
        link_type: Option<String>,
        limit: Option<i64>,
    ) -> Result<String> {
        let dir = match direction.as_str() {
            "Outgoing" => LinkDirection::Outgoing,
            "Incoming" => LinkDirection::Incoming,
            "Both" => LinkDirection::Both,
            _ => return Err(Error::from_reason("invalid direction")),
        };
        let options = LinkQueryOptions {
            link_type,
            limit: limit.map(|l| l as usize),
        };

        let store = self.lock_store()?;
        let links = store
            .get_neighbors(&reference, dir, options)
            .map_err(napi_error)?
            .into_iter()
            .map(link_record)
            .collect::<Vec<_>>();

        to_json(&links)
    }

    #[napi(js_name = "listLinksJson")]
    pub fn list_links_json(&self, offset: i64, limit: i64) -> Result<String> {
        let offset = usize::try_from(offset).map_err(napi_error)?;
        let limit = usize::try_from(limit).map_err(napi_error)?;
        let store = self.lock_store()?;
        let links = store
            .list_links(offset, limit)
            .map_err(napi_error)?
            .into_iter()
            .map(link_record)
            .collect::<Vec<_>>();
        to_json(&links)
    }

    #[napi(js_name = "importLinkJson")]
    pub fn import_link_json(&self, link_json: String) -> Result<String> {
        let link: Link = serde_json::from_str(&link_json).map_err(napi_error)?;
        let mut store = self.lock_store()?;
        let imported = store.import_link(link).map_err(napi_error)?;
        to_json(&link_record(imported))
    }

    #[napi(js_name = "aggregateJson")]
    pub fn aggregate_json(
        &self,
        collection: String,
        function: String,
        field: Option<String>,
        group_by: Option<String>,
        filter_json: Option<String>,
    ) -> Result<String> {
        let agg_function = match function.as_str() {
            "count" => AggregateFunction::Count,
            "sum" => AggregateFunction::Sum,
            "avg" => AggregateFunction::Avg,
            "min" => AggregateFunction::Min,
            "max" => AggregateFunction::Max,
            _ => return Err(Error::from_reason(format!("unknown function '{function}'"))),
        };

        let filter = parse_filter_json(filter_json)?;

        let options = AggregateOptions {
            filter,
            group_by,
            function: agg_function,
            field,
        };

        let store = self.lock_store()?;
        let result = store.aggregate(&collection, &options).map_err(napi_error)?;

        to_json(&AggregateResultRecord {
            total: result.total,
            groups: result
                .groups
                .into_iter()
                .map(|g| AggregateGroupRecord {
                    key: g.key,
                    value: g.value,
                })
                .collect(),
        })
    }

    #[napi(js_name = "timeseriesJson")]
    pub fn timeseries_json(
        &self,
        collection: String,
        function: String,
        field: Option<String>,
        bucket: String,
        from: Option<String>,
        to: Option<String>,
        filter_json: Option<String>,
    ) -> Result<String> {
        let agg_function = match function.as_str() {
            "count" => AggregateFunction::Count,
            "sum" => AggregateFunction::Sum,
            "avg" => AggregateFunction::Avg,
            "min" => AggregateFunction::Min,
            "max" => AggregateFunction::Max,
            _ => return Err(Error::from_reason(format!("unknown function '{function}'"))),
        };

        let time_bucket = match bucket.as_str() {
            "hour" => thingd::TimeBucket::Hour,
            "day" => thingd::TimeBucket::Day,
            "week" => thingd::TimeBucket::Week,
            "month" => thingd::TimeBucket::Month,
            _ => return Err(Error::from_reason(format!("unknown bucket '{bucket}'"))),
        };

        let filter = parse_filter_json(filter_json)?;

        let options = TimeSeriesOptions {
            filter,
            bucket: time_bucket,
            function: agg_function,
            field,
            from,
            to,
        };

        let store = self.lock_store()?;
        let result = store
            .timeseries(&collection, &options)
            .map_err(napi_error)?;

        to_json(&TimeSeriesResultRecord {
            buckets: result
                .buckets
                .into_iter()
                .map(|b| TimeSeriesBucketRecord {
                    label: b.label,
                    value: b.value,
                })
                .collect(),
        })
    }

    #[napi(js_name = "schemaJson")]
    pub fn schema_json(
        &self,
        collection: Option<String>,
        sample_size: Option<i64>,
    ) -> Result<String> {
        let store = self.lock_store()?;
        let options = SchemaOptions {
            sample_size: sample_size.map(|s| s as usize),
        };
        let schemas = store
            .schema(collection.as_deref(), &options)
            .map_err(napi_error)?;
        to_json(&schemas)
    }

    #[napi(js_name = "getSchemaDocumentJson")]
    pub fn get_schema_document_json(&self) -> Result<Option<String>> {
        let store = self.lock_store()?;
        store
            .get_schema_document()
            .map_err(napi_error)
            .and_then(|schema| schema.map(|value| to_json(&value)).transpose())
    }

    #[napi(js_name = "putSchemaDocumentJson")]
    pub fn put_schema_document_json(
        &self,
        schema_json: String,
        hash: String,
        updated_at: String,
    ) -> Result<()> {
        let mut store = self.lock_store()?;
        store
            .put_schema_document(StoredSchema {
                schema_json,
                hash,
                updated_at,
            })
            .map_err(napi_error)
    }

    #[napi(js_name = "listMigrationsJson")]
    pub fn list_migrations_json(&self) -> Result<String> {
        let store = self.lock_store()?;
        to_json(&store.list_migrations().map_err(napi_error)?)
    }

    #[napi(js_name = "recordMigrationJson")]
    pub fn record_migration_json(
        &self,
        id: String,
        hash: String,
        applied_at: String,
    ) -> Result<()> {
        let mut store = self.lock_store()?;
        store
            .record_migration(MigrationRecord {
                id,
                hash,
                applied_at,
            })
            .map_err(napi_error)
    }

    #[napi]
    pub fn close(&self) {
        if let Ok(mut guard) = self.store.lock() {
            *guard = None;
        }
    }
}

fn parse_hex_key(value: &str) -> Result<Vec<u8>> {
    if value.len() != 64 {
        return Err(Error::from_reason(
            "invalid encryption key: expected 64 hexadecimal characters (32 bytes)".to_string(),
        ));
    }
    (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16).map_err(|_| {
                Error::from_reason("invalid encryption key: expected hexadecimal characters")
            })
        })
        .collect()
}

/// Explicitly migrate or rotate a database into a new destination.
#[napi]
pub fn reencrypt(
    source_path: String,
    destination_path: String,
    source_key: Option<String>,
    destination_key: Option<String>,
    allow_plaintext_output: bool,
) -> Result<()> {
    let source_options = PersistentOpenOptions {
        encryption: source_key
            .as_deref()
            .map(parse_hex_key)
            .transpose()
            .map_err(napi_error)?
            .map(|key| EncryptionConfig::from_key(&key))
            .transpose()
            .map_err(napi_error)?,
        ..PersistentOpenOptions::default()
    };
    let destination_options = PersistentOpenOptions {
        encryption: destination_key
            .as_deref()
            .map(parse_hex_key)
            .transpose()
            .map_err(napi_error)?
            .map(|key| EncryptionConfig::from_key(&key))
            .transpose()
            .map_err(napi_error)?,
        allow_plaintext_output,
        ..PersistentOpenOptions::default()
    };
    PersistentEngine::reencrypt_to(
        source_path,
        destination_path,
        source_options,
        destination_options,
    )
    .map_err(napi_error)
}

/// Repack a native database into a fresh directory, discarding journal history.
#[napi]
pub fn repack(
    source_path: String,
    destination_path: String,
    encryption_key: Option<String>,
) -> Result<()> {
    let encryption = encryption_key
        .as_deref()
        .map(parse_hex_key)
        .transpose()
        .map_err(napi_error)?
        .map(|key| EncryptionConfig::from_key(&key))
        .transpose()
        .map_err(napi_error)?;
    PersistentEngine::repack_to(source_path, destination_path, encryption).map_err(napi_error)
}

use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Task};

pub struct ListObjectsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
    collections_json: Option<String>,
    filter_json: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    sort_field: Option<String>,
    sort_direction: Option<String>,
}

pub struct SearchTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
    query: String,
    collections_json: Option<String>,
    limit: Option<u32>,
    filter_json: Option<String>,
}

#[napi]
impl Task for SearchTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<Self::Output> {
        let collections = parse_optional_string_array(self.collections_json.clone())?;
        let filter = self
            .filter_json
            .as_ref()
            .map(|json| serde_json::from_str::<Value>(json).map_err(napi_error))
            .transpose()?;
        let options = SearchOptions {
            collections,
            limit: self.limit.map(|value| value as usize),
            filter,
        };
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let hits = store.search(&self.query, options).map_err(napi_error)?;
        let records = hits
            .into_iter()
            .map(|hit| NativeSearchHit {
                kind: hit.kind,
                collection: hit.collection,
                id: hit.id,
                text: hit.text,
                score: hit.score,
                body: hit.body,
                version: hit.version,
                created_at: hit.created_at,
                updated_at: hit.updated_at,
                event_type: hit.event_type,
            })
            .collect::<Vec<_>>();
        to_json(&records)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
impl Task for ListObjectsTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<Self::Output> {
        let collections = parse_optional_string_array(self.collections_json.clone())?;

        let filter_pairs: Vec<(String, Value)> = self
            .filter_json
            .as_ref()
            .map(|json| {
                let obj: serde_json::Map<String, Value> =
                    serde_json::from_str(json).map_err(napi_error)?;
                Ok::<_, Error>(obj.into_iter().collect())
            })
            .transpose()?
            .unwrap_or_default();

        let sort_by = self.sort_field.as_ref().map(|field| {
            let direction = match self.sort_direction.as_deref() {
                Some("desc") => thingd::SortDirection::Desc,
                _ => thingd::SortDirection::Asc,
            };
            thingd::SortBy {
                field: field.clone(),
                direction,
            }
        });

        let options = ListObjectsOptions {
            filter: filter_pairs,
            sort_by,
            limit: self
                .limit
                .map(|v| nonnegative_u64(v, "limit"))
                .transpose()?,
            offset: self
                .offset
                .map(|v| nonnegative_u64(v, "offset"))
                .transpose()?,
        };

        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let objects = store
            .list_objects(collections.as_deref(), &options)
            .map_err(napi_error)?
            .into_iter()
            .map(object_record)
            .collect::<Vec<_>>();

        to_json(&objects)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountObjectsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for CountObjectsTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store.count_objects().map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountObjectsInCollectionTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
    collection: String,
}
#[napi]
impl Task for CountObjectsInCollectionTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store
            .count_objects_in_collection(&self.collection)
            .map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountEventsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for CountEventsTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store.count_events().map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountActiveJobsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for CountActiveJobsTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store.count_active_jobs().map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountDeadJobsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for CountDeadJobsTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store.count_dead_jobs().map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct ListCollectionsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for ListCollectionsTask {
    type Output = String;
    type JsValue = String;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let collections = store.list_collections().map_err(napi_error)?;
        to_json(&collections)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct ListStreamsTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for ListStreamsTask {
    type Output = String;
    type JsValue = String;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let streams = store.list_streams().map_err(napi_error)?;
        to_json(&streams)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
impl NativeThingStore {
    #[napi(js_name = "countObjectsJson")]
    pub fn count_objects_json(&self) -> Result<AsyncTask<CountObjectsTask>> {
        Ok(AsyncTask::new(CountObjectsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "countObjectsInCollectionJson")]
    pub fn count_objects_in_collection_json(
        &self,
        collection: String,
    ) -> Result<AsyncTask<CountObjectsInCollectionTask>> {
        Ok(AsyncTask::new(CountObjectsInCollectionTask {
            store: self.store.clone(),
            collection,
        }))
    }

    #[napi(js_name = "countEventsJson")]
    pub fn count_events_json(&self) -> Result<AsyncTask<CountEventsTask>> {
        Ok(AsyncTask::new(CountEventsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "countActiveJobsJson")]
    pub fn count_active_jobs_json(&self) -> Result<AsyncTask<CountActiveJobsTask>> {
        Ok(AsyncTask::new(CountActiveJobsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "countDeadJobsJson")]
    pub fn count_dead_jobs_json(&self) -> Result<AsyncTask<CountDeadJobsTask>> {
        Ok(AsyncTask::new(CountDeadJobsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "listCollectionsJson")]
    pub fn list_collections_json(&self) -> Result<AsyncTask<ListCollectionsTask>> {
        Ok(AsyncTask::new(ListCollectionsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "listStreamsJson")]
    pub fn list_streams_json(&self) -> Result<AsyncTask<ListStreamsTask>> {
        Ok(AsyncTask::new(ListStreamsTask {
            store: self.store.clone(),
        }))
    }

    #[napi(js_name = "countLinksJson")]
    pub fn count_links_json(&self) -> Result<AsyncTask<CountLinksTask>> {
        Ok(AsyncTask::new(CountLinksTask {
            store: self.store.clone(),
        }))
    }
}

impl NativeThingStore {
    fn lock_store(&self) -> Result<EngineGuard<'_>> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("native memory store lock was poisoned"))?;
        if guard.is_none() {
            return Err(Error::from_reason(
                "cannot access PersistentEngine after close()",
            ));
        }
        Ok(EngineGuard(guard))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeObjectRecord {
    collection: String,
    id: String,
    body: String,
    version: u64,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeEventRecord {
    stream: String,
    event_type: String,
    body: String,
    sequence: u64,
    created_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeQueueJobRecord {
    queue: String,
    id: String,
    body: String,
    status: &'static str,
    attempts: u32,
    max_attempts: u32,
    available_at_ms: i64,
    leased_at_ms: Option<i64>,
    lease_expires_at_ms: Option<i64>,
    lease_id: Option<String>,
    completed_at_ms: Option<i64>,
    dead_at_ms: Option<i64>,
    created_at: String,
    last_error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeQueueJobResult {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    job: Option<NativeQueueJobRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeSearchHit {
    kind: String,
    collection: String,
    id: String,
    text: String,
    score: f64,
    body: String,
    version: Option<u64>,
    created_at: String,
    updated_at: Option<String>,
    event_type: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeLinkRecord {
    id: String,
    from_ref: String,
    link_type: String,
    to_ref: String,
    weight: Option<f64>,
    metadata_json: String,
    created_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AggregateResultRecord {
    total: f64,
    groups: Vec<AggregateGroupRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AggregateGroupRecord {
    key: String,
    value: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TimeSeriesResultRecord {
    buckets: Vec<TimeSeriesBucketRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TimeSeriesBucketRecord {
    label: String,
    value: f64,
}

pub struct CountLinksTask {
    store: Arc<Mutex<Option<PersistentEngine>>>,
}
#[napi]
impl Task for CountLinksTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> Result<Self::Output> {
        let guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("poisoned"))?;
        let store = guard
            .as_ref()
            .ok_or_else(|| Error::from_reason("store is closed"))?;
        let count = store.count_links().map_err(napi_error)?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

impl NativeQueueJobResult {
    fn ok(job: NativeQueueJobRecord) -> Self {
        Self {
            ok: true,
            job: Some(job),
            reason: None,
        }
    }

    fn failed(reason: &'static str) -> Self {
        Self {
            ok: false,
            job: None,
            reason: Some(reason),
        }
    }
}

fn object_record(object: MemoryObject) -> NativeObjectRecord {
    NativeObjectRecord {
        collection: object.key.collection,
        id: object.key.id,
        body: object.body,
        version: object.version,
        created_at: object.created_at,
        updated_at: object.updated_at,
    }
}

fn event_record(event: MemoryEvent) -> NativeEventRecord {
    NativeEventRecord {
        stream: event.stream,
        event_type: event.event_type,
        body: event.body,
        sequence: event.sequence,
        created_at: event.created_at,
    }
}

fn job_record(job: QueueJob) -> NativeQueueJobRecord {
    NativeQueueJobRecord {
        queue: job.queue,
        id: job.id,
        body: job.body,
        status: status_to_str(job.status),
        attempts: job.attempts,
        max_attempts: job.max_attempts,
        available_at_ms: job.available_at_ms,
        leased_at_ms: job.leased_at_ms,
        lease_expires_at_ms: job.lease_expires_at_ms,
        lease_id: job.lease_id,
        completed_at_ms: job.completed_at_ms,
        dead_at_ms: job.dead_at_ms,
        created_at: job.created_at,
        last_error: job.last_error,
    }
}

fn link_record(link: Link) -> NativeLinkRecord {
    NativeLinkRecord {
        id: link.id,
        from_ref: link.from_ref,
        link_type: link.link_type,
        to_ref: link.to_ref,
        weight: link.weight,
        metadata_json: link.metadata_json,
        created_at: link.created_at,
    }
}

fn current_job_status(
    store: &PersistentEngine,
    queue: &str,
    id: &str,
) -> Result<Option<QueueJobStatus>> {
    Ok(store
        .list_jobs(queue)
        .map_err(napi_error)?
        .into_iter()
        .find(|job| job.id == id)
        .map(|job| job.status))
}

fn status_to_str(status: QueueJobStatus) -> &'static str {
    match status {
        QueueJobStatus::Ready => "ready",
        QueueJobStatus::Leased => "leased",
        QueueJobStatus::Completed => "completed",
        QueueJobStatus::Dead => "dead",
    }
}

fn event_type_from_body(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "event".to_string())
}

fn extract_idempotency_key(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("idempotencyKey")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .filter(|key| !key.is_empty())
}

fn parse_optional_string_array(value: Option<String>) -> Result<Option<Vec<String>>> {
    value
        .map(|json| serde_json::from_str::<Vec<String>>(&json).map_err(napi_error))
        .transpose()
}

fn parse_filter_json(filter_json: Option<String>) -> Result<Vec<(String, Value)>> {
    filter_json
        .map(|json| {
            let obj: serde_json::Map<String, Value> =
                serde_json::from_str(&json).map_err(napi_error)?;
            Ok::<_, Error>(obj.into_iter().collect())
        })
        .transpose()
        .map(|opt| opt.unwrap_or_default())
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(napi_error)
}

fn non_negative_u64(value: i64) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| Error::from_reason(format!("expected non-negative integer, got {value}")))
}

fn napi_error(error: impl std::fmt::Display) -> Error {
    Error::from_reason(error.to_string())
}
