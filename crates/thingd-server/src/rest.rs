// Blocking handlers intentionally keep guards through bounded storage work.
#![allow(clippy::significant_drop_tightening)]
// Handler matches make success/error response shapes and audit effects explicit.
#![allow(clippy::option_if_let_else, clippy::items_after_statements)]

use crate::sql_policy::connector_public_ip;
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use thingd::{
    AggregateFunction, AggregateOptions, ColumnType, Connector, ConnectorAuth, ConnectorConfig,
    ExcelConnector, FileConnector, GoogleSheetsConnector, Link, LinkDirection, LinkQueryOptions,
    ListEventsOptions, ListEventsPageOptions, ListObjectsOptions, MemoryEvent, MemoryObject,
    MigrationRecord, MysqlConnector, PostgresConnector, QueueClaimOptions, QueueJob,
    QueueNackOptions, ReplicationChange, ReplicationConfig, ReplicationRole, ReplicationService,
    ReplicationSnapshot, RetentionOptions, SearchOptions, SortBy, SortDirection,
    SqlConnectionSecurity, SslMode, StoredSchema, SyncStrategy, ThingStore, ThingdError,
    TimeBucket, TimeSeriesOptions, VectorSearchOptions,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::error::AppError;
use crate::server::AppState;

const REPLICATION_STREAM: &str = "__thingd:system:replication";
const MAX_BATCH_ITEMS: usize = 1_000;
const MAX_BLOCKING_WORKERS: usize = 8;
const SNAPSHOT_PAGE_SIZE: u64 = 250;
const SNAPSHOT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONNECTOR_RETURN_OBJECTS: usize = 1_000;
const BACKUP_TOKEN_HEADER: &str = "x-thingd-backup-token";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetentionRequest {
    before_unix_ms: i64,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    compact: bool,
    #[serde(default)]
    include_replication: bool,
    #[serde(default)]
    confirm: bool,
}

fn query_u64(params: &Value, key: &str) -> Option<u64> {
    params.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

static BLOCKING_GATE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static BLOCKING_ACTIVE: AtomicU64 = AtomicU64::new(0);
static BLOCKING_REJECTED: AtomicU64 = AtomicU64::new(0);

pub fn blocking_permit() -> Result<OwnedSemaphorePermit, AppError> {
    BLOCKING_GATE
        .get_or_init(|| Arc::new(Semaphore::new(MAX_BLOCKING_WORKERS)))
        .clone()
        .try_acquire_owned()
        .inspect(|_| {
            BLOCKING_ACTIVE.fetch_add(1, Ordering::Relaxed);
        })
        .map_err(|_| {
            BLOCKING_REJECTED.fetch_add(1, Ordering::Relaxed);
            AppError::overloaded(format!(
                "blocking worker limit reached ({MAX_BLOCKING_WORKERS}); retry shortly"
            ))
        })
}

pub fn finish_blocking() {
    BLOCKING_ACTIVE.fetch_sub(1, Ordering::Relaxed);
}

fn replication_collection_allowed(state: &AppState, collection: &str) -> bool {
    !collection.starts_with("__thingd")
        && (state.sync_config.collections.is_empty()
            || state
                .sync_config
                .collections
                .iter()
                .any(|allowed| allowed == collection))
}

fn ensure_source_writable(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    if state.sync_config.role == crate::config::SyncRole::Replica {
        return Err(AppError::bad_request(
            "This Thingd instance is configured as a replication target",
        ));
    }
    ensure_storage_writable(state, headers)
}

fn ensure_storage_writable(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    let tenant_id = crate::auth::extract_tenant_id(headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    let status = state.pool.ensure_storage_recovery(&db_path);
    if status.state != "idle" {
        return Err(AppError::overloaded(format!(
            "storage maintenance is active (state: {}); writes are temporarily paused",
            status.state,
        )));
    }
    Ok(())
}

fn ensure_replication_target_allowed(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), AppError> {
    if state.sync_config.provider == "thingd.cloud" && !state.sync_config.allow_cloud_target {
        return Err(AppError::conflict(
            "Cloud targets are protected by default; explicitly enable this target before applying replication changes",
        ));
    }
    for (header_name, expected, label) in [
        (
            "x-thingd-project-id",
            state.sync_config.project_id.as_str(),
            "project",
        ),
        (
            "x-thingd-instance-slug",
            state.sync_config.instance_slug.as_str(),
            "instance",
        ),
    ] {
        if !expected.is_empty()
            && headers
                .get(header_name)
                .and_then(|value| value.to_str().ok())
                != Some(expected)
        {
            return Err(AppError::conflict(format!(
                "Replication target {label} identity does not match configured instance"
            )));
        }
    }
    Ok(())
}

fn append_replication_change(
    engine: &mut dyn ThingStore,
    source_id: &str,
    operation: &str,
    collection: Option<&str>,
    id: Option<&str>,
    payload: Option<Value>,
) -> Result<(), AppError> {
    let change = json!({
        "sourceId": source_id,
        "operation": operation,
        "collection": collection,
        "id": id,
        "payload": payload,
    });
    ReplicationService::new(engine, ReplicationConfig::source(source_id.to_string()))
        .record_change(&change)
        .map_err(|e| AppError::internal(format!("Failed to append replication change: {e}")))
}

fn get_engine<'a>(
    state: &'a AppState,
    headers: &'a HeaderMap,
) -> Result<crate::engine::SharedEngine, AppError> {
    let tenant_id = crate::auth::extract_tenant_id(headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    Ok(state.pool.get_reader(&db_path))
}

#[allow(clippy::unnecessary_wraps)] // Keeps successful handlers aligned with fallible response helpers.
fn ok<T: serde::Serialize>(data: T) -> Result<Json<Value>, AppError> {
    Ok(Json(json!({ "data": data })))
}

pub(crate) async fn atomic_write(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<thingd::AtomicWriteRequest>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let config = thingd::ReplicationConfig {
        source_id: state.sync_config.source_id.clone(),
        role: thingd::ReplicationRole::Source,
        collections: state.sync_config.collections.clone(),
    };
    let engine = get_engine(&state, &headers)?;
    let mut guard = engine.lock();
    let result = guard
        .execute_atomic_write_with_replication(request, Some(&config))
        .map_err(AppError::from)?;
    let tenant_id = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    for event in &result.events {
        state.pool.notify_events(&db_path, &event.stream);
    }
    ok(result)
}

// ─── Health ─────────────────────────────────────────────────────

pub(crate) async fn health() -> Json<Value> {
    Json(json!({ "data": { "status": "ok" } }))
}

pub(crate) async fn ready(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Ok(engine) = get_engine(&state, &headers) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "data": { "status": "not_ready" }
            })),
        )
            .into_response();
    };
    let guard = engine.lock();
    let search = guard.search_rebuild_status();
    let maintenance = guard.storage_maintenance_status();
    drop(guard);
    if maintenance.state != "idle" {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "data": {
                    "status": "not_ready",
                    "maintenance": maintenance,
                    "degradedSearch": true,
                    "search": search,
                }
            })),
        )
            .into_response();
    }
    Json(json!({
        "data": {
            "status": "ready",
            "degradedSearch": search.is_some(),
            "search": search,
            "maintenance": maintenance,
        }
    }))
    .into_response()
}

pub(crate) async fn diagnostics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let permit = blocking_permit()?;
    let diagnostics = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let g = e.lock();
        let result = g
            .storage_diagnostics()
            .map(|diagnostics| {
                (
                    diagnostics,
                    g.search_rebuild_status(),
                    g.storage_maintenance_status(),
                    g.shadow_status(),
                )
            })
            .map_err(|error| AppError::internal(error.to_string()));
        finish_blocking();
        result
    })
    .await
    .map_err(|error| AppError::internal(format!("diagnostics worker failed: {error}")))??;
    ok(json!({
        "storage": diagnostics.0,
        "search": diagnostics.1,
        "maintenance": diagnostics.2,
        "shadow": diagnostics.3,
        "blockingWorkers": {
            "active": BLOCKING_ACTIVE.load(Ordering::Relaxed),
            "rejected": BLOCKING_REJECTED.load(Ordering::Relaxed),
            "capacity": MAX_BLOCKING_WORKERS,
        }
    }))
}

pub(crate) async fn retention(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: Result<Json<RetentionRequest>, JsonRejection>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let Json(request) = request.map_err(|error| {
        AppError::bad_request(format!("invalid retention options: {}", error.body_text()))
    })?;
    if request.dry_run != Some(true) && (request.dry_run != Some(false) || !request.confirm) {
        return Err(AppError::bad_request(
            "retention deletion requires dryRun=false and confirm=true; use dryRun=true to preview",
        ));
    }
    let options = RetentionOptions {
        before_unix_ms: request.before_unix_ms,
        dry_run: request.dry_run.unwrap_or_default(),
        compact: request.compact,
        include_replication: request.include_replication,
    };
    let e = get_engine(&state, &headers)?;
    let permit = blocking_permit()?;
    let report = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut g = e.lock();
        let result = g
            .retain(options)
            .map_err(|error| AppError::internal(error.to_string()));
        finish_blocking();
        result
    })
    .await
    .map_err(|error| AppError::internal(format!("retention worker failed: {error}")))??;
    ok(report)
}

pub(crate) async fn clear_default_db(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let presented = headers
        .get("x-thingd-admin-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if state.admin_token.is_empty() || !crate::auth::constant_time_eq(presented, &state.admin_token)
    {
        return Err(AppError::forbidden(
            "An administrative credential is required",
        ));
    }
    if state.tenant_config.mode == crate::config::TenantMode::MultiTenant {
        return Err(AppError::forbidden(
            "Clearing the default database is not permitted in multi-tenant mode",
        ));
    }
    ensure_source_writable(&state, &headers)?;
    state
        .pool
        .clear_default_engine()
        .map_err(|e| AppError::internal(format!("Failed to clear default database: {e}")))?;
    Ok(Json(
        json!({ "ok": true, "message": "Default database cleared" }),
    ))
}

pub(crate) async fn metrics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let e = match get_engine(&state, &headers) {
        Ok(engine) => engine,
        Err(e) => return e.into_response(),
    };
    let g = e.lock();
    let counts = (|| {
        Ok::<_, AppError>((
            g.count_objects()
                .map_err(|error| AppError::internal(error.to_string()))?,
            g.count_events()
                .map_err(|error| AppError::internal(error.to_string()))?,
            g.count_links()
                .map_err(|error| AppError::internal(error.to_string()))?,
            g.list_queues()
                .map_err(|error| AppError::internal(error.to_string()))?
                .len() as u64,
            g.count_active_jobs()
                .map_err(|error| AppError::internal(error.to_string()))?,
            g.count_dead_jobs()
                .map_err(|error| AppError::internal(error.to_string()))?,
        ))
    })();
    let (objects, events, links, queue_count, active_jobs, dead_jobs) = match counts {
        Ok(counts) => counts,
        Err(error) => return error.into_response(),
    };

    let body = format!(
        "# HELP thingd_objects_total Total number of objects.\n\
         # TYPE thingd_objects_total gauge\n\
         thingd_objects_total {objects}\n\
         # HELP thingd_events_total Total number of events.\n\
         # TYPE thingd_events_total gauge\n\
         thingd_events_total {events}\n\
         # HELP thingd_links_total Total number of links.\n\
         # TYPE thingd_links_total gauge\n\
         thingd_links_total {links}\n\
         # HELP thingd_queues_total Total number of queues.\n\
         # TYPE thingd_queues_total gauge\n\
         thingd_queues_total {queue_count}\n\
         # HELP thingd_active_jobs_total Total active queue jobs.\n\
         # TYPE thingd_active_jobs_total gauge\n\
         thingd_active_jobs_total {active_jobs}\n\
         # HELP thingd_dead_jobs_total Total dead-letter queue jobs.\n\
         # TYPE thingd_dead_jobs_total gauge\n\
         thingd_dead_jobs_total {dead_jobs}\n\
         # HELP thingd_blocking_workers_active Active bounded blocking workers.\n\
         # TYPE thingd_blocking_workers_active gauge\n\
         thingd_blocking_workers_active {blocking_active}\n\
         # HELP thingd_blocking_workers_rejected_total Requests rejected because blocking workers were saturated.\n\
         # TYPE thingd_blocking_workers_rejected_total counter\n\
         thingd_blocking_workers_rejected_total {blocking_rejected}\n",
        objects = objects,
        events = events,
        links = links,
        queue_count = queue_count,
        active_jobs = active_jobs,
        dead_jobs = dead_jobs,
        blocking_active = BLOCKING_ACTIVE.load(Ordering::Relaxed),
        blocking_rejected = BLOCKING_REJECTED.load(Ordering::Relaxed),
    );

    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

// ─── Counts ─────────────────────────────────────────────────────

pub(crate) async fn count_objects(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(json!({ "count": g.count_objects().map_err(|e| AppError::internal(e.to_string()))? }))
}

pub(crate) async fn count_objects_in_collection(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(collection): Path<String>,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(
        json!({ "count": g.count_objects_in_collection(&collection).map_err(|e| AppError::internal(e.to_string()))? }),
    )
}

pub(crate) async fn count_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(json!({ "count": g.count_events().map_err(|e| AppError::internal(e.to_string()))? }))
}

pub(crate) async fn count_links(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(json!({ "count": g.count_links().map_err(|e| AppError::internal(e.to_string()))? }))
}

// ─── Listings ───────────────────────────────────────────────────

