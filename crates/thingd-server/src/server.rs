use axum::{
    Router,
    error_handling::HandleErrorLayer,
    http::{Method, StatusCode, header},
    middleware,
    routing::{get, post, put},
};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;
use tower::timeout::TimeoutLayer;
use tower_http::cors::CorsLayer;

use crate::auth::{AuthVerifier, auth_middleware};

use crate::config::{ClusterConfig, Config, McpConfig, NlqConfig, TenantConfig};
use crate::engine::EnginePool;
use crate::rest;

/// Shared application state passed to all handlers via axum's State extractor.
pub(crate) struct AppState {
    pub pool: Arc<EnginePool>,
    pub tenant_config: TenantConfig,
    pub mcp_config: McpConfig,
    pub auth_token: String,
    pub backup_token: String,
    pub admin_token: String,
    pub backup_root: String,
    pub tenant_tokens: std::collections::HashMap<String, String>,
    pub auth_verifier: Option<Arc<AuthVerifier>>,
    pub allow_unauthenticated: bool,
    pub cluster_config: ClusterConfig,
    pub nlq_config: NlqConfig,
    pub sync_config: crate::config::SyncConfig,
    pub hardening_config: crate::config::HardeningConfig,
}

pub(crate) fn build_router(state: Arc<AppState>, config: &Config) -> Router {
    let state_for_auth = Arc::clone(&state);
    let state_for_changes = Arc::clone(&state);
    let mut router = Router::new()
        .route("/healthz", get(rest::health))
        .route("/ready", get(rest::ready))
        .route("/metrics", get(rest::metrics));
    if config.rest.enabled {
        router = router
            .route("/v1/diagnostics", get(rest::diagnostics))
            .route("/v1/health", get(rest::health))
            .route("/v1/counts/objects", get(rest::count_objects))
            .route(
                "/v1/counts/objects/{collection}",
                get(rest::count_objects_in_collection),
            )
            .route("/v1/counts/events", get(rest::count_events))
            .route("/v1/counts/links", get(rest::count_links))
            // Collections / Streams / Queues
            .route("/v1/collections", get(rest::list_collections))
            .route("/v1/collections/schema", get(rest::list_schemas))
            .route("/v1/collections/{name}/schema", get(rest::get_schema))
            .route("/v1/schema/validate", post(rest::validate_schema))
            .route(
                "/v1/schema/current",
                get(rest::current_schema).put(rest::put_schema_document),
            )
            .route(
                "/v1/migrations",
                get(rest::list_migrations).post(rest::record_migration),
            )
            .route("/v1/streams", get(rest::list_streams))
            .route("/v1/queues", get(rest::list_queues))
            // Objects
            .route("/v1/objects", get(rest::list_objects))
            .route("/v1/transactions/atomic", post(rest::atomic_write))
            .route(
                "/v1/objects/batch",
                get(rest::get_batch)
                    .post(rest::get_batch)
                    .put(rest::put_batch)
                    .delete(rest::delete_batch),
            )
            .route(
                "/v1/objects/{collection}/{id}",
                put(rest::put_object)
                    .get(rest::get_object)
                    .delete(rest::delete_object),
            )
            // Search
            .route("/v1/search", post(rest::search))
            .route("/v1/search/vector", post(rest::vector_search))
            // Aggregate
            .route("/v1/aggregate", post(rest::aggregate))
            .route("/v1/aggregate/timeseries", post(rest::timeseries))
            // Events
            .route("/v1/events/{stream}", post(rest::append_event))
            .route("/v1/events", get(rest::list_events))
            .route("/v1/events/subscribe", get(rest::subscribe_events))
            .route("/v1/changes/subscribe", get(rest::subscribe_changes))
            .route("/v1/events/page", get(rest::list_events_page))
            // Provider-neutral Thingd-to-Thingd synchronization
            .route("/v1/replication/events", get(rest::replication_events))
            .route("/v1/replication/apply", post(rest::replication_apply))
            .route("/v1/replication/status", get(rest::replication_status))
            .route(
                "/v1/replication/conflicts",
                get(rest::replication_conflicts),
            )
            .route(
                "/v1/replication/snapshot",
                get(rest::replication_snapshot).post(rest::replication_snapshot_apply),
            )
            .route(
                "/v1/snapshot",
                get(rest::snapshot_export)
                    .post(rest::snapshot_import)
                    .layer(axum::extract::DefaultBodyLimit::disable()),
            )
            // Requires runtime tenant auth plus a separate internal backup credential.
            .route(
                "/v1/internal/backup/{run_id}",
                post(rest::physical_snapshot),
            )
            // Queues
            .route("/v1/queues/{queue}/push", post(rest::push_job))
            .route("/v1/queues/{queue}/claim", post(rest::claim_job))
            .route(
                "/v1/queues/{queue}/claim-batch",
                post(rest::claim_jobs_batch),
            )
            .route("/v1/queues/{queue}/ack", post(rest::ack_job))
            .route("/v1/queues/{queue}/ack-batch", post(rest::ack_jobs_batch))
            .route("/v1/queues/{queue}/nack", post(rest::nack_job))
            .route("/v1/queues/{queue}/jobs", get(rest::list_jobs))
            .route("/v1/queues/{queue}/dead", get(rest::list_dead_jobs))
            // Indexes
            .route(
                "/v1/indexes",
                get(rest::list_indexes)
                    .post(rest::create_index)
                    .delete(rest::delete_index),
            )
            // Links
            .route("/v1/links", post(rest::create_link).get(rest::get_links))
            .route(
                "/v1/links/{id}",
                get(rest::get_link_by_id).delete(rest::delete_link),
            )
            // Connectors
            .route("/v1/connectors", get(rest::list_connectors))
            .route("/v1/connectors/{type}/ping", post(rest::ping_connector))
            .route(
                "/v1/connectors/{type}/tables",
                post(rest::list_connector_tables),
            )
            .route("/v1/connectors/{type}/schema", post(rest::discover_schema))
            .route(
                "/v1/connectors/{type}/preview",
                post(rest::preview_connector),
            )
            .route("/v1/connectors/{type}/pull", post(rest::pull_data))
            // NLQ
            .route("/v1/nlq", post(rest::nlq_query));
    }
    let mut router = router
        // MCP remains available independently of REST.
        .route("/mcp", post(crate::mcp::handle_mcp_request))
        // Admin
        .route("/admin/clear-default-db", post(rest::clear_default_db))
        .route("/admin/retention", post(rest::retention))
        // Cluster
        .route("/cluster/status", get(crate::cluster::cluster_status))
        .route("/cluster/peers", get(crate::cluster::cluster_peers))
        .with_state(state);

    router = router.layer(middleware::from_fn_with_state(
        state_for_changes,
        change_wakeup,
    ));

    // Apply request timeout
    // Apply request timeout (ServiceBuilder composes HandleErrorLayer + TimeoutLayer
    // into a single layer so the error type is Infallible)
    router = router.layer(
        ServiceBuilder::new()
            .layer(HandleErrorLayer::new(
                |_: Box<dyn std::error::Error + Send + Sync>| async {
                    (StatusCode::REQUEST_TIMEOUT, "Request timed out".to_string())
                },
            ))
            .layer(TimeoutLayer::new(Duration::from_secs(
                config.server.request_timeout_secs,
            )))
            .into_inner(),
    );

    // Authentication policy applies even when credentials are missing.
    if !config.auth.allow_unauthenticated {
        router = router.layer(middleware::from_fn_with_state(
            state_for_auth,
            auth_middleware,
        ));
    }

    // Apply rate limiting
    if config.hardening.rate_limit_enabled {
        let limiter =
            crate::rate_limit::RateLimiter::new(config.hardening.rate_limit_requests_per_minute);
        router = router.layer(middleware::from_fn_with_state(
            Arc::new(limiter),
            crate::rate_limit::rate_limit_middleware,
        ));
    }

    // Apply hardening body size limit
    if config.hardening.max_payload_bytes > 0 {
        router = router.layer(axum::extract::DefaultBodyLimit::max(
            config.hardening.max_payload_bytes,
        ));
    }

    // CORS must be the outermost layer (applied last) so it runs before auth
    if config.hardening.cors_allowed_origins.is_empty() {
        tracing::warn!(
            "CORS: permissive mode (all origins allowed). Set hardening.cors_allowed_origins for production."
        );
        router = router.layer(CorsLayer::permissive());
    } else {
        let origins: Vec<axum::http::HeaderValue> = config
            .hardening
            .cors_allowed_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        let cors = CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::HeaderName::from_static("last-event-id"),
                header::HeaderName::from_static("mcp-protocol-version"),
                header::HeaderName::from_static("x-tenant-id"),
                header::HeaderName::from_static("x-thingd-admin-token"),
                header::HeaderName::from_static("x-thingd-backup-token"),
            ])
            .max_age(Duration::from_secs(config.hardening.cors_max_age_secs));
        router = router.layer(cors);
    }

    router
}

async fn change_wakeup(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let write = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::DELETE
    );
    let tenant = if write {
        crate::auth::extract_tenant_id(request.headers(), &state.tenant_config).ok()
    } else {
        None
    };
    let response = next.run(request).await;
    if response.status().is_success()
        && let Some(tenant) = tenant
    {
        let path = state.tenant_config.resolve_db_path(tenant.as_deref());
        state.pool.notify_changes(&path);
    }
    response
}