pub(crate) async fn list_collections(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_collections()
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn list_streams(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_streams()
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn list_queues(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_queues()
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn list_indexes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_indexes()
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn create_index(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let collection = body["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("collection is required"))?;
    let field = body["field"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("field is required"))?;
    let unique = body["unique"].as_bool().unwrap_or(false);
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    g.create_index_definition(thingd::IndexDefinition {
        collection: collection.to_string(),
        field: field.to_string(),
        unique,
    })
    .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    ok(json!({ "created": true }))
}

pub(crate) async fn delete_index(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let collection = body["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("collection is required"))?;
    let field = body["field"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("field is required"))?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let deleted = g
        .delete_index(collection, field)
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    ok(json!({ "deleted": deleted }))
}

// ─── Objects ────────────────────────────────────────────────────

pub(crate) async fn list_objects(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    let collection = params["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing collection"))?
        .to_string();
    let mut filter = Vec::new();
    if let Some(obj) = params.as_object() {
        for (k, v) in obj {
            if let Some(fk) = k.strip_prefix("filter.") {
                filter.push((fk.to_string(), v.clone()));
            }
        }
    }
    let sort_by = params
        .get("sortBy")
        .and_then(|v| v.as_str())
        .map(|f| SortBy {
            field: f.to_string(),
            direction: if params.get("sortDir").and_then(|v| v.as_str()) == Some("desc") {
                SortDirection::Desc
            } else {
                SortDirection::Asc
            },
        });
    let opts = ListObjectsOptions {
        filter,
        sort_by,
        limit: query_u64(&params, "limit"),
        offset: query_u64(&params, "offset"),
    };

    let e = get_engine(&state, &headers)?;
    let permit = blocking_permit()?;
    let objects = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let g = e.lock();
        let collections = vec![collection];
        let result = g
            .list_objects(Some(&collections), &opts)
            .map_err(|error| AppError::internal(error.to_string()));
        finish_blocking();
        result
    })
    .await
    .map_err(|error| AppError::internal(format!("list operation failed: {error}")))??;
    let items: Vec<Value> = objects.iter().map(|obj| {
        let body: Value = serde_json::from_str(&obj.body).unwrap_or(Value::Null);
        json!({ "id": obj.key.id, "collection": obj.key.collection, "body": body, "version": obj.version, "createdAt": obj.created_at, "updatedAt": obj.updated_at })
    }).collect();
    ok(items)
}

pub(crate) async fn put_object(
    State(state): State<Arc<AppState>>,
    Path((collection, id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let mut obj = MemoryObject::new(collection.clone(), id.clone(), body.to_string());
    if let Some(vector) = body.get("vector").and_then(|v| v.as_array()) {
        let vec: Vec<f32> = vector
            .iter()
            .filter_map(|v| v.as_f64().map(|f| f as f32))
            .collect();
        if !vec.is_empty() {
            obj = obj.with_vector(vec);
        }
    }
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let expected_version = match headers.get("if-match") {
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| AppError::bad_request("If-Match must be a non-negative version"))?
                .parse::<u64>()
                .map_err(|_| AppError::bad_request("If-Match must be a non-negative version"))?,
        ),
        None => None,
    };
    let r = if let Some(version) = expected_version {
        let opts = thingd::PutObjectOptions {
            expected_version: Some(version),
            ..Default::default()
        };
        g.put_object_with_options(obj, opts)
    } else {
        g.put_object(obj)
    }
    .map_err(AppError::from)?;
    if replication_collection_allowed(&state, &collection) {
        append_replication_change(
            &mut **g,
            &state.sync_config.source_id,
            "object.upsert",
            Some(&collection),
            Some(&id),
            Some(json!({
                "id": r.key.id,
                "collection": r.key.collection,
                "body": serde_json::from_str::<Value>(&r.body).unwrap_or(Value::Null),
                "version": r.version,
                "createdAt": r.created_at,
                "updatedAt": r.updated_at,
            })),
        )?;
        drop(g);
    }
    ok(
        json!({ "id": r.key.id, "collection": r.key.collection, "version": r.version, "createdAt": r.created_at, "updatedAt": r.updated_at }),
    )
}

pub(crate) async fn get_object(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((collection, id)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    match g
        .get_object(&collection, &id)
        .map_err(|e| AppError::internal(e.to_string()))?
    {
        Some(obj) => {
            let body: Value = serde_json::from_str(&obj.body).unwrap_or(Value::Null);
            ok(
                json!({ "id": obj.key.id, "collection": obj.key.collection, "body": body, "version": obj.version, "createdAt": obj.created_at, "updatedAt": obj.updated_at }),
            )
        },
        None => Err(AppError::not_found("Object not found")),
    }
}

pub(crate) async fn delete_object(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((collection, id)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let deleted = g
        .delete_object(&collection, &id)
        .map_err(|e| AppError::internal(e.to_string()))?;
    if deleted && replication_collection_allowed(&state, &collection) {
        append_replication_change(
            &mut **g,
            &state.sync_config.source_id,
            "object.delete",
            Some(&collection),
            Some(&id),
            None,
        )?;
        drop(g);
    }
    ok(json!({ "deleted": deleted }))
}

pub(crate) async fn put_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let collection = params["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing collection"))?;
    let items = body.as_array().cloned().unwrap_or_default();
    if items.len() > MAX_BATCH_ITEMS {
        return Err(AppError::bad_request(format!(
            "object batch contains {} items; maximum is {MAX_BATCH_ITEMS}",
            items.len()
        )));
    }
    let body_only = params
        .get("bodyOnly")
        .and_then(|value| {
            value
                .as_bool()
                .or_else(|| value.as_str().map(|v| v == "true"))
        })
        .unwrap_or(false);
    let objects: Vec<MemoryObject> = items
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let stored_body = if body_only {
                let mut value = v.clone();
                if let Some(object) = value.as_object_mut() {
                    object.remove("id");
                }
                value.to_string()
            } else {
                v.to_string()
            };
            MemoryObject::new(
                collection.to_string(),
                v["id"]
                    .as_str()
                    .map_or_else(|| format!("b{i}"), str::to_owned),
                stored_body,
            )
        })
        .collect();
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let stored = g
        .put_objects_batch(objects)
        .map_err(|e| AppError::internal(e.to_string()))?;
    if replication_collection_allowed(&state, collection) {
        for object in &stored {
            append_replication_change(
                &mut **g,
                &state.sync_config.source_id,
                "object.upsert",
                Some(collection),
                Some(&object.key.id),
                Some(json!({
                    "id": object.key.id,
                    "collection": object.key.collection,
                    "body": serde_json::from_str::<Value>(&object.body).unwrap_or(Value::Null),
                    "version": object.version,
                    "createdAt": object.created_at,
                    "updatedAt": object.updated_at,
                })),
            )?;
        }
    }
    drop(g);
    ok(stored)
}

pub(crate) async fn get_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let collection = params["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing collection"))?;
    let ids: Vec<String> = body
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .or_else(|| {
            body["ids"].as_array().map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default();
    if ids.len() > MAX_BATCH_ITEMS {
        return Err(AppError::bad_request(format!(
            "object batch contains {} ids; maximum is {MAX_BATCH_ITEMS}",
            ids.len()
        )));
    }
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    let results = g
        .get_objects_batch(collection, &ids)
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    let items: Vec<Value> = results
        .into_iter()
        .map(|opt| {
            opt.map_or(Value::Null, |obj| {
                let body_val: Value = serde_json::from_str(&obj.body).unwrap_or(Value::Null);
                json!({
                    "id": obj.key.id,
                    "collection": obj.key.collection,
                    "body": body_val,
                    "version": obj.version,
                    "createdAt": obj.created_at,
                    "updatedAt": obj.updated_at,
                })
            })
        })
        .collect();
    ok(items)
}

pub(crate) async fn delete_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let collection = params["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing collection"))?;
    let ids: Vec<String> = body
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .or_else(|| {
            body["ids"].as_array().map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default();
    if ids.len() > MAX_BATCH_ITEMS {
        return Err(AppError::bad_request(format!(
            "object batch contains {} ids; maximum is {MAX_BATCH_ITEMS}",
            ids.len()
        )));
    }
    let keys: Vec<(String, String)> = ids
        .into_iter()
        .map(|id| (collection.to_string(), id))
        .collect();
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let deleted = g
        .delete_objects_batch(&keys)
        .map_err(|e| AppError::internal(e.to_string()))?;
    if replication_collection_allowed(&state, collection) {
        for (collection, id) in &keys {
            append_replication_change(
                &mut **g,
                &state.sync_config.source_id,
                "object.delete",
                Some(collection),
                Some(id),
                None,
            )?;
        }
    }
    drop(g);
    ok(json!({ "deleted": deleted }))
}

// ─── Events ─────────────────────────────────────────────────────

pub(crate) async fn append_event(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(stream): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let et = body["type"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'type'"))?;

    // Prevent direct writes to the protected audit stream
    if stream == "__thingd:mcp:audit" {
        return Err(AppError::bad_request(
            "Stream '__thingd:mcp:audit' is protected and cannot be written to directly",
        ));
    }

    let mut event = MemoryEvent::new(&stream, et, body.to_string());
    if let Some(idempotency_key) = body.get("idempotencyKey").and_then(Value::as_str) {
        event.idempotency_key = idempotency_key.to_string();
    }
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let r = g
        .append_event(event)
        .map_err(|e| AppError::internal(e.to_string()))?;
    let tenant_id = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    state.pool.notify_events(&db_path, &stream);
    if stream != REPLICATION_STREAM && !stream.starts_with("__thingd") {
        append_replication_change(
            &mut **g,
            &state.sync_config.source_id,
            "event.append",
            None,
            None,
            Some(json!({
                "stream": r.stream,
                "type": r.event_type,
                "body": serde_json::from_str::<Value>(&r.body).unwrap_or(Value::Null),
                "idempotencyKey": r.idempotency_key,
            })),
        )?;
        drop(g);
    }
    ok(
        json!({ "id": r.sequence.to_string(), "stream": r.stream, "type": r.event_type, "sequence": r.sequence, "createdAt": r.created_at }),
    )
}

fn change_cursor_id(cursor: &thingd::ChangeCursor) -> String {
    format!("{}:{}", cursor.generation, cursor.position)
}

fn change_feed_error(error: ThingdError) -> AppError {
    match error {
        ThingdError::Conflict(message) if message == "change capture is disabled" => {
            AppError::bad_request(message)
        },
        other => AppError::from(other),
    }
}

// Keep individual SSE frames below the clients' frame limit, including when a
// single object or atomic transaction is large. The client reassembles the
// JSON before exposing the original frame to its caller.
async fn send_change_data(
    tx: &mpsc::Sender<Result<Bytes, std::convert::Infallible>>,
    kind: &str,
    id: Option<&str>,
    value: &Value,
) -> bool {
    const PART_BYTES: usize = 1024 * 1024;
    let data = value.to_string();
    let make_frame = |kind: &str, id: Option<&str>, data: &str| {
        let id = id.map_or_else(String::new, |id| format!("id: {id}\n"));
        Bytes::from(format!("{id}event: {kind}\ndata: {data}\n\n"))
    };
    if data.len() <= PART_BYTES {
        return tx.send(Ok(make_frame(kind, id, &data))).await.is_ok();
    }
    let mut remaining = data.as_str();
    while !remaining.is_empty() {
        let mut end = remaining.len().min(PART_BYTES);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        let (part, rest) = remaining.split_at(end);
        let last = rest.is_empty();
        let fragment = json!({ "kind": kind, "part": part, "last": last }).to_string();
        if tx
            .send(Ok(make_frame(
                "fragment",
                if last { id } else { None },
                &fragment,
            )))
            .await
            .is_err()
        {
            return false;
        }
        remaining = rest;
    }
    true
}

pub(crate) async fn subscribe_changes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Response, AppError> {
    let scope = |name: &str| -> Result<Option<String>, AppError> {
        params
            .get(name)
            .map(|value| {
                value
                    .as_str()
                    .filter(|s| !s.is_empty() && !s.starts_with("__thingd"))
                    .map(str::to_owned)
                    .ok_or_else(|| AppError::bad_request(format!("invalid {name}")))
            })
            .transpose()
    };
    let collection = scope("collection")?;
    let stream = scope("stream")?;
    if collection.is_none() && stream.is_none() {
        return Err(AppError::bad_request("collection or stream is required"));
    }
    let cursor = headers
        .get("last-event-id")
        .map(|value| {
            let text = value
                .to_str()
                .map_err(|_| AppError::bad_request("invalid Last-Event-ID"))?;
            let (generation, position) = text
                .rsplit_once(':')
                .ok_or_else(|| AppError::bad_request("invalid Last-Event-ID"))?;
            let generation = Uuid::parse_str(generation)
                .map_err(|_| AppError::bad_request("invalid change generation"))?
                .to_string();
            let position = position
                .parse()
                .map_err(|_| AppError::bad_request("invalid change position"))?;
            Ok::<_, AppError>(thingd::ChangeCursor {
                generation,
                position,
            })
        })
        .transpose()?;
    let tenant = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant.as_deref());
    let pool = Arc::clone(&state.pool);
    let mut wakeups = pool.subscribe_changes();
    let engine = get_engine(&state, &headers)?;
    let initial_snapshot = cursor.is_none() && collection.is_some();
    let (mut cursor, snapshot) = {
        let guard = engine.lock();
        if let Some(cursor) = cursor {
            guard
                .read_changes(Some(&cursor), 0)
                .map_err(change_feed_error)?;
            (cursor, Vec::new())
        } else if let Some(collection) = &collection {
            let (cursor, objects) = guard
                .change_snapshot(Some(std::slice::from_ref(collection)))
                .map_err(change_feed_error)?;
            (cursor, objects)
        } else {
            (
                guard.read_changes(None, 0).map_err(change_feed_error)?.head,
                Vec::new(),
            )
        }
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(16);
    tokio::spawn(async move {
        let frame = |kind: &str, id: Option<&str>, data: &Value| {
            let id = id.map_or_else(String::new, |id| format!("id: {id}\n"));
            Bytes::from(format!("{id}event: {kind}\ndata: {data}\n\n"))
        };
        if initial_snapshot
            && tx
                .send(Ok(frame("snapshotStart", None, &json!({}))))
                .await
                .is_err()
        {
            return;
        }
        for page in snapshot.chunks(100) {
            if !send_change_data(&tx, "snapshot", None, &json!(page)).await {
                return;
            }
        }
        let id = change_cursor_id(&cursor);
        if tx
            .send(Ok(frame("checkpoint", Some(&id), &json!(cursor))))
            .await
            .is_err()
        {
            return;
        }
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(15));
        heartbeat.tick().await;
        loop {
            let page = { engine.lock().read_changes(Some(&cursor), 100) };
            let Ok(page) = page else {
                let _ = tx
                    .send(Ok(frame(
                        "reset",
                        None,
                        &json!({"reason": "reload required"}),
                    )))
                    .await;
                return;
            };
            let count = page.groups.len();
            for mut group in page.groups {
                cursor = group.cursor.clone();
                group.changes.retain(|change| match change {
                    thingd::StoreChange::ObjectUpsert { object } => {
                        collection.as_ref() == Some(&object.key.collection)
                    },
                    thingd::StoreChange::ObjectDelete { key } => {
                        collection.as_ref() == Some(&key.collection)
                    },
                    thingd::StoreChange::EventAppend { event } => {
                        stream.as_ref() == Some(&event.stream)
                    },
                });
                let id = change_cursor_id(&cursor);
                let sent = if group.changes.is_empty() {
                    tx.send(Ok(frame("checkpoint", Some(&id), &json!(cursor))))
                        .await
                        .is_ok()
                } else {
                    send_change_data(&tx, "changes", Some(&id), &json!(group)).await
                };
                if !sent {
                    return;
                }
            }
            if count == 100 {
                continue;
            }
            tokio::select! {
                () = tx.closed() => return,
                message = wakeups.recv() => match message {
                    Ok(path) if pool.matches_path(&db_path, &path) => {},
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                    Err(_) => return,
                },
                () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                _ = heartbeat.tick() => {
                    if tx.send(Ok(Bytes::from_static(b": keep-alive\n\n"))).await.is_err() { return; }
                },
            }
        }
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache, no-transform"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(ReceiverStream::new(rx)),
    )
        .into_response())
}

pub(crate) async fn subscribe_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Response, AppError> {
    let stream = params
        .get("stream")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::bad_request("stream is required"))?
        .to_owned();
    let mut sequence = if let Some(value) = headers.get("last-event-id") {
        value
            .to_str()
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| AppError::bad_request("invalid Last-Event-ID"))?
    } else if params.get("fromSequence").is_some() {
        query_u64(&params, "fromSequence")
            .ok_or_else(|| AppError::bad_request("invalid fromSequence"))?
    } else {
        0
    };
    let tenant = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant.as_deref());
    let engine = get_engine(&state, &headers)?;
    let mut changes = state.pool.subscribe_events();
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(16);
    tokio::spawn(async move {
        loop {
            let events = {
                let guard = engine.lock();
                guard.list_events(
                    Some(&stream),
                    ListEventsOptions {
                        from_sequence: Some(sequence),
                        limit: Some(100),
                        ..Default::default()
                    },
                )
            };
            let Ok(events) = events else { break };
            let count = events.len();
            for event in events {
                sequence = event.sequence;
                let data = format!(
                    "id: {}\nevent: event\ndata: {}\n\n",
                    sequence,
                    stored_event_json(&event)
                );
                if tx.send(Ok(Bytes::from(data))).await.is_err() {
                    return;
                }
            }
            if count == 100 {
                continue;
            }
            tokio::select! {
                () = tx.closed() => return,
                message = changes.recv() => match message {
                    Ok((path, stream_name)) if path == db_path && stream_name == stream => {},
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                    Err(_) => return,
                },
                () = tokio::time::sleep(std::time::Duration::from_secs(15)) => {
                    if tx.send(Ok(Bytes::from_static(b": keep-alive\n\n"))).await.is_err() { return; }
                }
            }
        }
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache, no-transform"),
        ],
        Body::from_stream(ReceiverStream::new(rx)),
    )
        .into_response())
}

pub(crate) async fn list_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    let stream = params.get("stream").and_then(|v| v.as_str());
    let opts = ListEventsOptions {
        from_sequence: query_u64(&params, "fromSequence"),
        limit: query_u64(&params, "limit"),
        since: params
            .get("since")
            .and_then(|v| v.as_str())
            .map(String::from),
    };
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    let events = g
        .list_events(stream, opts)
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    let items: Vec<Value> = events.iter().map(stored_event_json).collect();
    ok(items)
}

pub(crate) async fn list_events_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    let stream = params
        .get("stream")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("stream is required for event pagination"))?;
    let options = ListEventsPageOptions {
        cursor: params
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::to_string),
        limit: query_u64(&params, "limit"),
        since: params
            .get("since")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let engine = get_engine(&state, &headers)?;
    let guard = engine.lock();
    let page = guard.list_events_page(stream, options)?;
    drop(guard);
    ok(json!({
        "events": page.events.iter().map(stored_event_json).collect::<Vec<_>>(),
        "nextCursor": page.next_cursor,
        "hasMore": page.has_more,
    }))
}

fn stored_event_json(event: &thingd::MemoryEvent) -> Value {
    let mut stored = serde_json::from_str::<Value>(&event.body)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    stored.insert("id".into(), json!(event.sequence.to_string()));
    stored.insert("stream".into(), json!(event.stream));
    stored.insert("type".into(), json!(event.event_type));
    stored.insert("sequence".into(), json!(event.sequence));
    stored.insert("createdAt".into(), json!(event.created_at));
    if !event.idempotency_key.is_empty() {
        stored.insert("idempotencyKey".into(), json!(event.idempotency_key));
    }
    Value::Object(stored)
}

pub(crate) async fn replication_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    let after = query_u64(&params, "after").unwrap_or(0);
    let limit = query_u64(&params, "limit").unwrap_or(500).clamp(1, 1000);
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let config = ReplicationConfig {
        source_id: state.sync_config.source_id.clone(),
        role: ReplicationRole::Source,
        collections: state.sync_config.collections.clone(),
    };
    let page = ReplicationService::new(&mut **g, config)
        .events(after, limit)
        .map_err(|error| match error {
            ThingdError::Conflict(message) => AppError::conflict(message),
            error => AppError::internal(error.to_string()),
        })?;
    drop(g);
    ok(page)
}

pub(crate) async fn replication_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_storage_writable(&state, &headers)?;
    if state.sync_config.role == crate::config::SyncRole::Source {
        return Err(AppError::bad_request(
            "Replication apply requires this instance to be configured as a replica",
        ));
    }
    ensure_replication_target_allowed(&state, &headers)?;
    let changes = body
        .get("changes")
        .cloned()
        .ok_or_else(|| AppError::bad_request("Missing changes array"))?;
    let changes: Vec<ReplicationChange> = serde_json::from_value(changes)
        .map_err(|error| AppError::bad_request(format!("Invalid changes array: {error}")))?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let result = ReplicationService::new(
        &mut **g,
        ReplicationConfig {
            source_id: state.sync_config.source_id.clone(),
            role: ReplicationRole::Replica,
            collections: state.sync_config.collections.clone(),
        },
    )
    .apply(&changes)
    .map_err(|error| match error {
        ThingdError::Conflict(message) => AppError::conflict(message),
        ThingdError::InvalidInput(message) => AppError::bad_request(message),
        error => AppError::internal(error.to_string()),
    })?;
    drop(g);
    ok(json!({
        "applied": result.applied,
        "skipped": result.skipped,
        "conflicts": result.conflicts,
        "lastAppliedCursor": result.last_applied_cursor,
    }))
}

pub(crate) async fn replication_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    let requested_source_id = params
        .get("sourceId")
        .and_then(Value::as_str)
        .unwrap_or(&state.sync_config.source_id)
        .to_string();
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let config = ReplicationConfig {
        source_id: requested_source_id,
        role: match state.sync_config.role {
            crate::config::SyncRole::Source => ReplicationRole::Source,
            crate::config::SyncRole::Replica => ReplicationRole::Replica,
        },
        collections: state.sync_config.collections.clone(),
    };
    let status = ReplicationService::new(&mut **g, config)
        .status()
        .map_err(|error| AppError::internal(error.to_string()))?;
    drop(g);
    ok(json!({
        "sourceId": status.source_id,
        "provider": state.sync_config.provider,
        "projectId": state.sync_config.project_id,
        "instanceSlug": state.sync_config.instance_slug,
        "role": match status.role { ReplicationRole::Source => "source", ReplicationRole::Replica => "replica" },
        "latestCursor": status.latest_cursor,
        "changeCount": status.change_count,
        "lastAppliedCursor": status.last_applied_cursor,
        "quarantinedConflicts": status.quarantined_conflicts,
    }))
}

/// Inspect durable replication conflicts without exposing internal collections
/// through the general object-listing API.
pub(crate) async fn replication_conflicts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let conflicts = ReplicationService::new(
        &mut **g,
        ReplicationConfig::replica(state.sync_config.source_id.clone()),
    )
    .conflicts()
    .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    ok(json!({
        "sourceId": state.sync_config.source_id,
        "conflicts": conflicts,
    }))
}

/// Return a provider-neutral bootstrap snapshot for replicas whose cursor has
/// fallen out of the retained event window.
pub(crate) async fn replication_snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let config = ReplicationConfig {
        source_id: state.sync_config.source_id.clone(),
        role: ReplicationRole::Source,
        collections: state.sync_config.collections.clone(),
    };
    let snapshot = ReplicationService::new(&mut **g, config)
        .snapshot()
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    let objects = snapshot
        .objects
        .into_iter()
        .map(|object| {
            json!({
                "id": object.key.id,
                "collection": object.key.collection,
                "body": serde_json::from_str::<Value>(&object.body).unwrap_or(Value::Null),
                "version": object.version,
                "createdAt": object.created_at,
                "updatedAt": object.updated_at,
            })
        })
        .collect::<Vec<_>>();
    ok(json!({
        "sourceId": snapshot.source_id,
        "cursor": snapshot.cursor,
        "objects": objects,
        "events": snapshot.events,
    }))
}

pub(crate) async fn replication_snapshot_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_storage_writable(&state, &headers)?;
    if state.sync_config.role == crate::config::SyncRole::Source {
        return Err(AppError::bad_request(
            "Snapshot apply requires this instance to be configured as a replica",
        ));
    }
    ensure_replication_target_allowed(&state, &headers)?;
    let source_id = body
        .get("sourceId")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Snapshot is missing sourceId"))?;
    let snapshot = body.get("snapshot").unwrap_or(&body);
    let objects = snapshot
        .get("objects")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("Snapshot is missing objects"))?;
    let cursor = snapshot.get("cursor").and_then(Value::as_u64).unwrap_or(0);
    let events = snapshot
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let replace = body
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let mut snapshot_objects = Vec::with_capacity(objects.len());
    for value in objects {
        let object: MemoryObject = if value.get("key").is_some() {
            serde_json::from_value(value.clone())
                .map_err(|e| AppError::bad_request(format!("Invalid snapshot object: {e}")))?
        } else {
            let collection = value
                .get("collection")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("Snapshot object is missing collection"))?;
            let id = value
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("Snapshot object is missing id"))?;
            let mut object = MemoryObject::new(
                collection,
                id,
                value
                    .get("body")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string(),
            );
            object.version = value.get("version").and_then(Value::as_u64).unwrap_or(0);
            object.created_at = value
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            object.updated_at = value
                .get("updatedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            object
        };
        if !replication_collection_allowed(&state, &object.key.collection) {
            continue;
        }
        snapshot_objects.push(object);
    }
    let mut snapshot_events = Vec::with_capacity(events.len());
    for value in events {
        let event: MemoryEvent = serde_json::from_value(value)
            .map_err(|e| AppError::bad_request(format!("Invalid snapshot event: {e}")))?;
        if event.stream.starts_with("__thingd") {
            continue;
        }
        snapshot_events.push(event);
    }
    let events_applied = snapshot_events.len() as u64;
    let result = ReplicationService::new(
        &mut **g,
        ReplicationConfig {
            source_id: source_id.to_string(),
            role: ReplicationRole::Replica,
            collections: state.sync_config.collections.clone(),
        },
    )
    .apply_snapshot(
        &ReplicationSnapshot {
            source_id: source_id.to_string(),
            cursor,
            objects: snapshot_objects,
            events: snapshot_events,
        },
        replace,
    )
    .map_err(|error| match error {
        ThingdError::Conflict(message) => AppError::conflict(message),
        error => AppError::internal(error.to_string()),
    })?;
    drop(g);
    ok(json!({
        "sourceId": source_id,
        "applied": result.applied,
        "eventsApplied": events_applied,
        "lastAppliedCursor": result.last_applied_cursor,
        "verified": true,
    }))
}

// ─── Logical snapshots ────────────────────────────────────────

/// Create a physical checkpoint for the authenticated tenant in the fixed backup root.
/// The separate backup token keeps ordinary tenant clients from consuming snapshot storage.
pub(crate) async fn physical_snapshot(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    if state.backup_root.is_empty() || state.backup_token.is_empty() {
        return Err(AppError::unavailable(
            "Physical checkpointing is not configured on this runtime",
        ));
    }
    let presented = headers
        .get(BACKUP_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !crate::auth::constant_time_eq(presented, &state.backup_token) {
        return Err(AppError::unauthorized("Invalid backup credential"));
    }
    let run_id = Uuid::parse_str(&run_id)
        .map_err(|_| AppError::bad_request("Snapshot run ID must be a UUID"))?
        .to_string();
    let backup_root = PathBuf::from(&state.backup_root);
    if !backup_root.is_absolute() {
        return Err(AppError::unavailable(
            "Physical checkpoint root must be an absolute path",
        ));
    }

    let tenant_id = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let tenant_name = tenant_id.as_deref().unwrap_or("_default");
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    if !db_path.is_empty() && !std::path::Path::new(&db_path).exists() {
        return Err(AppError::not_found("Tenant storage does not exist"));
    }
    let destination = backup_root
        .join(&run_id)
        .join("instances")
        .join(tenant_name)
        .join("thingd.db");
    let engine = state
        .pool
        .try_get_writer(&db_path)
        .map_err(|error| AppError::internal(format!("Could not open tenant storage: {error}")))?;

    tokio::task::spawn_blocking(move || {
        engine
            .lock()
            .backup_to(&destination)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| AppError::internal(format!("Checkpoint task failed: {error}")))?
    .map_err(AppError::unavailable)?;

    Ok(Json(json!({
        "data": {
            "runId": run_id,
            "tenantId": tenant_name,
            "storageContract": "rocksdb-tantivy-v1",
            "status": "complete",
        }
    })))
}

/// Stream a complete logical snapshot as newline-delimited JSON. Each record
/// is read in bounded pages so exporting a large store does not build one
/// giant JSON value or hold the engine lock while the client is receiving it.
pub(crate) async fn snapshot_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let e = match get_engine(&state, &headers) {
        Ok(engine) => engine,
        Err(error) => return error.into_response(),
    };
    let (sender, receiver) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(16);

    tokio::task::spawn_blocking(move || {
        let send_record = |record: Value| -> Result<(), ()> {
            let mut line = serde_json::to_vec(&record).map_err(|_| ())?;
            line.push(b'\n');
            sender.blocking_send(Ok(Bytes::from(line))).map_err(|_| ())
        };

        let result = (|| -> Result<(), String> {
            send_record(json!({
                "type": "thingd.snapshot",
                "version": "2.1.0",
                "format": "jsonl"
            }))
            .map_err(|()| "snapshot client disconnected".to_string())?;

            let collections = e
                .lock()
                .list_collections()
                .map_err(|error| error.to_string())?;
            for collection in collections {
                let mut offset = 0;
                loop {
                    let page = {
                        let guard = e.lock();
                        guard
                            .list_objects(
                                Some(std::slice::from_ref(&collection)),
                                &ListObjectsOptions {
                                    limit: Some(SNAPSHOT_PAGE_SIZE),
                                    offset: Some(offset),
                                    ..Default::default()
                                },
                            )
                            .map_err(|error| error.to_string())?
                    };
                    let page_len = page.len() as u64;
                    for object in page {
                        send_record(json!({ "type": "object", "object": object }))
                            .map_err(|()| "snapshot client disconnected".to_string())?;
                    }
                    if page_len < SNAPSHOT_PAGE_SIZE {
                        break;
                    }
                    offset += page_len;
                }
            }

            let mut offset = 0usize;
            loop {
                let page = {
                    let guard = e.lock();
                    guard
                        .list_links(offset, SNAPSHOT_PAGE_SIZE as usize)
                        .map_err(|error| error.to_string())?
                };
                let page_len = page.len();
                for link in page {
                    send_record(json!({ "type": "link", "link": link }))
                        .map_err(|()| "snapshot client disconnected".to_string())?;
                }
                if page_len < SNAPSHOT_PAGE_SIZE as usize {
                    break;
                }
                offset += page_len;
            }

            let mut from_sequence = 0;
            loop {
                let page = {
                    let guard = e.lock();
                    guard
                        .list_events(
                            None,
                            ListEventsOptions {
                                from_sequence: Some(from_sequence),
                                limit: Some(SNAPSHOT_PAGE_SIZE),
                                ..Default::default()
                            },
                        )
                        .map_err(|error| error.to_string())?
                };
                let page_len = page.len() as u64;
                for event in page {
                    from_sequence = event.sequence;
                    send_record(json!({ "type": "event", "event": event }))
                        .map_err(|()| "snapshot client disconnected".to_string())?;
                }
                if page_len < SNAPSHOT_PAGE_SIZE {
                    break;
                }
            }

            let queues = e.lock().list_queues().map_err(|error| error.to_string())?;
            for queue in queues {
                let jobs = {
                    let guard = e.lock();
                    let mut jobs = guard.list_jobs(&queue).map_err(|error| error.to_string())?;
                    jobs.extend(
                        guard
                            .list_dead_jobs(&queue)
                            .map_err(|error| error.to_string())?,
                    );
                    jobs
                };
                for job in jobs {
                    send_record(json!({ "type": "queue", "job": job }))
                        .map_err(|()| "snapshot client disconnected".to_string())?;
                }
            }
            Ok(())
        })();

        if let Err(error) = result {
            let _ = send_record(json!({ "type": "error", "error": error }));
        }
    });

    let stream = ReceiverStream::new(receiver);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Import a logical JSONL snapshot incrementally. Objects and events are
/// idempotent by their stable keys; queue records are written with their full
/// stored state so completed and dead jobs remain terminal after restore.
pub(crate) async fn snapshot_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let e = get_engine(&state, &headers)?;
    let mut chunks = body.into_data_stream();
    let mut buffer = Vec::new();
    let mut header_seen = false;
    let mut records = 0u64;
    let mut total_bytes = 0u64;
    let mut objects = 0u64;
    let mut events = 0u64;
    let mut link_count = 0u64;
    let mut queues = 0u64;

    while let Some(chunk) = chunks.next().await {
        let chunk = chunk
            .map_err(|error| AppError::bad_request(format!("Invalid snapshot body: {error}")))?;
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > state.hardening_config.max_snapshot_import_bytes {
            return Err(AppError::bad_request(
                "Snapshot exceeds configured byte limit",
            ));
        }
        buffer.extend_from_slice(&chunk);
        if buffer.len() > SNAPSHOT_MAX_LINE_BYTES && !buffer.contains(&b'\n') {
            return Err(AppError::bad_request(format!(
                "Snapshot record exceeds {SNAPSHOT_MAX_LINE_BYTES} bytes"
            )));
        }

        while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let record_line = buffer.drain(..=newline).collect::<Vec<_>>();
            let record_line = &record_line[..record_line.len().saturating_sub(1)];
            if record_line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if record_line.len() > SNAPSHOT_MAX_LINE_BYTES {
                return Err(AppError::bad_request(format!(
                    "Snapshot record exceeds {SNAPSHOT_MAX_LINE_BYTES} bytes"
                )));
            }
            let record: Value = serde_json::from_slice(record_line).map_err(|error| {
                AppError::bad_request(format!("Invalid snapshot record {records}: {error}"))
            })?;
            let record_type = record["type"].as_str().unwrap_or_default().to_string();
            if !header_seen {
                if record_type != "thingd.snapshot"
                    || !matches!(record["version"].as_str(), Some("2.0.0" | "2.1.0"))
                {
                    return Err(AppError::bad_request("Unsupported Thingd snapshot header"));
                }
                header_seen = true;
                continue;
            }
            if record_type == "error" {
                return Err(AppError::bad_request(
                    record["error"].as_str().unwrap_or("Source snapshot failed"),
                ));
            }

            if records >= state.hardening_config.max_snapshot_import_records {
                return Err(AppError::bad_request(
                    "Snapshot exceeds configured record limit",
                ));
            }

            let permit = blocking_permit()?;
            let engine = Arc::clone(&e);
            let record_type_for_worker = record_type.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut guard = engine.lock();
                let result: Result<(), String> = match record_type_for_worker.as_str() {
                    "object" => {
                        let object: MemoryObject = serde_json::from_value(record["object"].clone())
                            .map_err(|error| format!("invalid object: {error}"))?;
                        guard
                            .put_object(object)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    "event" => {
                        let event: MemoryEvent = serde_json::from_value(record["event"].clone())
                            .map_err(|error| format!("invalid event: {error}"))?;
                        guard
                            .append_event(event)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    "link" => {
                        let snapshot_link: Link = serde_json::from_value(record["link"].clone())
                            .map_err(|error| format!("invalid link: {error}"))?;
                        guard
                            .import_link(snapshot_link)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    "queue" => {
                        let job: QueueJob = serde_json::from_value(record["job"].clone())
                            .map_err(|error| format!("invalid queue job: {error}"))?;
                        guard
                            .push_job(job)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    other => Err(format!("unsupported snapshot record type '{other}'")),
                };
                finish_blocking();
                result
            })
            .await
            .map_err(|error| {
                AppError::internal(format!("snapshot import worker failed: {error}"))
            })?;
            result.map_err(|error| {
                AppError::bad_request(format!("Snapshot record {records} failed: {error}"))
            })?;
            records += 1;
            match record_type.as_str() {
                "object" => objects += 1,
                "event" => events += 1,
                "link" => link_count += 1,
                "queue" => queues += 1,
                _ => {},
            }
        }
    }

    if !buffer.iter().all(u8::is_ascii_whitespace) {
        return Err(AppError::bad_request(
            "Snapshot ended with an incomplete JSONL record",
        ));
    }
    if !header_seen {
        return Err(AppError::bad_request("Snapshot is missing its header"));
    }
    Ok(Json(
        json!({ "data": { "records": records, "objects": objects, "events": events, "links": link_count, "queues": queues } }),
    ))
}

// ─── Queues ─────────────────────────────────────────────────────

pub(crate) async fn push_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let payload = body.get("payload").cloned().unwrap_or_else(|| body.clone());
    let max_at = body
        .get("maxAttempts")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(3) as u32;
    let idempotency_key = match body.get("idempotencyKey") {
        None => None,
        Some(Value::String(key)) if !key.is_empty() && key.len() <= 256 => Some(key.as_str()),
        Some(_) => {
            return Err(AppError::bad_request(
                "idempotencyKey must contain 1 to 256 UTF-8 bytes",
            ));
        },
    };
    let job_id = idempotency_key.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let mut job = QueueJob::new(&queue, job_id, payload.to_string(), max_at);
    if let Some(delay_ms) = body.get("delayMs").and_then(Value::as_u64) {
        job = job.delay_by_ms(delay_ms);
    }
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    ok(g.push_job(job)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn claim_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let opts = QueueClaimOptions {
        lease_ms: body
            .get("leaseMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(30000),
    };
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    match g
        .claim_job_with_options(&queue, opts)
        .map_err(|e| AppError::internal(e.to_string()))?
    {
        Some(job) => ok(job),
        None => Ok(Json(json!({ "data": null }))),
    }
}

pub(crate) async fn claim_jobs_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .ok_or_else(|| AppError::bad_request("Missing or invalid limit"))?;
    if limit > thingd::MAX_QUEUE_BATCH_ITEMS as u64 {
        return Err(AppError::bad_request(format!(
            "Queue batch limit cannot exceed {}",
            thingd::MAX_QUEUE_BATCH_ITEMS
        )));
    }
    let opts = QueueClaimOptions {
        lease_ms: body
            .get("leaseMs")
            .and_then(Value::as_u64)
            .unwrap_or(30_000),
    };
    let engine = get_engine(&state, &headers)?;
    let mut engine = engine.lock();
    let jobs = engine
        .claim_jobs_with_options(&queue, opts, limit as usize)
        .map_err(|error| match error {
            ThingdError::InvalidInput(message) => AppError::bad_request(message),
            ThingdError::Conflict(message) => AppError::conflict(message),
            error => AppError::internal(error.to_string()),
        })?;
    drop(engine);
    ok(jobs)
}

pub(crate) async fn ack_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let job_id = body["jobId"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing jobId"))?;
    let lease_id = match body.get("leaseId") {
        None => None,
        Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
        Some(_) => return Err(AppError::bad_request("Invalid leaseId")),
    };
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let result = if let Some(lease_id) = lease_id {
        g.ack_job_with_lease(&queue, job_id, lease_id)
    } else {
        g.ack_job(&queue, job_id)
    };
    match result.map_err(|error| match error {
        ThingdError::Conflict(message) => AppError::conflict(message),
        error => AppError::internal(error.to_string()),
    })? {
        Some(job) => ok(job),
        None => Err(AppError::bad_request("Ack failed")),
    }
}

pub(crate) async fn ack_jobs_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let job_ids = body
        .get("jobIds")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("Missing or invalid jobIds"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| AppError::bad_request("jobIds must contain only strings"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if job_ids.len() > thingd::MAX_QUEUE_BATCH_ITEMS {
        return Err(AppError::bad_request(format!(
            "Queue ack batch cannot exceed {} job IDs",
            thingd::MAX_QUEUE_BATCH_ITEMS
        )));
    }
    let engine = get_engine(&state, &headers)?;
    let mut engine = engine.lock();
    let jobs = engine
        .ack_jobs(&queue, &job_ids)
        .map_err(|error| match error {
            ThingdError::InvalidInput(message) => AppError::bad_request(message),
            ThingdError::Conflict(message) => AppError::conflict(message),
            error => AppError::internal(error.to_string()),
        })?;
    drop(engine);
    ok(jobs)
}

pub(crate) async fn nack_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let job_id = body["jobId"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing jobId"))?;
    let lease_id = match body.get("leaseId") {
        None => None,
        Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
        Some(_) => return Err(AppError::bad_request("Invalid leaseId")),
    };
    let opts = QueueNackOptions {
        delay_ms: body
            .get("delayMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        error: body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    let result = if let Some(lease_id) = lease_id {
        g.nack_job_with_lease(&queue, job_id, lease_id, opts)
    } else {
        g.nack_job_with_options(&queue, job_id, opts)
    };
    match result.map_err(|error| match error {
        ThingdError::Conflict(message) => AppError::conflict(message),
        error => AppError::internal(error.to_string()),
    })? {
        Some(job) => ok(job),
        None => Err(AppError::bad_request("Nack failed")),
    }
}

pub(crate) async fn list_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_jobs(&queue)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn list_dead_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(queue): Path<String>,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_dead_jobs(&queue)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

// ─── Links ──────────────────────────────────────────────────────

pub(crate) async fn create_link(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let from_ref = body["fromRef"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing fromRef"))?;
    let link_type = body["linkType"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing linkType"))?;
    let to_ref = body["toRef"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing toRef"))?;
    let mut link = Link::new(from_ref, link_type, to_ref);
    if let Some(w) = body.get("weight").and_then(serde_json::Value::as_f64) {
        link.weight = Some(w);
    }
    if let Some(m) = body.get("metadataJson").and_then(|v| v.as_str()) {
        link.metadata_json = m.to_string();
    }
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    ok(g.create_link(link)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn get_links(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<Value>,
) -> Result<Json<Value>, AppError> {
    if let Some(reference) = params.get("reference").and_then(|v| v.as_str()) {
        let d = params
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("Both");
        let dir = match d {
            "Outgoing" => LinkDirection::Outgoing,
            "Incoming" => LinkDirection::Incoming,
            _ => LinkDirection::Both,
        };
        let opts = LinkQueryOptions {
            link_type: params
                .get("linkType")
                .and_then(|v| v.as_str())
                .map(String::from),
            limit: params
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize),
        };
        let e = get_engine(&state, &headers)?;
        let g = e.lock();
        return ok(g
            .get_neighbors(reference, dir, opts)
            .map_err(|e| AppError::internal(e.to_string()))?);
    }
    Err(AppError::bad_request("Missing 'reference' or 'id'"))
}

pub(crate) async fn get_link_by_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    match g
        .get_link(&id)
        .map_err(|e| AppError::internal(e.to_string()))?
    {
        Some(l) => ok(l),
        None => Err(AppError::not_found("Link not found")),
    }
}

pub(crate) async fn delete_link(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    ok(json!({ "deleted": g.delete_link(&id).map_err(|e| AppError::internal(e.to_string()))? }))
}

// ─── Connectors ─────────────────────────────────────────────────

pub(crate) async fn list_connectors() -> Result<Json<Value>, AppError> {
    let connectors: Vec<Value> = [
        Box::new(FileConnector) as Box<dyn Connector>,
        Box::new(ExcelConnector),
        Box::new(GoogleSheetsConnector),
        Box::new(PostgresConnector::new()),
        Box::new(MysqlConnector::new()),
    ]
    .into_iter()
    .map(|connector| serde_json::to_value(connector.descriptor()))
    .collect::<Result<_, _>>()
    .map_err(|e| AppError::internal(format!("failed to serialize connector descriptor: {e}")))?;
    ok(json!(connectors))
}

fn build_connector_auth(body: &Value) -> Option<ConnectorAuth> {
    let auth = body.get("auth")?;
    Some(ConnectorAuth {
        username: auth["username"].as_str().unwrap_or("").to_string(),
        password: auth["password"].as_str().unwrap_or("").to_string(),
        host: auth["host"].as_str().unwrap_or("").to_string(),
        port: auth["port"].as_u64().unwrap_or(5432) as u16,
        database: auth["database"].as_str().unwrap_or("").to_string(),
        ssl_mode: match auth.get("sslMode").and_then(|v| v.as_str()) {
            Some("disable") => SslMode::Disable,
            Some("require") => SslMode::Require,
            _ => SslMode::Prefer,
        },
    })
}

fn build_connector_config(connector_type: &str, body: &Value) -> ConnectorConfig {
    ConnectorConfig {
        connector_type: connector_type.to_string(),
        source: body
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        collection: body
            .get("collection")
            .and_then(|v| v.as_str())
            .unwrap_or("imported")
            .to_string(),
        sync_strategy: match body.get("syncStrategy").and_then(|v| v.as_str()) {
            Some("incremental") => SyncStrategy::Incremental {
                cursor_column: String::new(),
            },
            _ => SyncStrategy::Full,
        },
        query: body
            .get("query")
            .and_then(|v| v.as_str())
            .map(std::string::ToString::to_string),
        column_mapping: body
            .get("columnMapping")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or(k).to_string()))
                    .collect()
            }),
        auth: build_connector_auth(body),
        batch_size: body
            .get("batchSize")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1000) as usize,
        source_options: body.get("sourceOptions").cloned(),
    }
}

fn url_host_allowed(url: &str, hardening: &crate::config::HardeningConfig) -> Result<(), AppError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| AppError::bad_request("Connector source must be a valid URL"))?;
    if parsed.scheme() != "https" {
        return Err(AppError::bad_request(
            "Remote connector sources must use HTTPS",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request(
            "Connector source URL must not contain credentials",
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::bad_request("Connector source URL has no host"))?;
    if !hardening
        .connector_allowed_hosts
        .iter()
        .any(|allowed| allowed == "*" || allowed == host)
    {
        return Err(AppError::forbidden(
            "Connector source host is not allowlisted",
        ));
    }
    Ok(())
}

async fn prepare_remote_source(
    connector_type: &str,
    mut config: ConnectorConfig,
    hardening: &crate::config::HardeningConfig,
) -> Result<(ConnectorConfig, Option<tempfile::NamedTempFile>), AppError> {
    if matches!(connector_type, "file" | "excel") {
        let root = hardening
            .connector_file_root
            .as_deref()
            .ok_or_else(|| AppError::forbidden("File connectors are disabled"))?;
        let mut source = open_connector_file(root, &config.source)?;
        let suffix = std::path::Path::new(&config.source)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| value.len() <= 10 && value.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map_or_else(String::new, |value| format!(".{value}"));
        let mut staged = tempfile::Builder::new()
            .suffix(&suffix)
            .tempfile()
            .map_err(|_| AppError::internal("Failed to stage connector file"))?;
        let copied = std::io::copy(
            &mut std::io::Read::take(
                &mut source,
                hardening.max_connector_file_bytes.saturating_add(1),
            ),
            &mut staged,
        )
        .map_err(|_| AppError::bad_request("Failed to read connector file"))?;
        if copied > hardening.max_connector_file_bytes {
            return Err(AppError::bad_request(
                "Connector file exceeds the configured size limit",
            ));
        }
        config.source = staged.path().to_string_lossy().into_owned();
        return Ok((config, Some(staged)));
    }
    if connector_type != "google-sheets" {
        return Ok((config, None));
    }
    url_host_allowed(&config.source, hardening)?;
    // The server is shipped in a scratch image. reqwest's platform verifier
    // fails while constructing a client when that image does not expose a
    // native CA store, which used to surface as the opaque "builder error".
    // Load the bundled PEM explicitly so HTTPS connector reads are stable in
    // scratch and still fail with an actionable configuration error when the
    // bundle is missing.
    let ca_bundle = std::env::var_os("SSL_CERT_FILE").map_or_else(
        || PathBuf::from("/etc/ssl/certs/ca-certificates.crt"),
        PathBuf::from,
    );
    let ca_pem = std::fs::read(&ca_bundle).map_err(|e| {
        AppError::internal(format!(
            "HTTPS connector client could not load CA bundle {}: {e}",
            ca_bundle.display()
        ))
    })?;
    let ca_certs = reqwest::Certificate::from_pem_bundle(&ca_pem).map_err(|e| {
        AppError::internal(format!(
            "HTTPS connector client could not parse CA bundle {}: {e}",
            ca_bundle.display()
        ))
    })?;
    let mut source_url = config.source.clone();
    let mut redirects = 0;
    let response = loop {
        let parsed = reqwest::Url::parse(&source_url)
            .map_err(|_| AppError::bad_request("Invalid connector source URL"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| AppError::bad_request("Connector source URL has no host"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| AppError::bad_request("Connector source URL has no port"))?;
        let addresses: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| AppError::bad_request("Connector DNS lookup timed out"))?
        .map_err(|_| AppError::bad_request("Connector DNS lookup failed"))?
        .collect();
        if addresses.is_empty() || addresses.iter().any(|addr| !connector_public_ip(addr.ip())) {
            return Err(AppError::forbidden(
                "Connector source must resolve only to public IP addresses",
            ));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .tls_certs_only(ca_certs.clone())
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|e| {
                AppError::internal(format!("failed to create HTTPS connector client: {e:?}"))
            })?;
        let response =
            client.get(&source_url).send().await.map_err(|e| {
                AppError::bad_request(format!("failed to fetch connector source: {e}"))
            })?;
        if !response.status().is_redirection() {
            break response;
        }
        if redirects >= 5 {
            return Err(AppError::bad_request(
                "connector source followed too many redirects",
            ));
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .ok_or_else(|| AppError::bad_request("connector source redirect has no location"))?
            .to_str()
            .map_err(|_| {
                AppError::bad_request("connector source redirect has an invalid location")
            })?;
        let next_url = response
            .url()
            .join(location)
            .map_err(|_| AppError::bad_request("connector source redirect has an invalid URL"))?;
        url_host_allowed(next_url.as_str(), hardening)?;
        source_url = next_url.to_string();
        redirects += 1;
    };
    if !response.status().is_success() {
        return Err(AppError::bad_request(format!(
            "connector source returned HTTP {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|size| size > hardening.max_connector_file_bytes)
    {
        return Err(AppError::bad_request(
            "Connector source exceeds the configured size limit",
        ));
    }
    let mut bytes = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| AppError::bad_request(format!("failed to read connector source: {e}")))?
    {
        if bytes.len().saturating_add(chunk.len()) as u64 > hardening.max_connector_file_bytes {
            return Err(AppError::bad_request(
                "Connector source exceeds the configured size limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .suffix(".csv")
        .tempfile()
        .map_err(|e| AppError::internal(format!("failed to stage connector source: {e}")))?;
    file.write_all(&bytes)
        .map_err(|e| AppError::internal(format!("failed to stage connector source: {e}")))?;
    config.source = file.path().to_string_lossy().into_owned();
    Ok((config, Some(file)))
}

#[cfg(unix)]
fn open_connector_file(root: &str, source: &str) -> Result<std::fs::File, AppError> {
    use rustix::fs::{Mode, OFlags, open, openat};

    let root = std::fs::canonicalize(root)
        .map_err(|_| AppError::bad_request("Configured connector file root is invalid"))?;
    let path = std::fs::canonicalize(source)
        .map_err(|_| AppError::bad_request("Connector file does not exist"))?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| AppError::forbidden("Connector file is outside the allowed root"))?;
    let mut directory = open(
        &root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| AppError::bad_request("Unable to open connector root"))?;
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return Err(AppError::bad_request("Connector source must be a file"));
    }
    for (index, component) in components.iter().enumerate() {
        let flags = OFlags::RDONLY
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NONBLOCK
            | if index + 1 < components.len() {
                OFlags::DIRECTORY
            } else {
                OFlags::empty()
            };
        // Resolve each component relative to the previously opened directory.
        directory = openat(&directory, component.as_os_str(), flags, Mode::empty())
            .map_err(|_| AppError::forbidden("Unable to safely open connector file"))?;
    }
    let directory = std::fs::File::from(directory);
    if !directory
        .metadata()
        .map_err(|_| AppError::bad_request("Unable to inspect connector file"))?
        .is_file()
    {
        return Err(AppError::bad_request(
            "Connector source must be a regular file",
        ));
    }
    Ok(directory)
}

#[cfg(not(unix))]
fn open_connector_file(_root: &str, _source: &str) -> Result<std::fs::File, AppError> {
    Err(AppError::forbidden(
        "Secure file connectors are unavailable on this platform",
    ))
}

fn cleanup_remote_source(file: Option<tempfile::NamedTempFile>) {
    drop(file);
}

fn connector_row_id(
    connector_type: &str,
    source: &str,
    query: Option<&str>,
    row: &Value,
) -> String {
    let identity = row.get("id").or_else(|| row.get("_row_index")).map_or_else(
        || serde_json::to_string(row).unwrap_or_else(|_| "row".to_string()),
        Value::to_string,
    );
    let seed = format!(
        "thingd:connector:{connector_type}:source:{source}:query:{}:row:{identity}",
        query.unwrap_or_default()
    );
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, seed.as_bytes()).to_string()
}

fn validate_connector_access(
    connector_type: &str,
    config: &ConnectorConfig,
    hardening: &crate::config::HardeningConfig,
) -> Result<(), AppError> {
    match connector_type {
        "file" | "excel" => {
            let root = hardening
                .connector_file_root
                .as_deref()
                .ok_or_else(|| AppError::forbidden("File connectors are disabled"))?;
            let root = std::fs::canonicalize(root)
                .map_err(|_| AppError::bad_request("Configured connector file root is invalid"))?;
            let path = std::fs::canonicalize(&config.source)
                .map_err(|_| AppError::bad_request("Connector file does not exist"))?;
            if !path.starts_with(&root) || !path.is_file() {
                return Err(AppError::forbidden(
                    "Connector file is outside the allowed root",
                ));
            }
            let size = std::fs::metadata(&path)
                .map_err(|_| AppError::bad_request("Unable to inspect connector file"))?
                .len();
            if size > hardening.max_connector_file_bytes {
                return Err(AppError::bad_request(
                    "Connector file exceeds the configured size limit",
                ));
            }
        },
        "google-sheets" => url_host_allowed(&config.source, hardening)?,
        "postgres" | "mysql" => {
            let auth = config
                .auth
                .as_ref()
                .ok_or_else(|| AppError::bad_request("Connector auth is required"))?;
            if auth.host.is_empty()
                || auth.host.chars().any(|c| {
                    c.is_control() || c.is_whitespace() || matches!(c, '@' | '/' | '\\' | '?' | '#')
                })
            {
                return Err(AppError::bad_request("Connector host is invalid"));
            }
            if !hardening
                .connector_allowed_hosts
                .iter()
                .any(|host| host == "*" || host == &auth.host)
            {
                return Err(AppError::forbidden("Connector host is not allowlisted"));
            }
            if auth.ssl_mode != SslMode::Require {
                return Err(AppError::bad_request(
                    "SQL connector sslMode must be 'require'; certificates and hostnames are verified",
                ));
            }
        },
        _ => {},
    }
    Ok(())
}

fn validate_connector_access_for_state(
    connector_type: &str,
    config: &ConnectorConfig,
    state: &AppState,
) -> Result<(), AppError> {
    if state.tenant_config.mode == crate::config::TenantMode::MultiTenant
        && matches!(connector_type, "file" | "excel")
    {
        return Err(AppError::forbidden(
            "File connectors are disabled in multi-tenant mode",
        ));
    }
    validate_connector_access(connector_type, config, &state.hardening_config)
}

fn get_connector(connector_type: &str) -> Result<Box<dyn Connector>, AppError> {
    match connector_type {
        "postgres" | "mysql" => Err(AppError::internal(
            "SQL connector must be prepared with a validated address",
        )),
        "file" => Ok(Box::new(FileConnector)),
        "excel" => Ok(Box::new(ExcelConnector)),
        "google-sheets" => Ok(Box::new(GoogleSheetsConnector)),
        _ => Err(AppError::bad_request(format!(
            "Unknown connector type: {connector_type}"
        ))),
    }
}

async fn prepare_connector(
    connector_type: &str,
    config: &ConnectorConfig,
    hardening: &crate::config::HardeningConfig,
) -> Result<Box<dyn Connector>, AppError> {
    if !matches!(connector_type, "postgres" | "mysql") {
        return get_connector(connector_type);
    }
    let auth = config
        .auth
        .as_ref()
        .ok_or_else(|| AppError::bad_request("Connector auth is required"))?;
    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::net::lookup_host((auth.host.as_str(), auth.port)),
    )
    .await
    .map_err(|_| AppError::bad_request("SQL connector DNS lookup timed out"))?
    .map_err(|_| AppError::bad_request("SQL connector DNS lookup failed"))?;
    let addresses: Vec<_> = resolved.map(|address| address.ip()).collect();
    let address = crate::sql_policy::select_address(&addresses, &hardening.connector_private_cidrs)
        .ok_or_else(|| {
            AppError::forbidden(
                "SQL connector destination is outside the configured address policy",
            )
        })?;
    let mut security = SqlConnectionSecurity::default().with_pinned_address(address);
    if let Some(path) = &hardening.connector_ca_file {
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|_| AppError::internal("SQL connector CA file is unavailable"))?;
        if !metadata.is_file() || metadata.len() > 1_048_576 {
            return Err(AppError::internal("SQL connector CA file is invalid"));
        }
        let pem = tokio::fs::read(path)
            .await
            .map_err(|_| AppError::internal("SQL connector CA file is unavailable"))?;
        if pem.is_empty() || pem.len() > 1_048_576 {
            return Err(AppError::internal("SQL connector CA file is invalid"));
        }
        security = security.with_ca_pem(pem);
    }
    match connector_type {
        "postgres" => Ok(Box::new(PostgresConnector::with_security(security))),
        "mysql" => Ok(Box::new(MysqlConnector::with_security(security))),
        _ => unreachable!(),
    }
}

pub(crate) async fn discover_schema(
    State(state): State<Arc<AppState>>,
    Path(connector_type): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let config = build_connector_config(&connector_type, &body);
    validate_connector_access_for_state(&connector_type, &config, &state)?;
    let connector = prepare_connector(&connector_type, &config, &state.hardening_config).await?;
    let (config, cleanup) =
        prepare_remote_source(&connector_type, config, &state.hardening_config).await?;
    let schema_result = tokio::task::spawn_blocking(move || connector.discover_schema(&config))
        .await
        .map_err(|e| AppError::internal(format!("Connector task failed: {e}")))?;
    cleanup_remote_source(cleanup);
    let schema = schema_result.map_err(|e| AppError::internal(e.to_string()))?;

    let columns: Vec<Value> = schema
        .columns
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "dataType": match c.data_type {
                    ColumnType::Text => "text",
                    ColumnType::Integer => "integer",
                    ColumnType::Float => "float",
                    ColumnType::Boolean => "boolean",
                    ColumnType::Timestamp => "timestamp",
                    ColumnType::Json => "json",
                    ColumnType::Unknown => "unknown",
                },
                "nullable": c.nullable,
                "sampleValues": c.sample_values,
            })
        })
        .collect();

    ok(json!({
        "name": schema.name,
        "columns": columns,
        "estimatedRows": schema.estimated_rows,
    }))
}

pub(crate) async fn list_connector_tables(
    State(state): State<Arc<AppState>>,
    Path(connector_type): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let config = build_connector_config(&connector_type, &body);
    validate_connector_access_for_state(&connector_type, &config, &state)?;
    let connector = prepare_connector(&connector_type, &config, &state.hardening_config).await?;
    let (config, cleanup) =
        prepare_remote_source(&connector_type, config, &state.hardening_config).await?;
    let tables_result = tokio::task::spawn_blocking(move || connector.list_tables(&config))
        .await
        .map_err(|e| AppError::internal(format!("Connector task failed: {e}")))?;
    cleanup_remote_source(cleanup);
    let tables = tables_result.map_err(|e| AppError::internal(e.to_string()))?;

    ok(json!({ "tables": tables }))
}

pub(crate) async fn ping_connector(
    State(state): State<Arc<AppState>>,
    Path(connector_type): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let config = build_connector_config(&connector_type, &body);
    validate_connector_access_for_state(&connector_type, &config, &state)?;
    let connector = prepare_connector(&connector_type, &config, &state.hardening_config).await?;
    let (config, cleanup) =
        prepare_remote_source(&connector_type, config, &state.hardening_config).await?;
    let result = tokio::task::spawn_blocking(move || connector.list_tables(&config))
        .await
        .map_err(|e| AppError::internal(format!("Connector task failed: {e}")))?;
    cleanup_remote_source(cleanup);
    match result {
        Ok(_tables) => ok(json!({ "ok": true, "connector": connector_type })),
        Err(e) => Err(AppError::bad_request(format!("Connection failed: {e}"))),
    }
}

/// Preview a bounded sample from a connector without writing to Thingd.
pub(crate) async fn preview_connector(
    State(state): State<Arc<AppState>>,
    Path(connector_type): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let config = build_connector_config(&connector_type, &body);
    validate_connector_access_for_state(&connector_type, &config, &state)?;
    let connector = prepare_connector(&connector_type, &config, &state.hardening_config).await?;
    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(25)
        .clamp(1, 100) as usize;
    let (config, cleanup) =
        prepare_remote_source(&connector_type, config, &state.hardening_config).await?;
    let task_result = tokio::task::spawn_blocking(move || {
        let stream = connector.pull(&config).map_err(|error| error.to_string())?;
        stream
            .take(limit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    })
    .await;
    cleanup_remote_source(cleanup);
    let result =
        task_result.map_err(|e| AppError::internal(format!("Connector task failed: {e}")))?;
    let rows = result.map_err(AppError::bad_request)?;
    ok(json!({ "rows": rows, "limit": limit }))
}

pub(crate) async fn pull_data(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(connector_type): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let config = build_connector_config(&connector_type, &body);
    validate_connector_access_for_state(&connector_type, &config, &state)?;
    let connector = prepare_connector(&connector_type, &config, &state.hardening_config).await?;
    let source_identity = config.source.clone();
    let query_identity = config.query.clone();
    let (config, cleanup) =
        prepare_remote_source(&connector_type, config, &state.hardening_config).await?;
    let collection = config.collection.clone();
    let batch_size = config.batch_size;
    let return_objects = body
        .get("returnObjects")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let e = match get_engine(&state, &headers) {
        Ok(engine) => engine,
        Err(error) => {
            cleanup_remote_source(cleanup);
            return Err(error);
        },
    };
    let permit = match blocking_permit() {
        Ok(permit) => permit,
        Err(error) => {
            cleanup_remote_source(cleanup);
            return Err(error);
        },
    };
    let response_collection = collection.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let imported_result = (|| -> Result<(u64, Vec<Value>, bool), AppError> {
            let stream = connector
                .pull(&config)
                .map_err(|error| AppError::internal(error.to_string()))?;
            let mut imported = 0u64;
            let mut batch: Vec<MemoryObject> = Vec::new();
            let mut returned_objects: Vec<Value> = Vec::new();
            let mut objects_truncated = false;
            let mut g = e.lock();

            for row in stream {
                let row = row.map_err(|error| AppError::internal(error.to_string()))?;
                let id = row.get("id").and_then(Value::as_str).map_or_else(
                    || {
                        connector_row_id(
                            &connector_type,
                            &source_identity,
                            query_identity.as_deref(),
                            &row,
                        )
                    },
                    str::to_string,
                );
                let body_str = serde_json::to_string(&row)
                    .map_err(|error| AppError::internal(error.to_string()))?;
                let obj = MemoryObject::new(&collection, &id, &body_str);
                if return_objects {
                    if returned_objects.len() < MAX_CONNECTOR_RETURN_OBJECTS {
                        returned_objects
                            .push(json!({ "id": id, "collection": collection, "body": row }));
                    } else {
                        objects_truncated = true;
                    }
                }
                batch.push(obj);

                if batch.len() >= batch_size {
                    let count = batch.len();
                    g.put_objects_batch(std::mem::take(&mut batch))
                        .map_err(|error| AppError::internal(error.to_string()))?;
                    imported += count as u64;
                }
            }

            if !batch.is_empty() {
                let count = batch.len();
                g.put_objects_batch(batch)
                    .map_err(|error| AppError::internal(error.to_string()))?;
                drop(g);
                imported += count as u64;
            }
            Ok((imported, returned_objects, objects_truncated))
        })();
        finish_blocking();
        imported_result
    })
    .await
    .map_err(|error| AppError::internal(format!("Connector task failed: {error}")));
    cleanup_remote_source(cleanup);
    let (imported, returned_objects, objects_truncated) = result??;

    let mut response = json!({ "imported": imported, "collection": response_collection });
    if return_objects {
        response["objects"] = Value::Array(returned_objects);
        response["objectsTruncated"] = json!(objects_truncated);
    }
    ok(response)
}

// ─── Search ─────────────────────────────────────────────────────

pub(crate) async fn search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let query = body["query"].as_str().unwrap_or("").to_string();
    if query.is_empty() {
        return ok(Vec::<Value>::new());
    }
    let opts = SearchOptions {
        collections: body.get("collections").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        }),
        limit: body
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as usize),
        filter: body.get("filter").cloned(),
    };
    let e = get_engine(&state, &headers)?;
    let permit = blocking_permit()?;
    let hits = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let g = e.lock();
        let result = g
            .search(&query, opts)
            .map_err(|error| AppError::internal(error.to_string()));
        finish_blocking();
        result
    })
    .await
    .map_err(|error| AppError::internal(format!("search operation failed: {error}")))??;
    ok(hits)
}
// ─── Vector Search ─────────────────────────────────────────────

pub(crate) async fn vector_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let collection = body["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'collection'"))?;
    let query_vector: Vec<f32> = body["vector"]
        .as_array()
        .ok_or_else(|| AppError::bad_request("Missing or invalid 'vector'"))?
        .iter()
        .map(|v| {
            v.as_f64()
                .map(|f| f as f32)
                .ok_or_else(|| AppError::bad_request("'vector' must contain only numbers"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let opts = VectorSearchOptions {
        top_k: body
            .get("topK")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as usize),
        filter: body.get("filter").cloned(),
    };

    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.vector_search(collection, &query_vector, opts)
        .map_err(AppError::from)?)
}

// ─── NLQ ───────────────────────────────────────────────────────

pub(crate) async fn nlq_query(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    if !state.nlq_config.enabled {
        return Err(AppError::bad_request(
            "NLQ is not enabled. Set nlq.enabled=true or THINGD_NLQ_ENABLED=true.",
        ));
    }

    let tenant_id = crate::auth::extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());

    let question = body["question"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'question'"))?
        .to_string();

    let collection = body
        .get("collection")
        .and_then(|v| v.as_str())
        .map(String::from);

    let result = crate::nlq::execute_nlq(
        &state.pool,
        &db_path,
        &state.nlq_config,
        &question,
        collection.as_deref(),
        &[],
    )
    .await;

    match result {
        Ok(r) => ok(r),
        Err(e) => Err(AppError::bad_request(e)),
    }
}

// ─── Aggregate ──────────────────────────────────────────────────

pub(crate) async fn aggregate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let collection = body["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'collection'"))?;
    let function_str = body["function"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'function'"))?;
    let function = match function_str {
        "sum" => AggregateFunction::Sum,
        "avg" => AggregateFunction::Avg,
        "min" => AggregateFunction::Min,
        "max" => AggregateFunction::Max,
        _ => AggregateFunction::Count,
    };
    let field = body.get("field").and_then(|v| v.as_str()).map(String::from);
    let group_by = body
        .get("groupBy")
        .and_then(|v| v.as_str())
        .map(String::from);
    let filter = body
        .get("filter")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let opts = AggregateOptions {
        function,
        field,
        filter,
        group_by,
    };

    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.aggregate(collection, &opts)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

pub(crate) async fn timeseries(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let collection = body["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'collection'"))?;
    let function_str = body["function"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'function'"))?;
    let function = match function_str {
        "sum" => AggregateFunction::Sum,
        "avg" => AggregateFunction::Avg,
        "min" => AggregateFunction::Min,
        "max" => AggregateFunction::Max,
        _ => AggregateFunction::Count,
    };
    let bucket_str = body["bucket"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("Missing 'bucket'"))?;
    let bucket = match bucket_str {
        "hour" => TimeBucket::Hour,
        "week" => TimeBucket::Week,
        "month" => TimeBucket::Month,
        _ => TimeBucket::Day,
    };
    let field = body.get("field").and_then(|v| v.as_str()).map(String::from);
    let filter = body
        .get("filter")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let from = body.get("from").and_then(|v| v.as_str()).map(String::from);
    let to = body.get("to").and_then(|v| v.as_str()).map(String::from);

    let opts = TimeSeriesOptions {
        function,
        bucket,
        field,
        filter,
        from,
        to,
    };

    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.timeseries(collection, &opts)
        .map_err(|e| AppError::internal(e.to_string()))?)
}

// ─── Schema ────────────────────────────────────────────────────

pub(crate) async fn list_schemas(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    use thingd::SchemaOptions;
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    let schemas = g
        .schema(None, &SchemaOptions::default())
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    ok(schemas)
}

pub(crate) async fn get_schema(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(collection): Path<String>,
) -> Result<Json<Value>, AppError> {
    use thingd::SchemaOptions;
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    let schemas = g
        .schema(Some(&collection), &SchemaOptions::default())
        .map_err(|e| AppError::internal(e.to_string()))?;
    drop(g);
    match schemas.into_iter().next() {
        Some(schema) => ok(schema),
        None => Err(AppError::not_found(format!(
            "Collection '{collection}' not found or has no objects"
        ))),
    }
}

/// Parse and validate a schema source document without changing the engine.
pub(crate) async fn validate_schema(Json(body): Json<Value>) -> Result<Json<Value>, AppError> {
    let source = body
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing source"))?;
    if source.trim().is_empty() {
        return Err(AppError::bad_request("Schema source must not be empty"));
    }
    let schema =
        thingd_schema::parse(source).map_err(|error| AppError::bad_request(error.to_string()))?;
    let hash = schema
        .hash()
        .map_err(|error| AppError::internal(error.to_string()))?;
    ok(json!({ "schema": schema, "hash": hash }))
}

/// Return the last applied canonical schema document.
pub(crate) async fn current_schema(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.get_schema_document()
        .map_err(|error| AppError::internal(error.to_string()))?)
}

/// Persist canonical schema metadata after an explicit migration approval.
pub(crate) async fn put_schema_document(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let schema_json = body
        .get("schemaJson")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing schemaJson"))?;
    let hash = body
        .get("hash")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing hash"))?;
    let updated_at = body
        .get("updatedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing updatedAt"))?;
    serde_json::from_str::<Value>(schema_json)
        .map_err(|error| AppError::bad_request(format!("Invalid schemaJson: {error}")))?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    g.put_schema_document(StoredSchema {
        schema_json: schema_json.to_string(),
        hash: hash.to_string(),
        updated_at: updated_at.to_string(),
    })
    .map_err(|error| AppError::internal(error.to_string()))?;
    drop(g);
    ok(json!({ "stored": true, "hash": hash }))
}

/// Return durable migration records in application order.
pub(crate) async fn list_migrations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let e = get_engine(&state, &headers)?;
    let g = e.lock();
    ok(g.list_migrations()
        .map_err(|error| AppError::internal(error.to_string()))?)
}

/// Record an explicitly approved schema migration.
pub(crate) async fn record_migration(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    ensure_source_writable(&state, &headers)?;
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing migration id"))?;
    let hash = body
        .get("hash")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing migration hash"))?;
    let applied_at = body
        .get("appliedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("Missing migration timestamp"))?;
    let e = get_engine(&state, &headers)?;
    let mut g = e.lock();
    g.record_migration(MigrationRecord {
        id: id.to_string(),
        hash: hash.to_string(),
        applied_at: applied_at.to_string(),
    })
    .map_err(|error| AppError::internal(error.to_string()))?;
    drop(g);
    ok(json!({ "recorded": true, "id": id, "hash": hash }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use std::sync::Barrier;
    use thingd::{ObjectStore, PersistentEngine};
    use tower::ServiceExt;

    use crate::config::Config;

    #[test]
    fn connector_public_ip_rejects_private_and_transition_addresses() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.2.1",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "2002:7f00:1::1",
            "2001:db8::1",
        ] {
            assert!(!connector_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "2606:4700:4700::1111"] {
            assert!(connector_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }
    use crate::config::HardeningConfig;
    use crate::engine::EnginePool;

    fn state_for_config(config: &Config) -> Arc<AppState> {
        Arc::new(AppState {
            pool: Arc::new(EnginePool::new(":memory:".to_string())),
            tenant_config: config.tenant.clone(),
            mcp_config: config.mcp.clone(),
            auth_token: config.auth.token.clone(),
            backup_token: config.auth.backup_token.clone(),
            admin_token: config.auth.admin_token.clone(),
            backup_root: config.server.backup_root.clone(),
            tenant_tokens: config.auth.tenant_tokens.clone(),
            auth_verifier: None,
            allow_unauthenticated: config.auth.allow_unauthenticated
                || (config.auth.token.is_empty()
                    && config.tenant.mode == crate::config::TenantMode::Single),
            cluster_config: config.cluster.clone(),
            nlq_config: config.nlq.clone(),
            sync_config: config.sync.clone(),
            hardening_config: config.hardening.clone(),
        })
    }

    fn test_state_and_config() -> (Arc<AppState>, Config) {
        let config = Config::default();
        (state_for_config(&config), config)
    }

    #[cfg(unix)]
    #[test]
    fn connector_open_rejects_links_outside_root() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let inside = root.join("inside.csv");
        let outside = directory.path().join("outside.csv");
        std::fs::write(&inside, "public").unwrap();
        std::fs::write(&outside, "private").unwrap();
        let link = root.join("link.csv");
        symlink(&outside, &link).unwrap();
        assert!(open_connector_file(root.to_str().unwrap(), inside.to_str().unwrap()).is_ok());
        assert!(open_connector_file(root.to_str().unwrap(), link.to_str().unwrap()).is_err());
        assert!(open_connector_file(root.to_str().unwrap(), outside.to_str().unwrap()).is_err());
    }

    #[tokio::test]
    async fn missing_credentials_fail_closed_and_rest_can_be_disabled() {
        let mut config = Config::default();
        let mut state = state_for_config(&config);
        Arc::get_mut(&mut state).unwrap().allow_unauthenticated = false;
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/clear-default-db")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        config.rest.enabled = false;
        config.auth.allow_unauthenticated = true;
        let app = crate::server::build_router(state_for_config(&config), &config);
        for (path, expected) in [
            ("/v1/collections", StatusCode::NOT_FOUND),
            ("/healthz", StatusCode::OK),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn clearing_default_database_requires_an_admin_credential() {
        let mut config = Config::default();
        config.auth.token = "ordinary-token-long-enough".to_string();
        config.auth.admin_token = "admin-token-long-enough".to_string();
        let app = crate::server::build_router(state_for_config(&config), &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/clear-default-db")
                    .header("authorization", "Bearer ordinary-token-long-enough")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn large_change_data_is_fragmented_without_splitting_utf8() {
        let (tx, mut rx) = mpsc::channel(16);
        let value = json!({ "body": "🦀\"\n".repeat(200_000) });
        assert!(send_change_data(&tx, "changes", Some("cursor"), &value).await);
        drop(tx);
        let mut parts = String::new();
        let mut count = 0;
        while let Some(Ok(bytes)) = rx.recv().await {
            let frame = std::str::from_utf8(&bytes).unwrap();
            assert!(frame.contains("event: fragment\n"));
            let data = frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let fragment: Value = serde_json::from_str(data).unwrap();
            parts.push_str(fragment["part"].as_str().unwrap());
            assert_eq!(frame.contains("id: cursor\n"), fragment["last"] == true);
            count += 1;
        }
        assert!(count > 1);
        assert_eq!(serde_json::from_str::<Value>(&parts).unwrap(), value);
    }

    #[tokio::test]
    async fn change_subscription_snapshots_replays_and_filters() {
        let (state, config) = test_state_and_config();
        let engine = state.pool.get_writer(":memory:");
        let start = {
            let mut store = engine.lock();
            store.configure_changes(Some(2)).unwrap();
            store
                .put_object(MemoryObject::new("items", "a", r#"{"value":1}"#))
                .unwrap();
            store.read_changes(None, 0).unwrap().head
        };
        let app = crate::server::build_router(Arc::clone(&state), &config);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/changes/subscribe?collection=items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        async fn frame(body: &mut Body) -> String {
            let data = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap();
            String::from_utf8(data.to_vec()).unwrap()
        }
        assert!(frame(&mut body).await.contains("snapshotStart"));
        assert!(frame(&mut body).await.contains(r#"\"value\":1"#));
        assert!(frame(&mut body).await.contains("checkpoint"));
        {
            let mut store = engine.lock();
            store
                .put_object(MemoryObject::new("other", "hidden", "{}"))
                .unwrap();
            store
                .put_object(MemoryObject::new("items", "a", r#"{"value":2}"#))
                .unwrap();
        }
        state.pool.notify_changes(":memory:");
        assert!(frame(&mut body).await.contains("checkpoint"));
        let change = frame(&mut body).await;
        assert!(change.contains("objectUpsert"));
        assert!(!change.contains("hidden"));
        let replay = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/changes/subscribe?collection=items")
                    .header("last-event-id", change_cursor_id(&start))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let mut replay = replay.into_body();
        assert!(frame(&mut replay).await.contains("checkpoint"));
        assert!(frame(&mut replay).await.contains("checkpoint"));
        assert!(frame(&mut replay).await.contains("objectUpsert"));
        engine
            .lock()
            .put_object(MemoryObject::new("items", "b", "{}"))
            .unwrap();
        let expired = app
            .oneshot(
                Request::builder()
                    .uri("/v1/changes/subscribe?collection=items")
                    .header("last-event-id", change_cursor_id(&start))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(expired.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn change_subscription_is_tenant_scoped() {
        let root = std::env::temp_dir().join(format!("thingd-change-tenants-{}", Uuid::new_v4()));
        let mut config = Config::default();
        config.tenant.mode = crate::config::TenantMode::MultiTenant;
        config.tenant.database_prefix = format!("{}/", root.display());
        config.auth.token.clear();
        for tenant in ["tenant-a", "tenant-b"] {
            config
                .auth
                .tenant_tokens
                .insert(tenant.into(), format!("{tenant}-token-long-enough"));
        }
        let state = state_for_config(&config);
        let mut cursor = None;
        for tenant in ["tenant-a", "tenant-b"] {
            let path = config.tenant.resolve_db_path(Some(tenant));
            let engine = state.pool.get_writer(&path);
            let mut engine = engine.lock();
            engine.configure_changes(Some(10)).unwrap();
            engine
                .put_object(MemoryObject::new("items", tenant, "{}"))
                .unwrap();
            if tenant == "tenant-a" {
                cursor = Some(engine.read_changes(None, 0).unwrap().head);
            }
        }
        let app = crate::server::build_router(Arc::clone(&state), &config);
        let request = |tenant: &str, token: &str| {
            Request::builder()
                .uri("/v1/changes/subscribe?collection=items")
                .header("x-tenant-id", tenant)
                .header("authorization", format!("Bearer {token}"))
        };
        let unauthorized = app
            .clone()
            .oneshot(
                request("tenant-b", "tenant-a-token-long-enough")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let other_cursor = change_cursor_id(&cursor.unwrap());
        let cross_tenant = app
            .oneshot(
                request("tenant-b", "tenant-b-token-long-enough")
                    .header("last-event-id", other_cursor)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_tenant.status(), StatusCode::CONFLICT);
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_if_match_updates_have_one_winner() {
        let (state, _) = test_state_and_config();
        let path = ("workout_sessions".to_string(), "session-1".to_string());
        let _ = put_object(
            State(Arc::clone(&state)),
            Path(path.clone()),
            HeaderMap::new(),
            Json(json!({ "value": 0 })),
        )
        .await
        .expect("initial session should be stored");

        let barrier = Arc::new(Barrier::new(2));
        let write = |state: Arc<AppState>, barrier: Arc<Barrier>, value| {
            let path = path.clone();
            tokio::spawn(async move {
                let mut headers = HeaderMap::new();
                headers.insert("if-match", "1".parse().unwrap());
                barrier.wait();
                put_object(
                    State(state),
                    Path(path),
                    headers,
                    Json(json!({ "value": value })),
                )
                .await
            })
        };

        let left = write(Arc::clone(&state), Arc::clone(&barrier), 1);
        let right = write(state, barrier, 2);
        let (left, right) = tokio::join!(left, right);
        let left = left.expect("left request task should finish");
        let right = right.expect("right request task should finish");

        assert_ne!(left.is_ok(), right.is_ok());
        let conflict = if let Err(error) = left {
            error
        } else {
            right.expect_err("one conditional write must conflict")
        };
        assert_eq!(conflict.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn invalid_if_match_does_not_fall_back_to_an_unconditional_write() {
        let (state, _) = test_state_and_config();
        let path = ("workout_sessions".to_string(), "session-1".to_string());
        let _ = put_object(
            State(Arc::clone(&state)),
            Path(path.clone()),
            HeaderMap::new(),
            Json(json!({ "value": 0 })),
        )
        .await
        .expect("initial session should be stored");

        let mut headers = HeaderMap::new();
        headers.insert("if-match", "not-a-version".parse().unwrap());
        let error = put_object(
            State(Arc::clone(&state)),
            Path(path.clone()),
            headers,
            Json(json!({ "value": 1 })),
        )
        .await
        .expect_err("invalid If-Match should be rejected");

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        let object = get_object(State(state), HeaderMap::new(), Path(path))
            .await
            .expect("stored session should remain readable");
        assert_eq!(object.0["data"]["body"]["value"], 0);
    }

    fn test_state_and_config_with_config(config: Config) -> (Arc<AppState>, Config) {
        (state_for_config(&config), config)
    }

    #[tokio::test]
    async fn physical_snapshot_requires_a_separate_internal_credential() {
        let mut config = Config::default();
        config.server.backup_root = "/tmp/thingd-snapshots".to_string();
        config.auth.backup_token = "internal-backup-token".to_string();
        let state = state_for_config(&config);

        let error = physical_snapshot(
            State(state),
            Path("2adf38a4-2c43-4ac4-8f5c-35e0c167e61d".to_string()),
            HeaderMap::new(),
        )
        .await
        .unwrap_err();

        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn physical_snapshot_rejects_invalid_run_ids_before_storage_access() {
        let mut config = Config::default();
        config.server.backup_root = "/tmp/thingd-snapshots".to_string();
        config.auth.backup_token = "internal-backup-token".to_string();
        let state = state_for_config(&config);
        let mut headers = HeaderMap::new();
        headers.insert(
            BACKUP_TOKEN_HEADER,
            "internal-backup-token".parse().unwrap(),
        );

        let error = physical_snapshot(State(state), Path("../../outside".to_string()), headers)
            .await
            .unwrap_err();

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn physical_snapshot_is_disabled_without_fixed_root_or_internal_token() {
        let (state, _) = test_state_and_config();

        let error = physical_snapshot(
            State(state),
            Path("2adf38a4-2c43-4ac4-8f5c-35e0c167e61d".to_string()),
            HeaderMap::new(),
        )
        .await
        .unwrap_err();

        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn physical_snapshot_checkpoints_the_authenticated_default_store_under_fixed_root() {
        let root = std::env::temp_dir().join(format!("thingd-api-backup-{}", Uuid::new_v4()));
        let database_path = root.join("source").to_string_lossy().to_string();
        let backup_root = root.join("backups").to_string_lossy().to_string();
        let mut config = Config::default();
        config.server.database = database_path.clone();
        config.server.backup_root = backup_root.clone();
        config.auth.token = "runtime-token".to_string();
        config.auth.backup_token = "internal-backup-token".to_string();
        let state = Arc::new(AppState {
            pool: Arc::new(EnginePool::new(database_path.clone())),
            tenant_config: config.tenant.clone(),
            mcp_config: config.mcp.clone(),
            auth_token: config.auth.token.clone(),
            backup_token: config.auth.backup_token.clone(),
            admin_token: config.auth.admin_token.clone(),
            backup_root,
            tenant_tokens: config.auth.tenant_tokens.clone(),
            auth_verifier: None,
            allow_unauthenticated: config.auth.allow_unauthenticated,
            cluster_config: config.cluster.clone(),
            nlq_config: config.nlq.clone(),
            sync_config: config.sync.clone(),
            hardening_config: config.hardening.clone(),
        });
        let source = state.pool.try_get_writer(&database_path).unwrap();
        source
            .lock()
            .put_object(MemoryObject::new(
                "customers",
                "customer-1",
                r#"{"name":"Ada"}"#,
            ))
            .unwrap();
        let run_id = "2adf38a4-2c43-4ac4-8f5c-35e0c167e61d";
        let app = crate::server::build_router(Arc::clone(&state), &config);
        let unauthenticated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/internal/backup/{run_id}"))
                    .header(BACKUP_TOKEN_HEADER, "internal-backup-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let missing_backup_key = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/internal/backup/{run_id}"))
                    .header("authorization", "Bearer runtime-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_backup_key.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/internal/backup/{run_id}"))
                    .header("authorization", "Bearer runtime-token")
                    .header(BACKUP_TOKEN_HEADER, "internal-backup-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let response: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(response["data"]["status"], "complete");
        assert_eq!(response["data"]["tenantId"], "_default");
        assert!(
            root.join("backups")
                .join(run_id)
                .join("instances")
                .join("_default")
                .join("thingd.db")
                .join("CURRENT")
                .exists()
        );
        drop(source);
        drop(state);
        let snapshot = PersistentEngine::open(
            root.join("backups")
                .join(run_id)
                .join("instances")
                .join("_default")
                .join("thingd.db"),
        )
        .unwrap();
        assert_eq!(
            snapshot
                .get_object("customers", "customer-1")
                .unwrap()
                .unwrap()
                .body,
            r#"{"name":"Ada"}"#
        );
        drop(snapshot);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn test_health() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_ready_reports_primary_storage_ready() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["status"], "ready");
    }

    #[tokio::test]
    async fn public_health_endpoints_bypass_configured_authentication() {
        let mut config = Config::default();
        config.auth.token = "server-token-that-is-long-enough".to_string();
        config.auth.allow_unauthenticated = false;
        let state = state_for_config(&config);
        let app = crate::server::build_router(state, &config);

        for path in ["/healthz", "/ready"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path} should be public");
        }
    }

    #[test]
    fn saturated_worker_response_includes_retry_after() {
        let response = crate::error::AppError::overloaded("busy").into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    }

    #[tokio::test]
    async fn schema_validation_returns_canonical_hash() {
        let response = validate_schema(Json(json!({
            "source": "version 1\ncollection users {\n id: string @id\n}\n"
        })))
        .await
        .expect("schema should validate");
        assert!(
            response.0["data"]["hash"]
                .as_str()
                .unwrap_or_default()
                .starts_with("sha256:")
        );
        assert_eq!(response.0["data"]["schema"]["version"], 1);
    }

    #[tokio::test]
    async fn schema_validation_rejects_empty_source() {
        let error = validate_schema(Json(json!({ "source": "  " })))
            .await
            .expect_err("empty schema should fail");
        assert!(error.detail.contains("must not be empty"));
    }

    #[tokio::test]
    async fn schema_metadata_can_be_stored_and_migration_recorded() {
        let (state, _config) = test_state_and_config();
        let headers = HeaderMap::new();
        let _ = put_schema_document(
            State(Arc::clone(&state)),
            headers.clone(),
            Json(json!({
                "schemaJson": "{\"version\":1,\"collections\":[]}",
                "hash": "sha256:test",
                "updatedAt": "2026-08-09T00:00:00Z"
            })),
        )
        .await
        .expect("schema metadata should be stored");
        let _ = record_migration(
            State(Arc::clone(&state)),
            headers,
            Json(json!({
                "id": "001_initial",
                "hash": "sha256:test",
                "appliedAt": "2026-08-09T00:00:00Z"
            })),
        )
        .await
        .expect("migration should be recorded");
        let current = current_schema(State(state.clone()), HeaderMap::new())
            .await
            .expect("schema should be readable");
        assert_eq!(current.0["data"]["hash"], "sha256:test");
        let migrations = list_migrations(State(state), HeaderMap::new())
            .await
            .expect("migrations should be readable");
        assert_eq!(migrations.0["data"][0]["id"], "001_initial");
    }

    #[tokio::test]
    async fn multi_tenant_auth_binds_token_to_tenant() {
        let root =
            std::env::temp_dir().join(format!("thingd-tenant-auth-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.tenant.mode = crate::config::TenantMode::MultiTenant;
        config.tenant.database_prefix = format!("{}/", root.display());
        config.auth.token.clear();
        config.auth.tenant_tokens.insert(
            "tenant-a".to_string(),
            "tenant-a-token-that-is-long-enough".to_string(),
        );
        let state = state_for_config(&config);
        let app = crate::server::build_router(Arc::clone(&state), &config);

        let valid = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/collections")
                    .header("x-tenant-id", "tenant-a")
                    .header("authorization", "Bearer tenant-a-token-that-is-long-enough")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(valid.status(), StatusCode::OK);

        let invalid = app
            .oneshot(
                Request::builder()
                    .uri("/v1/collections")
                    .header("x-tenant-id", "tenant-a")
                    .header("authorization", "Bearer another-tenant-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn cluster_topology_requires_authentication() {
        let mut config = Config::default();
        config.auth.token = "server-token-that-is-long-enough".to_string();
        let state = state_for_config(&config);
        let app = crate::server::build_router(Arc::clone(&state), &config);

        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/cluster/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let authorized = app
            .oneshot(
                Request::builder()
                    .uri("/cluster/status")
                    .header("authorization", "Bearer server-token-that-is-long-enough")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_metrics() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::default())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("thingd_objects_total"));
        assert!(text.contains("thingd_events_total"));
        assert!(text.contains("thingd_queues_total"));
    }

    #[tokio::test]
    async fn test_v1_health() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_put_and_get_object() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/test/obj1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"Alice","val":42}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/test/obj1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let data = json.get("data").unwrap();
        assert_eq!(data["id"], "obj1");
        assert_eq!(data["collection"], "test");
        assert_eq!(data["body"]["name"], "Alice");
        assert_eq!(data["body"]["val"], 42);
        assert!(data.get("version").is_some());
        assert!(data.get("createdAt").is_some());
        assert!(data.get("updatedAt").is_some());
    }

    #[tokio::test]
    async fn test_get_object_not_found() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/test/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_delete_object() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let body = r#"{"id":"del1"}"#;
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/test/del1")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/objects/test/del1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_list_objects() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        for id in ["list-1", "list-2", "list-3"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/v1/objects/test/{id}"))
                        .header("content-type", "application/json")
                        .body(Body::from(format!(r#"{{"id":"{id}"}}"#)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects?collection=test&limit=1&offset=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        let data = json["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "list-2");
    }

    #[tokio::test]
    async fn test_list_objects_missing_collection() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_search() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        for (id, body) in [
            (
                "excluded",
                r#"{"text":"needle needle needle","tag":"other"}"#,
            ),
            ("included", r#"{"text":"needle","tag":"wanted"}"#),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/v1/objects/docs/{id}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let body = r#"{"query":"needle","limit":1,"filter":{"tag":"wanted"}}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/search")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"].as_array().unwrap().len(), 1);
        assert_eq!(value["data"][0]["id"], "included");
    }

    #[tokio::test]
    async fn test_search_missing_query() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/search")
                    .header("content-type", "application/json")
                    .body(Body::from(r"{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_vector_search() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Put an object with a vector via REST
        let body = r#"{"id":"doc1","text":"alpha","vector":[1.0,0.0,0.0]}"#;
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/v/doc1")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Put another
        let body = r#"{"id":"doc2","text":"beta","vector":[0.0,1.0,0.0]}"#;
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/v/doc2")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Vector search
        let search_body = r#"{"collection":"v","vector":[0.9,0.1,0.0],"topK":5}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/search/vector")
                    .header("content-type", "application/json")
                    .body(Body::from(search_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let collected = response.into_body().collect().await.unwrap_or_default();
        let bytes = collected.to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let hits = json["data"].as_array().unwrap();
        assert!(!hits.is_empty(), "expected at least one vector search hit");
        assert_eq!(hits[0]["id"], "doc1");
        assert!(hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap());
    }

    #[tokio::test]
    async fn test_vector_search_rejects_dimension_mismatch() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/v/doc1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":"doc1","vector":[1.0,0.0]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/search/vector")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"collection":"v","vector":[1.0,0.0,0.0]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn retention_requires_explicit_delete_confirmation() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        for body in [
            r#"{"beforeUnixMs":1,"confirm":true}"#,
            r#"{"beforeUnixMs":1,"dryRun":false}"#,
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/admin/retention")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let malformed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/retention")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"beforeUnixMs":"invalid"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        for body in [
            r#"{"beforeUnixMs":1,"dryRun":true}"#,
            r#"{"beforeUnixMs":1,"dryRun":false,"confirm":true}"#,
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/admin/retention")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn test_append_event() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let body = r#"{"type":"test.event","data":"hello"}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/mystream")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn subscription_replays_then_delivers_new_events() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let append = |value: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/v1/events/live-test")
                .header("content-type", "application/json")
                .body(Body::from(value))
                .unwrap()
        };
        app.clone()
            .oneshot(append(r#"{"type":"first"}"#))
            .await
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/events/subscribe?stream=live-test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert!(std::str::from_utf8(&first).unwrap().contains("first"));
        app.clone()
            .oneshot(append(r#"{"type":"second"}"#))
            .await
            .unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert!(std::str::from_utf8(&second).unwrap().contains("second"));
    }

    #[tokio::test]
    async fn test_append_event_idempotency_key_is_replayable() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let body = r#"{"type":"imported","value":1,"idempotencyKey":"snapshot-event-1"}"#;

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/import")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let first_body = first.into_body().collect().await.unwrap().to_bytes();
        let first_value: Value = serde_json::from_slice(&first_body).unwrap();

        let second = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/import")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let second_body = second.into_body().collect().await.unwrap().to_bytes();
        let second_value: Value = serde_json::from_slice(&second_body).unwrap();

        assert_eq!(
            first_value["data"]["sequence"],
            second_value["data"]["sequence"]
        );
    }

    #[tokio::test]
    async fn test_queue_push_idempotency_key_is_replayable() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let body = r#"{"payload":{"task":"send"},"maxAttempts":3,"idempotencyKey":"queue-job-1"}"#;
        let request = || {
            Request::builder()
                .method("POST")
                .uri("/v1/queues/email/push")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };

        let first = app.clone().oneshot(request()).await.unwrap();
        let first_body = first.into_body().collect().await.unwrap().to_bytes();
        let first_value: Value = serde_json::from_slice(&first_body).unwrap();
        let second = app.oneshot(request()).await.unwrap();
        let second_body = second.into_body().collect().await.unwrap().to_bytes();
        let second_value: Value = serde_json::from_slice(&second_body).unwrap();
        assert_eq!(first_value["data"]["id"], "queue-job-1");
        assert_eq!(first_value["data"]["id"], second_value["data"]["id"]);
    }

    #[tokio::test]
    async fn test_queue_push_rejects_oversized_idempotency_keys() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let key = "k".repeat(257);
        let body = serde_json::json!({"payload": {}, "idempotencyKey": key}).to_string();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/email/push")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_queue_push_rejects_non_string_idempotency_key() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/email/push")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"payload":{},"idempotencyKey":123}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_queue_push_rejects_empty_idempotency_key() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/email/push")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"payload":{},"idempotencyKey":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_replication_feed_and_apply() {
        let (source_state, source_config) = test_state_and_config();
        let source_app = crate::server::build_router(Arc::clone(&source_state), &source_config);
        source_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/notes/n1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"text":"hello"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let feed_response = source_app
            .oneshot(
                Request::builder()
                    .uri("/v1/replication/events?after=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_response.status(), StatusCode::OK);
        let feed_bytes = feed_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let feed: Value = serde_json::from_slice(&feed_bytes).unwrap();
        assert_eq!(feed["data"]["changes"].as_array().unwrap().len(), 1);

        let mut replica_config = Config::default();
        replica_config.sync.role = crate::config::SyncRole::Replica;
        let (replica_state, _) = test_state_and_config_with_config(replica_config.clone());
        let replica_app = crate::server::build_router(replica_state, &replica_config);
        let apply_response = replica_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/replication/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "changes": feed["data"]["changes"] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_response.status(), StatusCode::OK);

        let retry_response = replica_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/replication/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "changes": feed["data"]["changes"] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let retry_bytes = retry_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let retry: Value = serde_json::from_slice(&retry_bytes).unwrap();
        assert_eq!(retry["data"]["skipped"], 1);

        let object_response = replica_app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/notes/n1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(object_response.status(), StatusCode::OK);
        let object_bytes = object_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let object: Value = serde_json::from_slice(&object_bytes).unwrap();
        assert_eq!(object["data"]["body"]["text"], "hello");
    }

    #[tokio::test]
    async fn test_replica_rejects_direct_object_writes() {
        let mut config = Config::default();
        config.sync.role = crate::config::SyncRole::Replica;
        let (state, _) = test_state_and_config_with_config(config.clone());
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/notes/n1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"text":"blocked"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_replication_preserves_source_metadata_and_tombstone() {
        let mut config = Config::default();
        config.sync.role = crate::config::SyncRole::Replica;
        let (state, _) = test_state_and_config_with_config(config.clone());
        let app = crate::server::build_router(state, &config);
        let apply = serde_json::json!({
            "changes": [{
                "sourceId": "source-a",
                "cursor": 1,
                "idempotencyKey": "source-a:1",
                "change": {
                    "operation": "object.upsert",
                    "collection": "notes",
                    "id": "n1",
                    "payload": {
                        "body": {"text": "hello"},
                        "version": 7,
                        "createdAt": "2025-01-01T00:00:00.000Z",
                        "updatedAt": "2025-01-02T00:00:00.000Z"
                    }
                }
            }]
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/replication/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(apply.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let object = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/notes/n1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let object: Value = serde_json::from_slice(&object).unwrap();
        assert_eq!(object["data"]["version"], 7);
        assert_eq!(object["data"]["createdAt"], "2025-01-01T00:00:00.000Z");
        assert_eq!(object["data"]["updatedAt"], "2025-01-02T00:00:00.000Z");

        let delete = serde_json::json!({
            "changes": [{
                "sourceId": "source-a",
                "cursor": 2,
                "idempotencyKey": "source-a:2",
                "change": {"operation": "object.delete", "collection": "notes", "id": "n1"}
            }]
        });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/replication/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(delete.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_cloud_replication_target_requires_explicit_opt_in() {
        let mut config = Config::default();
        config.sync.role = crate::config::SyncRole::Replica;
        config.sync.provider = "thingd.cloud".to_string();
        let (state, _) = test_state_and_config_with_config(config.clone());
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/replication/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"changes":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_append_event_missing_type() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/mystream")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"data":"hello"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_list_events() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/events?stream=mystream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_list_event_pages_are_stable_across_appends() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        for index in 0..3 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/events/page-test")
                        .header("content-type", "application/json")
                        .body(Body::from(format!(
                            r#"{{"type":"event-{index}","text":"hello-{index}"}}"#
                        )))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        async fn get(app: axum::Router, uri: &str) -> Value {
            let response = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap()
        }
        let first = get(app.clone(), "/v1/events/page?stream=page-test&limit=2").await;
        assert_eq!(first["data"]["events"][0]["sequence"], 3);
        assert_eq!(first["data"]["events"][0]["text"], "hello-2");
        assert_eq!(first["data"]["events"][1]["sequence"], 2);
        assert_eq!(first["data"]["events"][1]["text"], "hello-1");
        assert_eq!(first["data"]["hasMore"], true);
        let cursor = first["data"]["nextCursor"].as_str().unwrap();

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/page-test")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"type":"appended-later"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let second = get(
            app,
            &format!("/v1/events/page?stream=page-test&limit=2&cursor={cursor}"),
        )
        .await;
        assert_eq!(second["data"]["events"][0]["sequence"], 1);
        assert_eq!(second["data"]["hasMore"], false);
    }

    #[tokio::test]
    async fn test_event_and_replication_query_cursors() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        for index in 0..3 {
            for (method, uri, body) in [
                (
                    "POST",
                    "/v1/events/cursor-test".to_string(),
                    format!(r#"{{"type":"event-{index}"}}"#),
                ),
                (
                    "PUT",
                    format!("/v1/objects/cursor-test/{index}"),
                    format!(r#"{{"id":"{index}"}}"#),
                ),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            }
        }
        async fn get(app: axum::Router, uri: &str) -> Value {
            let response = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap()
        }
        let events = get(app.clone(), "/v1/events?stream=cursor-test").await;
        let rows = events["data"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let from = rows[1]["sequence"].as_u64().unwrap();
        let page = get(
            app.clone(),
            &format!("/v1/events?stream=cursor-test&fromSequence={from}&limit=1"),
        )
        .await;
        assert_eq!(page["data"].as_array().unwrap(), &[rows[2].clone()]);
        let feed = get(app.clone(), "/v1/replication/events?after=0").await;
        let changes = feed["data"]["changes"].as_array().unwrap();
        assert!(changes.len() >= 3);
        let after = changes[0]["cursor"].as_u64().unwrap();
        let page = get(
            app,
            &format!("/v1/replication/events?after={after}&limit=1"),
        )
        .await;
        assert_eq!(
            page["data"]["changes"].as_array().unwrap(),
            &[changes[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_queue_push_claim_ack() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let body = r#"{"payload":"test-job"}"#;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/myqueue/push")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/myqueue/claim")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"leaseMs":30000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/queues/myqueue/jobs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_queue_claim_and_ack_batches_are_atomic() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        for payload in [r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/queues/batch-q/push")
                        .header("content-type", "application/json")
                        .body(Body::from(format!(r#"{{"payload":{payload}}}"#)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/batch-q/claim-batch")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"limit":2,"leaseMs":30000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let claimed_bytes = response.into_body().collect().await.unwrap().to_bytes();
        let claimed: Value = serde_json::from_slice(&claimed_bytes).unwrap();
        let ids = claimed["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 2);

        let mut invalid_ids = ids.clone();
        invalid_ids.push("not-leased".to_string());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/batch-q/ack-batch")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "jobIds": invalid_ids }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/batch-q/ack-batch")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::json!({ "jobIds": ids }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let completed_bytes = response.into_body().collect().await.unwrap().to_bytes();
        let completed: Value = serde_json::from_slice(&completed_bytes).unwrap();
        assert_eq!(completed["data"].as_array().unwrap().len(), 2);
        assert!(
            completed["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|job| job["status"] == "completed")
        );
    }

    #[tokio::test]
    async fn test_create_link() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let body = r#"{"fromRef":"obj1","linkType":"references","toRef":"obj2"}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_create_link_missing_fields() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(r"{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_count_objects() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/counts/objects")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"]["count"].is_number());
    }

    #[tokio::test]
    async fn test_count_events() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/counts/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"]["count"].is_number());
    }

    #[tokio::test]
    async fn test_count_links() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/counts/links")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"]["count"].is_number());
    }

    #[tokio::test]
    async fn test_list_collections() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/collections")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_list_streams() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/streams")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_list_queues() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/queues")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn batch_reads_accept_post_and_legacy_get_with_identical_results() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let inserted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/batch?collection=notes")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"[{"id":"first"},{"id":"second"}]"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(inserted.status(), StatusCode::OK);
        for method in ["POST", "GET"] {
            for body in [
                r#"["second","missing","first","second"]"#,
                r#"{"ids":["second","missing","first","second"]}"#,
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri("/v1/objects/batch?collection=notes")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body: Value = serde_json::from_slice(
                    &response.into_body().collect().await.unwrap().to_bytes(),
                )
                .unwrap();
                let rows = body["data"].as_array().unwrap();
                assert_eq!(rows.len(), 4);
                assert_eq!(rows[0]["id"], "second");
                assert!(rows[1].is_null());
                assert_eq!(rows[2]["id"], "first");
                assert_eq!(rows[3], rows[0]);
            }
        }
        let oversized = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/objects/batch?collection=notes")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&vec!["first"; 1001]).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_batch_upsert() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let body = r#"[{"id":"b1","name":"Bob"},{"id":"b2","name":"Alice"}]"#;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/batch?collection=users")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let arr = json["data"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
    }

    #[tokio::test]
    async fn test_batch_upsert_body_only_does_not_store_id_in_body() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/batch?collection=users&bodyOnly=true")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"[{"id":"batch-1","name":"Zoe"}]"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/users/batch-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["id"], "batch-1");
        assert!(json["data"]["body"]["id"].is_null());
    }

    #[tokio::test]
    async fn snapshot_import_enforces_total_byte_and_record_limits() {
        let mut config = Config::default();
        config.hardening.max_snapshot_import_bytes = 32;
        let state = state_for_config(&config);
        let app = crate::server::build_router(state, &config);
        let body = "{\"type\":\"thingd.snapshot\",\"version\":\"2.1.0\"}\n";
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/snapshot")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let mut config = Config::default();
        config.hardening.max_snapshot_import_records = 1;
        let state = state_for_config(&config);
        let app = crate::server::build_router(Arc::clone(&state), &config);
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/notes/n1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"value":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let mut body = bytes.to_vec();
        let object_line = body
            .split(|byte| *byte == b'\n')
            .find(|line| line.starts_with(b"{\"object\""))
            .expect("object record")
            .to_vec();
        body.extend_from_slice(&object_line);
        body.push(b'\n');
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/snapshot")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_snapshot_export_and_import_round_trip() {
        let (source_state, source_config) = test_state_and_config();
        let source_app = crate::server::build_router(Arc::clone(&source_state), &source_config);
        source_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/notes/n1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"text":"hello"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        source_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events/import")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"type":"note.created","value":1,"idempotencyKey":"event-1"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let created_link_response = source_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"fromRef":"notes/n1","linkType":"references","toRef":"notes/n2","weight":0.7,"metadataJson":"{\"source\":\"test\"}"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created_link_response.status(), StatusCode::OK);
        let created_link_bytes = created_link_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let created_link: Value = serde_json::from_slice(&created_link_bytes).unwrap();
        let link_id = created_link["data"]["id"].as_str().unwrap().to_string();

        let snapshot = source_app
            .oneshot(
                Request::builder()
                    .uri("/v1/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snapshot.status(), StatusCode::OK);
        assert_eq!(
            snapshot.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/x-ndjson"
        );
        let snapshot_bytes = snapshot.into_body().collect().await.unwrap().to_bytes();
        let snapshot_text = String::from_utf8(snapshot_bytes.to_vec()).unwrap();
        assert!(
            snapshot_text
                .lines()
                .any(|line| line.contains("thingd.snapshot"))
        );
        assert!(
            snapshot_text
                .lines()
                .any(|line| line.contains("note.created"))
        );
        assert!(
            snapshot_text
                .lines()
                .any(|line| { line.contains(r#""type":"link""#) && line.contains("references") })
        );

        let (target_state, target_config) = test_state_and_config();
        let target_app = crate::server::build_router(target_state, &target_config);
        let response = target_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/snapshot")
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(snapshot_text))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = target_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/counts/links")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["count"], 1);

        let response = target_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/links/{link_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"], created_link["data"]);

        let response = target_app
            .oneshot(
                Request::builder()
                    .uri("/v1/objects/notes/n1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["body"]["text"], "hello");
    }

    #[tokio::test]
    async fn test_batch_delete() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // First create objects
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/deltest/d1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":"d1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/objects/deltest/d2")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":"d2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = r#"["d1","d2"]"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/objects/batch?collection=deltest")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["deleted"], 2);
    }

    #[tokio::test]
    async fn test_queue_nack() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Push a job
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/nackq/push")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"payload":"job"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Claim it
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/nackq/claim")
                    .header("content-type", "application/json")
                    .body(Body::from(r"{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let job_id = json["data"]["id"].as_str().unwrap();

        // Nack it
        let body = format!(r#"{{"jobId":"{job_id}","error":"failed"}}"#);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/queues/nackq/nack")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_queue_dead() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/queues/deadq/dead")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["data"].is_array());
    }

    #[tokio::test]
    async fn test_get_link_by_id() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Create a link first
        let body = r#"{"fromRef":"a","linkType":"refs","toRef":"b"}"#;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let link_id = json["data"]["id"].as_str().unwrap();

        // Get by ID
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/links/{link_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_delete_link() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Create a link
        let body = r#"{"fromRef":"x","linkType":"dep","toRef":"y"}"#;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let link_id = json["data"]["id"].as_str().unwrap();

        // Delete it
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/v1/links/{link_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_get_neighbors() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Create links
        let body1 = r#"{"fromRef":"user/alice","linkType":"authored","toRef":"post/1"}"#;
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(body1))
                    .unwrap(),
            )
            .await
            .unwrap();

        let body2 = r#"{"fromRef":"user/alice","linkType":"authored","toRef":"post/2"}"#;
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/links")
                    .header("content-type", "application/json")
                    .body(Body::from(body2))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Get neighbors
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/links?reference=user/alice&direction=Outgoing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let arr = json["data"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
    }

    #[tokio::test]
    async fn test_list_connectors() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/connectors")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let arr = json["data"].as_array().unwrap();
        assert!(arr.iter().any(|descriptor| descriptor["id"] == "file"));
        assert!(arr.iter().any(|descriptor| descriptor["id"] == "excel"));
        assert!(
            arr.iter()
                .any(|descriptor| descriptor["id"] == "google-sheets")
        );
    }

    #[tokio::test]
    async fn test_connector_tables_rejects_unknown_type() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/connectors/unknown/tables")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn connector_access_is_deny_by_default() {
        let config = ConnectorConfig {
            connector_type: "file".to_string(),
            source: "/etc/passwd.csv".to_string(),
            ..Default::default()
        };
        assert!(validate_connector_access("file", &config, &HardeningConfig::default()).is_err());

        let config = ConnectorConfig {
            connector_type: "postgres".to_string(),
            auth: Some(ConnectorAuth {
                username: "u".to_string(),
                password: "p".to_string(),
                host: "127.0.0.1".to_string(),
                port: 5432,
                database: "db".to_string(),
                ssl_mode: SslMode::Require,
            }),
            ..Default::default()
        };
        assert!(
            validate_connector_access("postgres", &config, &HardeningConfig::default()).is_err()
        );
    }

    #[test]
    fn connector_tls_policy_rejects_preferred_downgrade() {
        let config = ConnectorConfig {
            connector_type: "postgres".to_string(),
            auth: Some(ConnectorAuth {
                username: "u".to_string(),
                password: "p".to_string(),
                host: "db.example.com".to_string(),
                port: 5432,
                database: "db".to_string(),
                ssl_mode: SslMode::Prefer,
            }),
            ..Default::default()
        };
        let hardening = HardeningConfig {
            connector_allowed_hosts: vec!["db.example.com".to_string()],
            connector_require_tls: true,
            ..Default::default()
        };
        assert!(validate_connector_access("postgres", &config, &hardening).is_err());
    }

    #[test]
    fn connector_tls_policy_accepts_required_tls() {
        let config = ConnectorConfig {
            connector_type: "mysql".to_string(),
            auth: Some(ConnectorAuth {
                username: "u".to_string(),
                password: "p".to_string(),
                host: "db.example.com".to_string(),
                port: 3306,
                database: "db".to_string(),
                ssl_mode: SslMode::Require,
            }),
            ..Default::default()
        };
        let hardening = HardeningConfig {
            connector_allowed_hosts: vec!["db.example.com".to_string()],
            connector_require_tls: true,
            ..Default::default()
        };
        assert!(validate_connector_access("mysql", &config, &hardening).is_ok());
    }

    #[tokio::test]
    async fn sql_connector_requires_both_host_and_address_authorization() {
        let config = ConnectorConfig {
            connector_type: "postgres".into(),
            auth: Some(ConnectorAuth {
                username: "u".into(),
                password: "p".into(),
                host: "127.0.0.1".into(),
                port: 5432,
                database: "db".into(),
                ssl_mode: SslMode::Require,
            }),
            ..Default::default()
        };
        let mut hardening = HardeningConfig {
            connector_allowed_hosts: vec!["*".into()],
            ..Default::default()
        };
        assert!(validate_connector_access("postgres", &config, &hardening).is_ok());
        assert!(
            prepare_connector("postgres", &config, &hardening)
                .await
                .is_err()
        );
        hardening
            .connector_private_cidrs
            .push("127.0.0.1/32".into());
        assert!(
            prepare_connector("postgres", &config, &hardening)
                .await
                .is_ok()
        );
        hardening.connector_allowed_hosts.clear();
        assert!(validate_connector_access("postgres", &config, &hardening).is_err());
    }

    #[tokio::test]
    async fn test_aggregate_count() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Seed some objects
        for i in 0..5 {
            let body = format!(r#"{{"id":"obj{i}","value":{i}}}"#);
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/v1/objects/test/obj{i}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/aggregate")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"collection":"test","function":"count"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["total"], 5.0);
    }

    #[tokio::test]
    async fn test_aggregate_sum() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        for i in 0..5 {
            let body = format!(r#"{{"id":"obj{i}","value":{i}}}"#);
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/v1/objects/test/obj{i}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/aggregate")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"collection":"test","function":"sum","field":"value"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["data"]["total"], 10.0);
    }

    #[tokio::test]
    async fn test_aggregate_timeseries() {
        let (state, config) = test_state_and_config();
        let app = crate::server::build_router(state, &config);

        // Seed objects with different timestamps
        let objects = vec![
            r#"{"id":"obj1","value":1,"createdAt":"2026-01-01T12:00:00Z"}"#,
            r#"{"id":"obj2","value":2,"createdAt":"2026-01-02T12:00:00Z"}"#,
            r#"{"id":"obj3","value":3,"createdAt":"2026-01-03T12:00:00Z"}"#,
        ];
        for obj in objects {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/v1/objects/test/obj")
                        .header("content-type", "application/json")
                        .body(Body::from(obj))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/aggregate/timeseries")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"collection":"test","function":"count","bucket":"day"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn multi_tenant_ready_and_metrics_require_auth_and_avoid_unauth_db_creation() {
        let root = std::env::temp_dir().join(format!(
            "thingd-tenant-metrics-auth-{}",
            uuid::Uuid::new_v4()
        ));
        let mut config = Config::default();
        config.tenant.mode = crate::config::TenantMode::MultiTenant;
        config.tenant.database_prefix = format!("{}/", root.display());
        config.auth.token.clear();
        config.auth.tenant_tokens.insert(
            "tenant-a".to_string(),
            "tenant-a-token-that-is-long-enough".to_string(),
        );
        let state = state_for_config(&config);
        let app = crate::server::build_router(Arc::clone(&state), &config);

        for uri in ["/ready", "/metrics"] {
            let unauth = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-tenant-id", "attacker-tenant")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                unauth.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} must require auth in multi-tenant mode"
            );
            assert!(
                !root.join("attacker-tenant").exists(),
                "unauthenticated {uri} must not create tenant directories"
            );

            let auth = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-tenant-id", "tenant-a")
                        .header("authorization", "Bearer tenant-a-token-that-is-long-enough")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                auth.status(),
                StatusCode::OK,
                "{uri} should work when authenticated"
            );
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn multi_tenant_clear_default_db_is_forbidden() {
        let root = std::env::temp_dir().join(format!(
            "thingd-tenant-clear-default-{}",
            uuid::Uuid::new_v4()
        ));
        let mut config = Config::default();
        config.tenant.mode = crate::config::TenantMode::MultiTenant;
        config.tenant.database_prefix = format!("{}/", root.display());
        config.auth.token.clear();
        config.auth.tenant_tokens.insert(
            "tenant-a".to_string(),
            "tenant-a-token-that-is-long-enough".to_string(),
        );
        let state = state_for_config(&config);
        let app = crate::server::build_router(Arc::clone(&state), &config);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/clear-default-db")
                    .header("x-tenant-id", "tenant-a")
                    .header("authorization", "Bearer tenant-a-token-that-is-long-enough")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn connector_rejects_malformed_host_even_with_wildcard() {
        let config = ConnectorConfig {
            connector_type: "postgres".to_string(),
            auth: Some(ConnectorAuth {
                username: "u".to_string(),
                password: "p".to_string(),
                host: "evil@127.0.0.1".to_string(),
                port: 5432,
                database: "db".to_string(),
                ssl_mode: SslMode::Require,
            }),
            ..Default::default()
        };
        let hardening = HardeningConfig {
            connector_allowed_hosts: vec!["*".to_string()],
            connector_require_tls: true,
            ..Default::default()
        };
        assert!(validate_connector_access("postgres", &config, &hardening).is_err());
    }
}
