#![allow(
    clippy::branches_sharing_code,
    clippy::missing_errors_doc,
    clippy::match_wildcard_for_single_variants,
    clippy::assigning_clones,
    clippy::needless_pass_by_value,
    clippy::doc_markdown
)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

const fn elapsed_nanos(duration: Duration) -> u128 {
    duration.as_nanos()
}

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "search")]
use std::cmp::Ordering as CmpOrdering;
#[cfg(feature = "search")]
use std::collections::BinaryHeap;

use crate::change_cursor::ChangeState;
use crate::encryption::{EncryptionConfig, StorageCodec, StorageCrypto, make_codec};
use crate::error::ThingdResult;
use crate::model::{
    AggregateFunction, AggregateGroupResult, AggregateOptions, AggregateResult, EventPage,
    IndexDefinition, LinkDirection, LinkQueryOptions, ListEventsOptions, ListEventsPageOptions,
    ListObjectsOptions, MigrationRecord, ObjectKey, PutObjectOptions, SchemaOptions, SearchOptions,
    SortDirection, StoredSchema, TimeBucket, TimeSeriesBucket, TimeSeriesOptions, TimeSeriesResult,
};
use crate::replication::{REPLICATION_STATE_COLLECTION, REPLICATION_STREAM};
use crate::storage_backend::{
    Database, Keyspace, KeyspaceCreateOptions, PersistMode, StorageBackend,
};
use crate::storage_backend::{Guard, Slice};
use crate::store::{
    AggregateStore, EventLog, LinkStore, MAX_QUEUE_BATCH_ITEMS, ObjectStore, QueueStore,
    RetentionOptions, RetentionReport, Searcher, StorageMaintenanceStatus,
};
use crate::store::{decode_event_page_cursor, encode_event_page_cursor, event_page_limit};
use crate::{ChangeCursor, ChangeGroup, ChangePage, StoreChange};
use crate::{
    CollectionSchema, FieldSchema, Link, MemoryEvent, MemoryObject, QueueClaimOptions, QueueJob,
    QueueJobStatus, QueueNackOptions, SearchHit, ThingdError, VectorSearchHit, VectorSearchOptions,
};
use crate::{now_iso_string, unix_timestamp_millis};

#[cfg(feature = "shadow-postgres")]
static SHADOW_RESTORE_STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "shadow-postgres")]
fn create_shadow_restore_staging_path(destination: &Path) -> ThingdResult<PathBuf> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|_| {
        ThingdError::Storage("failed to prepare shadow restore directory".to_string())
    })?;
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("restore");
    for _ in 0..32 {
        let sequence = SHADOW_RESTORE_STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let staging = parent.join(format!(
            ".{name}.thingd-restore-{}-{sequence}",
            std::process::id()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&staging) {
            Ok(()) => return Ok(staging),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {},
            Err(_) => {
                return Err(ThingdError::Storage(
                    "failed to create shadow restore staging directory".to_string(),
                ));
            },
        }
    }
    Err(ThingdError::Storage(
        "could not allocate a unique shadow restore directory".to_string(),
    ))
}

#[cfg(all(
    feature = "shadow-postgres",
    any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    )
))]
fn publish_shadow_restore(staging: &Path, destination: &Path) -> ThingdResult<()> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_dir = std::fs::File::open(parent).map_err(|_| {
        ThingdError::Storage("failed to open shadow restore destination directory".to_string())
    })?;
    let staging_name = staging
        .file_name()
        .ok_or_else(|| ThingdError::Storage("invalid shadow restore staging path".to_string()))?;
    let destination_name = destination.file_name().ok_or_else(|| {
        ThingdError::Storage("invalid shadow restore destination path".to_string())
    })?;
    rustix::fs::renameat_with(
        &parent_dir,
        staging_name,
        &parent_dir,
        destination_name,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|error| ThingdError::Storage(format!("failed to publish shadow restore: {error}")))
}

#[cfg(all(
    feature = "shadow-postgres",
    not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))
))]
fn publish_shadow_restore(staging: &Path, destination: &Path) -> ThingdResult<()> {
    std::fs::rename(staging, destination)
        .map_err(|error| ThingdError::Storage(format!("failed to publish shadow restore: {error}")))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueClaimMode {
    Claim,
    ClaimAndAck,
}

type QueueReadyCursor = Option<(Vec<u8>, Vec<u8>)>;
#[derive(Default)]
struct QueryIndexValues {
    collection_size: usize,
    by_value: HashMap<String, Vec<ObjectKey>>,
}

type QueryIndexCache = HashMap<(String, String), QueryIndexValues>;

/// Persistent storage engine implementing all 6 storage traits.
///
/// Data directory layout:
/// - `objects`: `{collection}\0{id}` → serialized `MemoryObject`
/// - `events`: `{stream}\0{seq:8BE}` → serialized `MemoryEvent`
/// - `queue_jobs`: `{queue}\0{id}` → serialized `QueueJob`
/// - `links_by_id`: `{link_id}` → serialized `Link`
/// - `links_from`: `{from_ref}\0{type}\0{link_id}` → `()`
/// - `links_to`: `{to_ref}\0{type}\0{link_id}` → `()`
pub struct PersistentEngine {
    #[allow(dead_code)]
    db: Database,
    backend: PersistentBackend,
    path: PathBuf,
    objects: Keyspace,
    events: Keyspace,
    event_meta: Keyspace,
    change_feed: Keyspace,
    change_state: Option<ChangeState>,
    change_notifier: crate::ChangeNotifier,
    queue_jobs: Keyspace,
    ready_jobs: Keyspace,
    lease_jobs: Keyspace,
    links_by_id: Keyspace,
    links_from: Keyspace,
    links_to: Keyspace,
    schemas: Keyspace,
    migrations: Keyspace,
    indexes: Keyspace,
    next_link_id: AtomicU64,
    event_seq_counters: HashMap<String, u64>,
    event_idempotency_keys: HashMap<(String, String), u64>,
    queue_lease_counts: HashMap<String, usize>,
    queue_lease_expirations: HashMap<String, BTreeMap<i64, usize>>,
    queue_ready_cursors: HashMap<String, QueueReadyCursor>,
    index_definitions: Vec<IndexDefinition>,
    unique_index_values: HashMap<(String, String, String), ObjectKey>,
    unique_index_cache_complete: bool,
    query_index_cache: Mutex<QueryIndexCache>,
    #[cfg(feature = "search")]
    search_index: Option<tantivy::Index>,
    #[cfg(feature = "search")]
    search_writer: Option<Arc<Mutex<tantivy::IndexWriter<tantivy::TantivyDocument>>>>,
    #[cfg(feature = "search")]
    search_reader: Option<Arc<Mutex<tantivy::IndexReader>>>,
    #[cfg(feature = "search")]
    search_mode: PersistentSearchMode,
    #[cfg(feature = "search")]
    search_queue: Option<Arc<SearchMutationQueue>>,
    #[cfg(feature = "search")]
    search_commit_interval_ms: u64,
    #[cfg(feature = "search")]
    search_commit_batch_size: usize,
    #[cfg(feature = "search")]
    search_queue_max_keys: usize,
    #[cfg(feature = "search")]
    search_worker_started: bool,
    #[cfg(feature = "search")]
    search_worker: Option<thread::JoinHandle<()>>,
    #[cfg(feature = "search")]
    search_rebuild: Option<SearchRebuildProgress>,
    #[cfg(feature = "search")]
    search_rebuild_required: bool,
    #[cfg(feature = "search")]
    search_rebuild_path: Option<PathBuf>,
    maintenance: StorageMaintenanceStatus,
    queue_diagnostics: QueueDiagnostics,
    queue_claim_mode: QueueClaimMode,
    recovery_batch_size: usize,
    recovery_pause_ms: u64,
    recovery_max_retries: u64,
    recovery_memory_limit_bytes: Option<u64>,
    max_journal_bytes: u64,
    #[cfg(feature = "shadow-postgres")]
    shadow_status: Arc<Mutex<ShadowStatus>>,
    #[cfg(feature = "shadow-postgres")]
    shadow_worker_stop: Arc<AtomicBool>,
    #[cfg(feature = "shadow-postgres")]
    shadow_worker: Option<thread::JoinHandle<()>>,
    #[cfg(feature = "vectors")]
    vectors: Keyspace,
    codec: Box<dyn StorageCodec>,
}

impl Drop for PersistentEngine {
    fn drop(&mut self) {
        #[cfg(feature = "shadow-postgres")]
        {
            self.shadow_worker_stop.store(true, Ordering::Release);
            if let Some(worker) = self.shadow_worker.take() {
                let _ = worker.join();
            }
        }
        #[cfg(feature = "search")]
        {
            let search_queue = self.search_queue.clone();
            self.stop_search_worker();
            if !self.db.is_in_memory()
                && self.path.is_dir()
                && search_queue.as_ref().is_some_and(|queue| {
                    let state = queue.snapshot();
                    state.stale || state.in_flight || queue.depth() > 0
                })
                && let Err(error) = std::fs::write(
                    self.path.join(".thingd-search-rebuild"),
                    b"search index requires rebuild after an incomplete queue drain\n",
                )
            {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %error,
                    "failed to mark stale search index for rebuild"
                );
            }
            // The worker normally drains the queue during shutdown. Commit
            // once more after it joins so a final derived-index mutation is
            // never left buffered when the primary store is reopened.
            self.commit_search_index();
        }
    }
}

const STORAGE_FORMAT_VERSION: u32 = 1;
const STORAGE_CONTRACT: &str = "rocksdb-tantivy-v1";
const STORAGE_MANIFEST_FILE: &str = ".thingd-storage.json";
const STORAGE_LOCK_FILE: &str = "lock";
const STORAGE_KEYSPACES_DIR: &str = "keyspaces";
// Tantivy requires a minimum memory budget per writer thread; keep this below
// the previous allocation while remaining valid for the current release.
const SEARCH_WRITER_MEMORY_BYTES: usize = 15_000_000;
const DEFAULT_MAX_JOURNAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SEARCH_REBUILD_RETRIES: u64 = 3;
const DEFAULT_SEARCH_COMMIT_INTERVAL_MS: u64 = 250;
const DEFAULT_SEARCH_COMMIT_BATCH_SIZE: usize = 32;
const DEFAULT_SEARCH_QUEUE_MAX_KEYS: usize = 10_000;
const LEASE_KEYSPACE: &str = "lease_jobs";
type UniqueIndexCache = HashMap<(String, String, String), ObjectKey>;

const REQUIRED_KEYSPACES: &[&str] = &[
    "objects",
    "events",
    "queue_jobs",
    "ready_jobs",
    "links_by_id",
    "links_from",
    "links_to",
    "schemas",
    "migrations",
    "indexes",
];

#[cfg(feature = "vectors")]
const REQUIRED_VECTOR_KEYSPACE: &str = "vectors";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StorageManifest {
    format_version: u32,
    contract: String,
    keyspaces: Vec<String>,
    search_schema_version: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct EventMetadata {
    stream: String,
    max_sequence: u64,
    idempotency_keys: HashMap<String, u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObjectWriteMetadata {
    version: u64,
    created_at: String,
}

#[cfg(feature = "search")]
#[derive(Debug, Clone)]
enum SearchIndexMutation {
    UpsertObject {
        collection: String,
        id: String,
        body: String,
    },
    DeleteObject {
        collection: String,
        id: String,
    },
    UpsertEvent {
        stream: String,
        sequence: u64,
        body: String,
    },
    DeleteEvent {
        stream: String,
        sequence: u64,
    },
}

#[cfg(feature = "search")]
#[derive(Debug, Default)]
struct SearchQueueState {
    pending: HashMap<String, SearchIndexMutation>,
    in_flight: bool,
    queued: u64,
    coalesced: u64,
    committed: u64,
    last_commit_unix_ms: Option<i64>,
    last_commit_duration_ms: Option<u64>,
    last_error: Option<String>,
    retry_count: u64,
    stale: bool,
}

#[cfg(feature = "search")]
struct SearchMutationQueue {
    state: Mutex<SearchQueueState>,
    wake: Condvar,
    max_keys: usize,
    shutdown: AtomicBool,
}

#[cfg(feature = "search")]
impl SearchMutationQueue {
    fn new(max_keys: usize) -> Self {
        Self {
            state: Mutex::new(SearchQueueState::default()),
            wake: Condvar::new(),
            max_keys: max_keys.max(1),
            shutdown: AtomicBool::new(false),
        }
    }

    fn enqueue(&self, key: String, mutation: SearchIndexMutation) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        state.queued = state.queued.saturating_add(1);
        let accepted = if state.pending.contains_key(&key) {
            state.coalesced = state.coalesced.saturating_add(1);
            state.pending.insert(key, mutation);
            true
        } else if state.pending.len() >= self.max_keys {
            // The primary write has already committed. Mark the derived index
            // stale and rebuild it from primary storage instead of growing the
            // queue without bound or rejecting durable data.
            state.pending.clear();
            state.stale = true;
            state.last_error = Some("search mutation queue capacity reached".to_string());
            false
        } else {
            state.pending.insert(key, mutation);
            true
        };
        self.wake.notify_one();
        accepted
    }

    fn take_batch(&self, batch_size: usize, interval: Duration) -> Vec<SearchIndexMutation> {
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        if state.stale {
            return Vec::new();
        }
        while state.pending.is_empty() {
            if self.shutdown.load(Ordering::Acquire) {
                return Vec::new();
            }
            let Ok((next, _)) = self.wake.wait_timeout(state, interval) else {
                return Vec::new();
            };
            state = next;
            if state.stale {
                return Vec::new();
            }
            if state.pending.is_empty() {
                return Vec::new();
            }
        }
        if state.pending.len() < batch_size.max(1) {
            if self.shutdown.load(Ordering::Acquire) {
                let keys = state
                    .pending
                    .keys()
                    .take(batch_size.max(1))
                    .cloned()
                    .collect::<Vec<_>>();
                state.in_flight = !keys.is_empty();
                return keys
                    .into_iter()
                    .filter_map(|key| state.pending.remove(&key))
                    .collect();
            }
            let Ok((next, _)) = self.wake.wait_timeout(state, interval) else {
                return Vec::new();
            };
            state = next;
        }
        let keys = state
            .pending
            .keys()
            .take(batch_size.max(1))
            .cloned()
            .collect::<Vec<_>>();
        state.in_flight = !keys.is_empty();
        keys.into_iter()
            .filter_map(|key| state.pending.remove(&key))
            .collect()
    }

    fn record_commit(&self, duration: Duration, count: usize) {
        if let Ok(mut state) = self.state.lock() {
            state.in_flight = false;
            state.committed = state.committed.saturating_add(count as u64);
            state.last_commit_unix_ms = Some(unix_timestamp_millis());
            state.last_commit_duration_ms =
                Some(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
            state.last_error = None;
            state.retry_count = 0;
        }
    }

    fn record_error(&self, error: String) {
        if let Ok(mut state) = self.state.lock() {
            state.in_flight = false;
            state.last_error = Some(error);
            state.retry_count = state.retry_count.saturating_add(1);
            state.stale = true;
        }
    }

    fn snapshot(&self) -> SearchQueueState {
        self.state
            .lock()
            .map(|state| SearchQueueState {
                pending: HashMap::new(),
                in_flight: state.in_flight,
                queued: state.queued,
                coalesced: state.coalesced,
                committed: state.committed,
                last_commit_unix_ms: state.last_commit_unix_ms,
                last_commit_duration_ms: state.last_commit_duration_ms,
                last_error: state.last_error.clone(),
                retry_count: state.retry_count,
                stale: state.stale,
            })
            .unwrap_or_default()
    }

    fn depth(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.pending.len())
            .unwrap_or_default()
    }

    fn needs_fallback(&self) -> bool {
        self.state.lock().map_or(true, |state| {
            state.in_flight || !state.pending.is_empty() || state.stale
        })
    }

    fn is_stale(&self) -> bool {
        self.state.lock().map_or(true, |state| state.stale)
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.wake.notify_all();
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

/// Search index behavior for a persistent engine.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum PersistentSearchMode {
    /// Open the persistent Tantivy index and rebuild it when necessary.
    #[default]
    Persistent,
    /// Open the primary store immediately and rebuild a missing or incompatible
    /// search index incrementally through the server's background maintenance loop.
    PersistentAsync,
    /// Open only primary storage, then rebuild search after startup maintenance.
    PersistentRecovery,
    /// Open a compatible Tantivy index but do not create or rebuild one.
    PersistentNoRebuild,
    /// Do not open or rebuild Tantivy. Search uses the bounded fallback scan.
    Disabled,
}

/// Current state of an asynchronous persistent search-index rebuild.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRebuildStatus {
    /// `rebuilding`, `ready`, or `failed`.
    pub state: String,
    /// Number of primary records incorporated into the rebuild.
    pub processed: u64,
    /// Number of primary records observed when the rebuild started.
    pub total: u64,
    /// Rebuild generation identifier.
    pub generation: u64,
    /// Last rebuild error, when state is `failed`.
    pub error: Option<String>,
}

#[cfg(feature = "search")]
#[derive(Debug)]
enum SearchRebuildPhase {
    Objects,
    Events,
    Replay,
}

#[cfg(feature = "search")]
#[derive(Debug)]
struct SearchRebuildProgress {
    generation: u64,
    phase: SearchRebuildPhase,
    object_cursor: Option<Vec<u8>>,
    event_cursor: Option<Vec<u8>>,
    processed: u64,
    total: u64,
    replay: HashMap<String, SearchReplayMutation>,
    replay_overflow: bool,
    error: Option<String>,
}

#[cfg(feature = "search")]
#[derive(Debug, Clone, Copy)]
enum SearchReplayMutation {
    UpsertObject,
    DeleteObject,
    UpsertEvent,
    DeleteEvent,
}

#[cfg(feature = "search")]
const SEARCH_REBUILD_REPLAY_LIMIT: usize = 100_000;

/// Result of validating a native RocksDB storage directory without opening it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageValidationReport {
    /// Current Thingd storage format version.
    pub format_version: u32,
    /// Whether the directory predates the Thingd manifest and can be upgraded on open.
    pub legacy_manifest: bool,
    /// Whether the expected lock file is present.
    pub lock_present: bool,
    /// Whether the expected keyspace directory is present.
    pub keyspaces_present: bool,
    /// Whether the existing Tantivy schema is compatible, when an index exists.
    pub search_index_compatible: Option<bool>,
}

/// Bounded queue-index diagnostics for a persistent engine.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueDiagnostics {
    /// Number of lease-index entries examined for expiration.
    pub lease_entries_examined: u64,
    /// Number of ready-index entries examined while selecting jobs.
    pub ready_entries_examined: u64,
    /// Number of stale ready or lease entries removed.
    pub stale_index_repairs: u64,
    /// Number of queue transitions committed atomically.
    pub transition_count: u64,
    /// Number of keyspace operations included in queue transition batches.
    pub transition_operations: u64,
    /// Number of claim transitions completed.
    pub claim_count: u64,
    /// Number of acknowledgement transitions completed.
    pub ack_count: u64,
    /// Number of negative-acknowledgement transitions completed.
    pub nack_count: u64,
    /// Total time spent in claim transitions, in nanoseconds.
    pub claim_duration_ns: u128,
    /// Total time spent in acknowledgement transitions, in nanoseconds.
    pub ack_duration_ns: u128,
    /// Total time spent in negative-acknowledgement transitions, in nanoseconds.
    pub nack_duration_ns: u128,
    /// Total time spent in queue transitions, in nanoseconds.
    pub transition_duration_ns: u128,
    /// Time spent looking up queue records and index entries, in nanoseconds.
    pub lookup_duration_ns: u128,
    /// Time spent seeking the next ordered ready-index entry, in nanoseconds.
    pub ready_index_lookup_duration_ns: u128,
    /// Time spent seeking the next ordered lease-index entry, in nanoseconds.
    pub lease_index_lookup_duration_ns: u128,
    /// Time spent reading a primary queue-job record, in nanoseconds.
    pub queue_record_lookup_duration_ns: u128,
    /// Time spent decoding queue records, in nanoseconds.
    pub deserialization_duration_ns: u128,
    /// Time spent encoding queue records, in nanoseconds.
    pub serialization_duration_ns: u128,
}

/// Selects the durable backend used by a persistent Thingd engine.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PersistentBackend {
    /// The mature C++ RocksDB backend. This remains the default.
    #[default]
    RocksDb,
    /// The experimental Rust-native ThingDB backend.
    ThingDb,
}

impl From<PersistentBackend> for StorageBackend {
    fn from(backend: PersistentBackend) -> Self {
        match backend {
            PersistentBackend::RocksDb => Self::RocksDb,
            PersistentBackend::ThingDb => Self::ThingDb,
        }
    }
}

fn manifest_keyspaces() -> Vec<String> {
    #[cfg(feature = "vectors")]
    let extra = std::iter::once(REQUIRED_VECTOR_KEYSPACE);
    #[cfg(not(feature = "vectors"))]
    let extra = std::iter::empty();

    REQUIRED_KEYSPACES
        .iter()
        .copied()
        .chain(extra)
        .map(str::to_string)
        .collect()
}

fn search_index_compatible(path: &Path) -> Option<bool> {
    let search_dir = path.join("search");
    if !search_dir.exists() {
        return None;
    }
    #[cfg(feature = "search")]
    {
        let Ok(index) = tantivy::Index::open_in_dir(search_dir) else {
            return Some(false);
        };
        let schema = index.schema();
        Some(
            ["doc_key", "collection", "id", "body", "kind"]
                .iter()
                .all(|field| schema.get_field(field).is_ok()),
        )
    }
    #[cfg(not(feature = "search"))]
    {
        Some(false)
    }
}

fn validate_existing_directory(path: &Path) -> ThingdResult<Option<StorageValidationReport>> {
    if !path.exists() {
        return Ok(None);
    }
    if !path.is_dir() {
        return Err(ThingdError::StorageValidation(format!(
            "database path is not a directory: {}",
            path.display()
        )));
    }

    let has_entries = std::fs::read_dir(path)
        .map_err(|error| ThingdError::StorageValidation(error.to_string()))?
        .next()
        .transpose()
        .map_err(|error| ThingdError::StorageValidation(error.to_string()))?
        .is_some();
    if !has_entries {
        return Ok(None);
    }

    let lock_present = path.join(STORAGE_LOCK_FILE).is_file() || path.join("LOCK").is_file();
    let rocksdb_layout = path.join("CURRENT").is_file();
    if rocksdb_layout && !manifest_path_exists(path) {
        return Err(ThingdError::UnsupportedStorageFormat(
            "RocksDB directory is missing the Thingd storage manifest".to_string(),
        ));
    }
    if !lock_present && !rocksdb_layout {
        return Err(ThingdError::StorageValidation(format!(
            "missing required lock file: {}",
            path.join(STORAGE_LOCK_FILE).display()
        )));
    }

    let keyspaces_present = path.join(STORAGE_KEYSPACES_DIR).is_dir() || rocksdb_layout;
    if !keyspaces_present {
        return Err(ThingdError::UnsupportedStorageFormat(format!(
            "missing keyspaces directory: {}",
            path.join(STORAGE_KEYSPACES_DIR).display()
        )));
    }

    let manifest_path = path.join(STORAGE_MANIFEST_FILE);
    if manifest_path.exists() {
        let bytes = std::fs::read(&manifest_path)
            .map_err(|error| ThingdError::StorageValidation(error.to_string()))?;
        let manifest: StorageManifest = serde_json::from_slice(&bytes).map_err(|error| {
            ThingdError::UnsupportedStorageFormat(format!(
                "invalid {}: {error}",
                manifest_path.display()
            ))
        })?;
        if manifest.format_version != STORAGE_FORMAT_VERSION {
            return Err(ThingdError::UnsupportedStorageFormat(format!(
                "expected format version {}, found {}",
                STORAGE_FORMAT_VERSION, manifest.format_version
            )));
        }
        if manifest.contract != STORAGE_CONTRACT {
            return Err(ThingdError::UnsupportedStorageFormat(format!(
                "expected contract {STORAGE_CONTRACT}, found {}",
                manifest.contract
            )));
        }
        for required in manifest_keyspaces() {
            if !manifest.keyspaces.iter().any(|found| found == &required) {
                return Err(ThingdError::UnsupportedStorageFormat(format!(
                    "manifest does not declare keyspace {required}"
                )));
            }
        }
        return Ok(Some(StorageValidationReport {
            format_version: manifest.format_version,
            legacy_manifest: false,
            lock_present,
            keyspaces_present,
            search_index_compatible: search_index_compatible(path),
        }));
    }

    if path.join(STORAGE_KEYSPACES_DIR).is_dir()
        || std::fs::read_dir(path)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "jnl")
            })
    {
        return Err(ThingdError::UnsupportedStorageFormat(
            "legacy storage format is not supported by this runtime; restore it with the archived compatibility release or import a logical export".to_string(),
        ));
    }

    // An otherwise empty directory is a valid new RocksDB destination and
    // receives a manifest during the normal open.
    Ok(Some(StorageValidationReport {
        format_version: STORAGE_FORMAT_VERSION,
        legacy_manifest: true,
        lock_present,
        keyspaces_present,
        search_index_compatible: search_index_compatible(path),
    }))
}

fn validate_thingdb_directory(path: &Path) -> ThingdResult<StorageValidationReport> {
    if !path.is_dir() {
        return Err(ThingdError::StorageValidation(format!(
            "ThingDB path is not a directory: {}",
            path.display()
        )));
    }
    let manifest_path = path.join("MANIFEST.json");
    let bytes = std::fs::read(&manifest_path).map_err(|error| {
        ThingdError::StorageValidation(format!("read {}: {error}", manifest_path.display()))
    })?;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        ThingdError::UnsupportedStorageFormat(format!(
            "invalid ThingDB manifest {}: {error}",
            manifest_path.display()
        ))
    })?;
    let format_version = manifest
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            ThingdError::UnsupportedStorageFormat(
                "ThingDB manifest has no format_version".to_string(),
            )
        })?;
    if format_version != 1 {
        return Err(ThingdError::UnsupportedStorageFormat(format!(
            "unsupported ThingDB format version {format_version}"
        )));
    }
    Ok(StorageValidationReport {
        format_version: u32::try_from(format_version).unwrap_or(u32::MAX),
        legacy_manifest: false,
        lock_present: path.join("LOCK").is_file(),
        keyspaces_present: true,
        search_index_compatible: search_index_compatible(path),
    })
}

fn manifest_path_exists(path: &Path) -> bool {
    path.join(STORAGE_MANIFEST_FILE).is_file()
}

fn write_or_validate_manifest(
    path: &Path,
    existing: Option<&StorageValidationReport>,
    backend: PersistentBackend,
) -> ThingdResult<()> {
    let manifest_path = path.join(STORAGE_MANIFEST_FILE);
    if manifest_path.exists() {
        return Ok(());
    }
    if let Some(report) = existing
        && !report.legacy_manifest
    {
        return Ok(());
    }
    let manifest = StorageManifest {
        format_version: STORAGE_FORMAT_VERSION,
        contract: match backend {
            PersistentBackend::RocksDb => STORAGE_CONTRACT.to_string(),
            PersistentBackend::ThingDb => "thingdb-tantivy-v1".to_string(),
        },
        keyspaces: manifest_keyspaces(),
        search_schema_version: 1,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| ThingdError::StorageValidation(error.to_string()))?;
    std::fs::write(manifest_path, bytes)
        .map_err(|error| ThingdError::StorageValidation(error.to_string()))
}

/// Options used when opening a persistent database.
#[derive(Clone)]
pub struct PersistentOpenOptions {
    /// Durable backend selection. RocksDB remains the default.
    pub backend: PersistentBackend,
    /// Optional authenticated-encryption configuration.
    pub encryption: Option<EncryptionConfig>,
    /// Permit an explicit encrypted-to-plaintext migration when used by
    /// `PersistentEngine::reencrypt_to`. Ignored during normal open.
    pub allow_plaintext_output: bool,
    /// Controls whether the persistent Tantivy index is opened.
    pub search_mode: PersistentSearchMode,
    /// Maximum RocksDB WAL budget before maintenance backpressure applies.
    pub max_journal_bytes: u64,
    /// Maximum records processed by one search-rebuild step.
    pub recovery_batch_size: usize,
    /// Milliseconds to yield between recovery batches.
    pub recovery_pause_ms: u64,
    /// Maximum number of automatic recovery retries.
    pub recovery_max_retries: u64,
    /// Optional resident-memory ceiling for recovery, in bytes.
    pub recovery_memory_limit_bytes: Option<u64>,
    /// Maximum delay before the asynchronous search worker commits pending mutations.
    pub search_commit_interval_ms: u64,
    /// Maximum mutations included in one asynchronous search commit.
    pub search_commit_batch_size: usize,
    /// Maximum distinct document keys retained by the asynchronous search queue.
    pub search_queue_max_keys: usize,
    /// Optional database shadow in background mode.
    #[cfg(feature = "shadow-postgres")]
    pub shadow: Option<ShadowConfig>,
}

/// Provider settings for Thingd's background shadow worker.
///
/// The connection string contains credentials. Keep it in a secret store and
/// never print or serialize this value.
#[cfg(feature = "shadow-postgres")]
#[derive(Clone)]
pub struct ShadowConfig {
    /// Provider selected by the stable shadow configuration contract.
    pub provider: ShadowProviderKind,
    pub(crate) connection_string: String,
    /// Stable identifier for this Thingd database at the selected provider.
    pub instance_id: String,
    /// Delay between worker polls when the journal is caught up.
    pub poll_interval_ms: u64,
    /// Maximum local backlog and remote per-generation journal bytes before checkpointing.
    pub max_backlog_bytes: u64,
}

/// External database adapter selected for a shadow destination.
#[cfg(feature = "shadow-postgres")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ShadowProviderKind {
    /// PostgreSQL shadow storage.
    Postgres,
}

#[cfg(feature = "shadow-postgres")]
impl ShadowProviderKind {
    /// Return the stable configuration spelling for this provider.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
        }
    }
}

#[cfg(feature = "shadow-postgres")]
impl ShadowConfig {
    /// Configure a PostgreSQL shadow for a persistent Thingd database.
    pub fn postgres(connection_string: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            provider: ShadowProviderKind::Postgres,
            connection_string: connection_string.into(),
            instance_id: instance_id.into(),
            poll_interval_ms: 200,
            max_backlog_bytes: 64 * 1024 * 1024,
        }
    }

    /// Configure a provider by its stable SDK and configuration name.
    ///
    /// New providers are registered here and implement the shadow provider
    /// contract without changing the common worker or SDK options.
    pub fn from_provider(
        provider: &str,
        connection_string: impl Into<String>,
        instance_id: impl Into<String>,
    ) -> ThingdResult<Self> {
        match provider {
            "postgres" => Ok(Self::postgres(connection_string, instance_id)),
            _ => Err(ThingdError::InvalidInput(format!(
                "unsupported shadow provider: {provider}"
            ))),
        }
    }

    /// Set the delay between polls when there are no pending journal entries.
    #[must_use]
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: u64) -> Self {
        self.poll_interval_ms = poll_interval_ms.max(10);
        self
    }

    /// Set the maximum local backlog retained while the provider is unavailable.
    #[must_use]
    pub fn with_max_backlog_bytes(mut self, max_backlog_bytes: u64) -> Self {
        self.max_backlog_bytes = max_backlog_bytes.max(1);
        self
    }
}

/// Current lifecycle state for the optional background shadow worker.
#[cfg(feature = "shadow-postgres")]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowState {
    /// No shadow was configured.
    Disabled,
    /// The worker is starting or connecting to the provider.
    Starting,
    /// The worker is transferring a checkpoint or catching up its journal.
    Syncing,
    /// The provider has committed the latest local journal cursor observed.
    Ready,
    /// The provider is unavailable or a retryable operation failed.
    Degraded,
    /// Local journal capacity was exceeded and a fresh generation is needed.
    RebuildRequired,
    /// A non-retryable local/provider state error stopped synchronization.
    Failed,
}

/// Observable status for the optional background shadow worker.
#[cfg(feature = "shadow-postgres")]
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowStatus {
    /// Provider identity used by this local database.
    pub instance_id: Option<String>,
    /// Current worker state.
    pub state: ShadowState,
    /// Last cursor the worker knows the provider committed.
    #[serde(serialize_with = "serialize_shadow_cursor")]
    pub committed_cursor: Option<u64>,
    /// True when the local journal is ahead of the provider or the worker is not ready.
    pub unsynced_tail_at_risk: bool,
    /// A sanitized error summary. It never contains the connection string.
    pub last_error: Option<String>,
}

#[cfg(feature = "shadow-postgres")]
#[allow(clippy::ref_option)]
fn serialize_shadow_cursor<S>(cursor: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match cursor {
        Some(cursor) => serializer.serialize_some(&cursor.to_string()),
        None => serializer.serialize_none(),
    }
}

#[cfg(feature = "shadow-postgres")]
impl Default for ShadowStatus {
    fn default() -> Self {
        Self {
            instance_id: None,
            state: ShadowState::Disabled,
            committed_cursor: None,
            unsynced_tail_at_risk: false,
            last_error: None,
        }
    }
}

impl Default for PersistentOpenOptions {
    fn default() -> Self {
        Self {
            backend: PersistentBackend::default(),
            encryption: None,
            allow_plaintext_output: false,
            search_mode: PersistentSearchMode::Persistent,
            max_journal_bytes: DEFAULT_MAX_JOURNAL_BYTES,
            recovery_batch_size: 32,
            recovery_pause_ms: 50,
            recovery_max_retries: MAX_SEARCH_REBUILD_RETRIES,
            recovery_memory_limit_bytes: None,
            search_commit_interval_ms: DEFAULT_SEARCH_COMMIT_INTERVAL_MS,
            search_commit_batch_size: DEFAULT_SEARCH_COMMIT_BATCH_SIZE,
            search_queue_max_keys: DEFAULT_SEARCH_QUEUE_MAX_KEYS,
            #[cfg(feature = "shadow-postgres")]
            shadow: None,
        }
    }
}

#[cfg(feature = "vectors")]
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredVector {
    collection: String,
    id: String,
    vector: Vec<f32>,
}

#[cfg(feature = "vectors")]
const VECTOR_RECORD_V1: &[u8] = b"TDVEC1\0";

fn value_to_vec(v: Option<Slice>) -> Option<Vec<u8>> {
    v.map(Slice::into_vec)
}

const RAW_QUEUE_ID_PREFIX: &[u8] = b"TDBQID1\0";
const CHANGE_STATE_KEY: &[u8] = b"__thingd:changes:state";

impl PersistentEngine {
    pub(crate) fn change_notifier_handle(&self) -> crate::ChangeNotifier {
        self.change_notifier.clone()
    }

    #[cfg(all(test, feature = "shadow-journal"))]
    pub(crate) fn enable_shadow_journal_for_test(&self) -> ThingdResult<()> {
        self.db.enable_shadow_journal().map_err(Into::into)
    }

    #[cfg(all(test, feature = "shadow-journal"))]
    pub(crate) fn shadow_checkpoint_for_test(&self, path: &Path) -> ThingdResult<u64> {
        self.shadow_checkpoint_to(path)
    }

    #[cfg(all(test, feature = "shadow-journal"))]
    pub(crate) fn shadow_entries_for_test(
        &self,
        after: u64,
    ) -> ThingdResult<Vec<crate::storage_backend::ShadowJournalEntry>> {
        self.db.shadow_entries_for_test(after).map_err(Into::into)
    }

    /// Return the latest observable state of the background PostgreSQL shadow.
    #[cfg(feature = "shadow-postgres")]
    pub fn shadow_status(&self) -> ShadowStatus {
        let mut status = self.shadow_status.lock().map_or_else(
            |_| ShadowStatus {
                instance_id: None,
                state: ShadowState::Failed,
                committed_cursor: None,
                unsynced_tail_at_risk: true,
                last_error: Some("shadow status lock is unavailable".to_string()),
            },
            |status| status.clone(),
        );
        if status.state != ShadowState::Disabled {
            let local_cursor = self.db.shadow_journal_sequence().ok();
            let generation_required = self.db.shadow_generation_required().unwrap_or(true);
            let is_behind = local_cursor.is_none_or(|local_cursor| {
                status
                    .committed_cursor
                    .is_none_or(|cursor| local_cursor > cursor)
            }) || generation_required;
            status.unsynced_tail_at_risk = status.state != ShadowState::Ready || is_behind;
            if status.state == ShadowState::Ready && generation_required {
                status.state = ShadowState::RebuildRequired;
            } else if status.state == ShadowState::Ready && is_behind {
                status.state = ShadowState::Syncing;
            }
        }
        status
    }

    #[cfg(feature = "shadow-postgres")]
    fn start_shadow_worker(&mut self, config: ShadowConfig) -> ThingdResult<()> {
        if self.db.is_in_memory() {
            return Err(ThingdError::Storage(
                "PostgreSQL shadow requires durable Thingd storage".to_string(),
            ));
        }
        if config.instance_id.is_empty() || config.instance_id.len() > 128 {
            return Err(ThingdError::Storage(
                "shadow instance ID must be 1 to 128 bytes".to_string(),
            ));
        }
        self.db
            .enable_shadow_journal_with_limit(config.max_backlog_bytes)?;
        self.shadow_worker = Some(crate::shadow_postgres::spawn_background_worker(
            self.db.clone(),
            self.path.clone(),
            self.backend,
            config,
            Arc::clone(&self.shadow_status),
            Arc::clone(&self.shadow_worker_stop),
        ));
        Ok(())
    }

    #[cfg(feature = "search")]
    const fn should_run_async_search_worker(&self) -> bool {
        self.search_index.is_some()
            && self.search_writer.is_some()
            && self.search_reader.is_some()
            && !matches!(self.search_mode, PersistentSearchMode::PersistentNoRebuild)
            && !self.search_rebuild_required
    }

    #[cfg(feature = "search")]
    fn start_search_worker(&mut self) {
        if self.search_worker_started || !self.should_run_async_search_worker() {
            return;
        }
        let (Some(index), Some(writer), Some(reader)) = (
            self.search_index.clone(),
            self.search_writer.clone(),
            self.search_reader.clone(),
        ) else {
            return;
        };
        let queue = Arc::new(SearchMutationQueue::new(self.search_queue_max_keys));
        self.search_queue = Some(queue.clone());
        self.search_worker_started = true;
        let db = self.db.clone();
        let interval = Duration::from_millis(self.search_commit_interval_ms);
        let batch_size = self.search_commit_batch_size;
        self.search_worker = thread::Builder::new()
            .name("thingd-search-index".to_string())
            .spawn(move || {
                loop {
                    let mutations = queue.take_batch(batch_size, interval);
                    if mutations.is_empty() {
                        if queue.is_shutdown() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    let started = Instant::now();
                    let mutation_count = mutations.len();
                    let result = writer
                        .lock()
                        .map_err(|_| {
                            ThingdError::Storage("search writer lock poisoned".to_string())
                        })
                        .and_then(|mut writer| {
                            for mutation in mutations {
                                Self::apply_search_mutation(&index, &writer, mutation)?;
                            }
                            writer
                                .commit()
                                .map_err(|error| ThingdError::Storage(error.to_string()))
                        });
                    match result {
                        Ok(_) => {
                            if let Ok(reader) = reader.lock() {
                                let _ = reader.reload();
                            }
                            if db.is_in_memory() {
                                db.record_ram_search_index(
                                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                                );
                            }
                            queue.record_commit(started.elapsed(), mutation_count);
                        },
                        Err(error) => {
                            queue.record_error(error.to_string());
                            thread::sleep(Duration::from_millis(100));
                        },
                    }
                }
            })
            .ok();
    }

    #[cfg(feature = "search")]
    fn stop_search_worker(&mut self) {
        if let Some(queue) = self.search_queue.take() {
            queue.shutdown();
        }
        if let Some(worker) = self.search_worker.take() {
            let _ = worker.join();
        }
        self.search_worker_started = false;
    }

    #[cfg(feature = "search")]
    fn apply_search_mutation(
        index: &tantivy::Index,
        writer: &tantivy::IndexWriter<tantivy::TantivyDocument>,
        mutation: SearchIndexMutation,
    ) -> ThingdResult<()> {
        let schema = index.schema();
        let doc_key_field = schema
            .get_field("doc_key")
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let body_field = schema
            .get_field("body")
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let collection_field = schema
            .get_field("collection")
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let id_field = schema
            .get_field("id")
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let kind_field = schema
            .get_field("kind")
            .map_err(|error| ThingdError::Storage(error.to_string()))?;

        match mutation {
            SearchIndexMutation::UpsertObject {
                collection,
                id,
                body,
            } => {
                let doc_key = format!("{collection}/{id}");
                writer.delete_term(tantivy::Term::from_field_text(doc_key_field, &doc_key));
                let mut doc = tantivy::TantivyDocument::new();
                doc.add_text(doc_key_field, doc_key);
                doc.add_text(collection_field, collection);
                doc.add_text(id_field, id);
                doc.add_text(body_field, body);
                doc.add_text(kind_field, "object");
                writer
                    .add_document(doc)
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
            },
            SearchIndexMutation::UpsertEvent {
                stream,
                sequence,
                body,
            } => {
                let doc_key = format!("event:{stream}/{sequence}");
                writer.delete_term(tantivy::Term::from_field_text(doc_key_field, &doc_key));
                let mut doc = tantivy::TantivyDocument::new();
                doc.add_text(doc_key_field, doc_key);
                doc.add_text(collection_field, stream);
                doc.add_text(id_field, sequence.to_string());
                doc.add_text(body_field, body);
                doc.add_text(kind_field, "event");
                writer
                    .add_document(doc)
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
            },
            SearchIndexMutation::DeleteObject { collection, id } => {
                let doc_key = format!("{collection}/{id}");
                let term = tantivy::Term::from_field_text(doc_key_field, &doc_key);
                writer.delete_term(term);
            },
            SearchIndexMutation::DeleteEvent { stream, sequence } => {
                let doc_key = format!("event:{stream}/{sequence}");
                let term = tantivy::Term::from_field_text(doc_key_field, &doc_key);
                writer.delete_term(term);
            },
        }
        Ok(())
    }

    /// Open or create a Persistent database at the given path.
    /// Creates all required keyspaces (partitions) on first open.
    pub fn open(path: impl AsRef<Path>) -> ThingdResult<Self> {
        Self::open_with_options(path, PersistentOpenOptions::default())
    }

    /// Create an in-memory ThingDB engine without touching the filesystem.
    ///
    /// This reuses the persistent semantic storage implementation, but all
    /// primary and derived state lives in process memory and is lost when the
    /// engine is dropped.
    pub fn open_in_memory_with_backend(backend: PersistentBackend) -> ThingdResult<Self> {
        if backend != PersistentBackend::ThingDb {
            return Err(ThingdError::Storage(
                "in-memory PersistentEngine requires the ThingDB backend".to_string(),
            ));
        }
        let options = PersistentOpenOptions {
            backend,
            ..PersistentOpenOptions::default()
        };
        let db = Database::in_memory_thingdb()?;
        Self::open_from_database(PathBuf::new(), options, db, make_codec(None), false, None)
    }

    /// Open a persistent database with explicit options.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: PersistentOpenOptions,
    ) -> ThingdResult<Self> {
        let path = path.as_ref();
        if options.backend == PersistentBackend::ThingDb
            && (path.join("CURRENT").is_file()
                || path.join(STORAGE_MANIFEST_FILE).is_file()
                    && std::fs::read(path.join(STORAGE_MANIFEST_FILE))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<StorageManifest>(&bytes).ok())
                        .is_some_and(|manifest| manifest.contract == STORAGE_CONTRACT))
        {
            return Err(ThingdError::UnsupportedStorageFormat(
                "RocksDB directory cannot be opened as ThingDB; use logical repack".to_string(),
            ));
        }
        let existing = if options.backend == PersistentBackend::RocksDb {
            validate_existing_directory(path)?
        } else {
            None
        };
        let crypto = StorageCrypto::open(path, options.encryption.as_ref())?;
        let codec = make_codec(crypto);
        let encrypted = codec.encrypted();
        let db = Database::builder_with_backend(path, options.backend.into())
            .max_journaling_size(options.max_journal_bytes)
            .open()?;

        Self::open_from_database(path, options, db, codec, encrypted, existing)
    }

    /// Restore an active PostgreSQL shadow into a new local directory and
    /// verify that the recovered store can be opened by this engine.
    #[cfg(feature = "shadow-postgres")]
    pub fn restore_shadow_from_provider(
        provider: &str,
        connection_string: &str,
        instance_id: &str,
        destination: impl AsRef<Path>,
        backend: PersistentBackend,
        encryption: Option<EncryptionConfig>,
    ) -> ThingdResult<u64> {
        match provider {
            "postgres" => Self::restore_shadow_from_postgres(
                connection_string,
                instance_id,
                destination,
                backend,
                encryption,
            ),
            _ => Err(ThingdError::InvalidInput(format!(
                "unsupported shadow provider: {provider}"
            ))),
        }
    }

    /// Restore an active PostgreSQL shadow into a new local directory and
    /// verify that the recovered store can be opened by this engine.
    #[cfg(feature = "shadow-postgres")]
    pub fn restore_shadow_from_postgres(
        connection_string: &str,
        instance_id: &str,
        destination: impl AsRef<Path>,
        backend: PersistentBackend,
        encryption: Option<EncryptionConfig>,
    ) -> ThingdResult<u64> {
        let destination = destination.as_ref();
        if std::fs::symlink_metadata(destination).is_ok() {
            return Err(ThingdError::Storage(
                "restore destination already exists".to_string(),
            ));
        }
        let staging = create_shadow_restore_staging_path(destination)?;
        let run_restore = || -> ThingdResult<u64> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ThingdError::Storage("failed to start shadow restore".to_string()))?;
            runtime.block_on(async {
                let config = ShadowConfig::postgres(connection_string, instance_id);
                let store =
                    crate::shadow_postgres::connect_shadow_restore_provider(&config).await?;
                store.restore_active(&staging, backend).await
            })
        };
        let restored_cursor = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                scope
                    .spawn(run_restore)
                    .join()
                    .map_err(|_| ThingdError::Storage("shadow restore thread panicked".to_string()))
            })?
        } else {
            run_restore()
        };
        let restored_cursor = match restored_cursor {
            Ok(cursor) => cursor,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(error);
            },
        };
        match Self::open_with_options(
            &staging,
            PersistentOpenOptions {
                backend,
                encryption,
                ..PersistentOpenOptions::default()
            },
        ) {
            Ok(engine) => drop(engine),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(error);
            },
        }
        if let Err(error) = publish_shadow_restore(&staging, destination) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
        Ok(restored_cursor)
    }

    fn open_from_database(
        path: impl AsRef<Path>,
        options: PersistentOpenOptions,
        db: Database,
        codec: Box<dyn StorageCodec>,
        encrypted: bool,
        existing: Option<StorageValidationReport>,
    ) -> ThingdResult<Self> {
        let path = path.as_ref();
        let in_memory = db.is_in_memory();
        #[cfg(feature = "shadow-postgres")]
        let shadow_config = options.shadow.clone();

        let objects = db.keyspace("objects", KeyspaceCreateOptions::default)?;
        let events = db.keyspace("events", KeyspaceCreateOptions::default)?;
        let event_meta = db.keyspace("event_meta", KeyspaceCreateOptions::default)?;
        // Use the existing default keyspace so older RocksDB versions can still
        // open the database. The prefix is reserved for the change journal.
        let change_feed = db.keyspace("default", KeyspaceCreateOptions::default)?;
        let change_state: Option<ChangeState> = value_to_vec(change_feed.get(CHANGE_STATE_KEY)?)
            .map(|value| {
                let decoded = codec.decode_value("record", &value)?;
                serde_json::from_slice(&decoded)
                    .map_err(|error| ThingdError::Storage(error.to_string()))
            })
            .transpose()?;
        if let Some(state) = &change_state {
            state.validate(&state.cursor())?;
        }
        let queue_jobs = db.keyspace("queue_jobs", KeyspaceCreateOptions::default)?;
        let ready_jobs = db.keyspace("ready_jobs", KeyspaceCreateOptions::default)?;
        let lease_jobs = db.keyspace(LEASE_KEYSPACE, KeyspaceCreateOptions::default)?;
        let links_by_id = db.keyspace("links_by_id", KeyspaceCreateOptions::default)?;
        let links_from = db.keyspace("links_from", KeyspaceCreateOptions::default)?;
        let links_to = db.keyspace("links_to", KeyspaceCreateOptions::default)?;
        let schemas = db.keyspace("schemas", KeyspaceCreateOptions::default)?;
        let migrations = db.keyspace("migrations", KeyspaceCreateOptions::default)?;
        let indexes = db.keyspace("indexes", KeyspaceCreateOptions::default)?;

        #[cfg(feature = "vectors")]
        let vectors = db.keyspace("vectors", KeyspaceCreateOptions::default)?;

        if !in_memory {
            write_or_validate_manifest(path, existing.as_ref(), options.backend)?;
        }

        let mut next_link_id = 0u64;
        for kv in links_by_id.iter() {
            let (_, value) = guard_data(kv)?;
            let link: Link = {
                let decoded = codec.decode_value("record", &value)?;
                serde_json::from_slice(&decoded).map_err(|e| ThingdError::Storage(e.to_string()))?
            };
            if let Some(id_str) = link.id.strip_prefix("link-")
                && let Ok(id) = id_str.parse::<u64>()
                && id > next_link_id
            {
                next_link_id = id;
            }
        }

        let mut event_seq_counters: HashMap<String, u64> = HashMap::new();
        let mut event_idempotency_keys: HashMap<(String, String), u64> = HashMap::new();
        let mut metadata_loaded = false;
        for kv in event_meta.iter() {
            let (_, value) = guard_data(kv)?;
            let decoded = codec.decode_value("event_metadata", &value)?;
            let metadata: EventMetadata = serde_json::from_slice(&decoded)
                .map_err(|e| ThingdError::Storage(e.to_string()))?;
            metadata_loaded = true;
            let stream = metadata.stream.clone();
            event_seq_counters.insert(stream.clone(), metadata.max_sequence);
            for (idempotency_key, sequence) in metadata.idempotency_keys {
                event_idempotency_keys.insert((stream.clone(), idempotency_key), sequence);
            }
        }

        // Legacy stores do not have event metadata yet. Scan them once and persist
        // the derived counters so later opens do not repeat the full reconstruction.
        if !metadata_loaded {
            for kv in events.iter() {
                let (_, value) = guard_data(kv)?;
                let decoded = codec.decode_value("record", &value)?;
                let event: MemoryEvent = serde_json::from_slice(&decoded)
                    .map_err(|e| ThingdError::Storage(e.to_string()))?;
                let stream = event.stream.clone();
                let seq = event.sequence;
                event_seq_counters
                    .entry(stream.clone())
                    .and_modify(|max| *max = (*max).max(seq))
                    .or_insert(seq);
                if !event.idempotency_key.is_empty() {
                    event_idempotency_keys.insert((stream, event.idempotency_key), seq);
                }
            }
        }

        let (unique_index_values, unique_index_cache_complete) =
            Self::build_unique_index_cache(&objects, &indexes, codec.as_ref())?;

        #[cfg(feature = "search")]
        let (search_index, rebuild_search_index) = if in_memory {
            match options.search_mode {
                PersistentSearchMode::Disabled | PersistentSearchMode::PersistentNoRebuild => {
                    (None, false)
                },
                _ => (Self::create_search_index(true), true),
            }
        } else {
            match options.search_mode {
                PersistentSearchMode::Disabled => (None, false),
                PersistentSearchMode::Persistent | PersistentSearchMode::PersistentAsync
                    if encrypted =>
                {
                    (Self::create_search_index(true), true)
                },
                PersistentSearchMode::PersistentNoRebuild if encrypted => (None, false),
                PersistentSearchMode::Persistent => Self::init_search_index(path, true)?,
                PersistentSearchMode::PersistentRecovery if encrypted => (None, true),
                PersistentSearchMode::PersistentAsync
                | PersistentSearchMode::PersistentRecovery => {
                    let (index, _) = Self::init_search_index(path, false)?;
                    let rebuild = index.is_none();
                    (index, rebuild)
                },
                PersistentSearchMode::PersistentNoRebuild => Self::init_search_index(path, false)?,
            }
        };

        #[cfg(feature = "search")]
        let search_writer = if options.search_mode == PersistentSearchMode::PersistentNoRebuild {
            None
        } else {
            search_index
                .as_ref()
                .map(|index| {
                    index
                        .writer(SEARCH_WRITER_MEMORY_BYTES)
                        .map(|writer| Arc::new(Mutex::new(writer)))
                        .map_err(|error| {
                            ThingdError::Storage(format!("create search writer: {error}"))
                        })
                })
                .transpose()?
        };

        #[cfg(feature = "search")]
        let search_reader = search_index
            .as_ref()
            .map(|index| {
                index
                    .reader()
                    .map(|reader| Arc::new(Mutex::new(reader)))
                    .map_err(|error| ThingdError::Storage(format!("create search reader: {error}")))
            })
            .transpose()?;

        let initial_rebuild_required = {
            #[cfg(feature = "search")]
            {
                rebuild_search_index
            }
            #[cfg(not(feature = "search"))]
            {
                false
            }
        };
        let initial_journal_bytes = db.journal_disk_space().unwrap_or_default();
        let initial_compaction_required =
            options.max_journal_bytes > 0 && initial_journal_bytes >= options.max_journal_bytes;
        let initial_journal_count = db.journal_count() as u64;

        let mut engine = Self {
            db,
            backend: options.backend,
            path: path.to_path_buf(),
            objects,
            events,
            event_meta,
            change_feed,
            change_state,
            change_notifier: crate::ChangeNotifier::default(),
            queue_jobs,
            ready_jobs,
            lease_jobs,
            links_by_id,
            links_from,
            links_to,
            schemas,
            migrations,
            indexes,
            next_link_id: AtomicU64::new(next_link_id + 1),
            event_seq_counters,
            event_idempotency_keys,
            queue_lease_counts: HashMap::new(),
            queue_lease_expirations: HashMap::new(),
            queue_ready_cursors: HashMap::new(),
            index_definitions: Vec::new(),
            unique_index_values,
            unique_index_cache_complete,
            query_index_cache: Mutex::new(HashMap::new()),
            #[cfg(feature = "search")]
            search_index,
            #[cfg(feature = "search")]
            search_writer,
            #[cfg(feature = "search")]
            search_reader,
            #[cfg(feature = "search")]
            search_mode: options.search_mode,
            #[cfg(feature = "search")]
            search_queue: None,
            #[cfg(feature = "search")]
            search_commit_interval_ms: options.search_commit_interval_ms,
            #[cfg(feature = "search")]
            search_commit_batch_size: options.search_commit_batch_size.max(1),
            #[cfg(feature = "search")]
            search_queue_max_keys: options.search_queue_max_keys.max(1),
            #[cfg(feature = "search")]
            search_worker_started: false,
            #[cfg(feature = "search")]
            search_worker: None,
            #[cfg(feature = "search")]
            search_rebuild: None,
            #[cfg(feature = "search")]
            search_rebuild_required: rebuild_search_index,
            #[cfg(feature = "search")]
            search_rebuild_path: None,
            maintenance: StorageMaintenanceStatus {
                state: if initial_rebuild_required {
                    "rebuilding_search".to_string()
                } else if initial_compaction_required {
                    "compacting".to_string()
                } else {
                    "idle".to_string()
                },
                generation: u64::from(initial_rebuild_required),
                retry_count: 0,
                error: None,
                phase: if initial_rebuild_required || initial_compaction_required {
                    "primary"
                } else {
                    "complete"
                }
                .to_string(),
                processed: 0,
                total: 0,
                journal_bytes: initial_journal_bytes,
                journal_count: initial_journal_count,
                journal_limit_bytes: options.max_journal_bytes,
                search_queue_depth: 0,
                search_queue_capacity: options.search_queue_max_keys as u64,
                search_mutations_queued: 0,
                search_mutations_coalesced: 0,
                search_mutations_committed: 0,
                search_last_commit_unix_ms: None,
                search_last_commit_duration_ms: None,
                search_last_error: None,
                search_retry_count: 0,
                search_stale: false,
            },
            queue_diagnostics: QueueDiagnostics::default(),
            queue_claim_mode: QueueClaimMode::Claim,
            recovery_batch_size: options.recovery_batch_size.max(1),
            recovery_pause_ms: options.recovery_pause_ms,
            recovery_max_retries: options.recovery_max_retries,
            recovery_memory_limit_bytes: options.recovery_memory_limit_bytes,
            max_journal_bytes: options.max_journal_bytes,
            #[cfg(feature = "shadow-postgres")]
            shadow_status: Arc::new(Mutex::new(ShadowStatus {
                instance_id: shadow_config
                    .as_ref()
                    .map(|config| config.instance_id.clone()),
                state: if shadow_config.is_some() {
                    ShadowState::Starting
                } else {
                    ShadowState::Disabled
                },
                unsynced_tail_at_risk: shadow_config.is_some(),
                ..ShadowStatus::default()
            })),
            #[cfg(feature = "shadow-postgres")]
            shadow_worker_stop: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "shadow-postgres")]
            shadow_worker: None,
            #[cfg(feature = "vectors")]
            vectors,
            codec,
        };

        engine.index_definitions = engine.load_index_definitions()?;

        if !in_memory {
            engine.rebuild_lease_index()?;
        }

        #[cfg(feature = "search")]
        if engine.should_run_async_search_worker() {
            engine.start_search_worker();
        }

        if !metadata_loaded {
            engine.persist_all_event_metadata()?;
        }

        #[cfg(feature = "search")]
        if rebuild_search_index {
            if matches!(
                options.search_mode,
                PersistentSearchMode::PersistentAsync | PersistentSearchMode::PersistentRecovery
            ) {
                #[cfg(feature = "shadow-postgres")]
                if let Some(config) = shadow_config {
                    engine.start_shadow_worker(config)?;
                }
                return Ok(engine);
            }
            for entry in engine.objects.iter() {
                let (_, value) = guard_data(entry)?;
                let object: MemoryObject = engine.deserialize(&value)?;
                engine.index_object_for_search_with_commit(&object, false);
            }
            for entry in engine.events.iter() {
                let (_, value) = guard_data(entry)?;
                let event: MemoryEvent = engine.deserialize(&value)?;
                engine.index_event_for_search_with_commit(&event, false);
            }
            engine.commit_search_index();
            engine.search_rebuild_required = false;
            engine.maintenance.state = "idle".to_string();
            if !in_memory {
                let _ = std::fs::remove_file(path.join(".thingd-search-rebuild"));
            }
        }

        #[cfg(feature = "search")]
        engine.start_search_worker();

        #[cfg(feature = "shadow-postgres")]
        if let Some(config) = shadow_config {
            engine.start_shadow_worker(config)?;
        }

        Ok(engine)
    }

    fn rebuild_lease_index(&mut self) -> ThingdResult<()> {
        let mut batch = self.db.batch();
        let mut lease_counts = HashMap::new();
        let mut lease_expirations: HashMap<String, BTreeMap<i64, usize>> = HashMap::new();
        for entry in self.lease_jobs.iter() {
            let (key, _) = guard_data(entry)?;
            batch.remove(&self.lease_jobs, key);
        }
        for entry in self.queue_jobs.iter() {
            let (_, value) = guard_data(entry)?;
            let job: QueueJob = self.deserialize(&value)?;
            if job.status == QueueJobStatus::Leased
                && let Some(expires_at_ms) = job.lease_expires_at_ms
            {
                let key = self.make_lease_key(&job.queue, expires_at_ms, &job.id);
                let data = self.encode_queue_id(&job.id)?;
                batch.insert(&self.lease_jobs, key, data);
                *lease_counts.entry(job.queue.clone()).or_insert(0_usize) += 1;
                *lease_expirations
                    .entry(job.queue)
                    .or_default()
                    .entry(expires_at_ms)
                    .or_default() += 1;
            }
        }
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.queue_lease_counts = lease_counts;
        self.queue_lease_expirations = lease_expirations;
        Ok(())
    }

    /// Return whether this engine needs an asynchronous derived-index rebuild.
    #[cfg(feature = "search")]
    pub fn search_rebuild_required(&self) -> bool {
        self.search_rebuild_required
            || self
                .search_queue
                .as_ref()
                .is_some_and(|queue| queue.is_stale())
    }

    /// Return the current storage maintenance state.
    pub fn storage_maintenance_status(&self) -> StorageMaintenanceStatus {
        let mut status = self.maintenance.clone();
        status.journal_bytes = self.journal_bytes();
        status.journal_count = self.journal_count();
        status.journal_limit_bytes = self.max_journal_bytes;
        #[cfg(feature = "search")]
        if let Some(queue) = &self.search_queue {
            let snapshot = queue.snapshot();
            status.search_queue_depth = queue.depth() as u64;
            status.search_queue_capacity = queue.max_keys as u64;
            status.search_mutations_queued = snapshot.queued;
            status.search_mutations_coalesced = snapshot.coalesced;
            status.search_mutations_committed = snapshot.committed;
            status.search_last_commit_unix_ms = snapshot.last_commit_unix_ms;
            status.search_last_commit_duration_ms = snapshot.last_commit_duration_ms;
            status.search_last_error = snapshot.last_error;
            status.search_retry_count = snapshot.retry_count;
            status.search_stale = snapshot.stale;
        }
        #[cfg(feature = "search")]
        if let Some(progress) = &self.search_rebuild {
            status.phase = match &progress.phase {
                SearchRebuildPhase::Objects | SearchRebuildPhase::Events => "search",
                SearchRebuildPhase::Replay => "search-replay",
            }
            .to_string();
            status.processed = progress.processed;
            status.total = progress.total;
        }
        status
    }

    /// Request durable maintenance when the journal is at or above its
    /// configured ceiling. The hosting server starts its bounded recovery
    /// worker after this transition; callers must continue rejecting writes
    /// until that worker reports the store idle again.
    pub fn request_storage_recovery(&mut self) -> bool {
        if self.db.is_in_memory()
            || self.max_journal_bytes == 0
            || self.maintenance.state != "idle"
            || self.journal_bytes() < self.max_journal_bytes
        {
            return false;
        }

        self.maintenance.state = "compacting".to_string();
        self.maintenance.phase = "primary".to_string();
        self.maintenance.processed = 0;
        self.maintenance.total = 0;
        self.maintenance.error = None;
        self.maintenance.generation = self.maintenance.generation.saturating_add(1);
        true
    }

    /// Return bounded queue-index diagnostics.
    pub fn queue_diagnostics(&self) -> QueueDiagnostics {
        self.queue_diagnostics.clone()
    }

    /// Return the bounded recovery work budget.
    pub const fn recovery_budget(&self) -> crate::RecoveryBudget {
        crate::RecoveryBudget {
            batch_size: self.recovery_batch_size,
            pause_ms: self.recovery_pause_ms,
            max_retries: self.recovery_max_retries,
            memory_limit_bytes: self.recovery_memory_limit_bytes,
        }
    }

    /// Fail recovery closed with an operator-visible error.
    pub fn fail_storage_recovery(&mut self, message: String) {
        self.maintenance.state = "failed".to_string();
        self.maintenance.error = Some(message);
    }

    /// Return current RocksDB WAL bytes.
    pub fn journal_bytes(&self) -> u64 {
        self.db.journal_disk_space().unwrap_or_default()
    }

    /// Return the number of RocksDB WAL files retained by the database.
    pub fn journal_count(&self) -> u64 {
        self.db.journal_count() as u64
    }

    /// Return whether this engine stores all state in process memory.
    pub fn is_in_memory(&self) -> bool {
        self.db.is_in_memory()
    }

    /// Return ThingDB WAL timings and recovery diagnostics when ThingDB is active.
    pub fn wal_diagnostics(&self) -> ThingdResult<Option<thingdb::WalDiagnostics>> {
        self.db
            .wal_diagnostics()
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    /// Return RAM-only ThingDB lookup and pipeline diagnostics.
    pub fn ram_diagnostics(&self) -> ThingdResult<Option<thingdb::RamDiagnostics>> {
        if !self.is_in_memory() {
            return Ok(None);
        }
        self.db
            .ram_diagnostics()
            .map(Some)
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    /// Persist and compact every primary keyspace.
    pub fn compact_storage(&mut self) -> ThingdResult<()> {
        if self.db.is_in_memory() {
            return Err(ThingdError::Storage(
                "in-memory ThingDB does not support persistence or compaction".to_string(),
            ));
        }
        self.maintenance.state = "compacting".to_string();
        self.maintenance.phase = "primary".to_string();
        self.maintenance.processed = 0;
        self.maintenance.total = 0;
        self.maintenance.error = None;
        let result: ThingdResult<()> = (|| {
            self.db
                .persist(PersistMode::SyncAll)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            for keyspace in [
                &self.objects,
                &self.events,
                &self.event_meta,
                &self.change_feed,
                &self.queue_jobs,
                &self.ready_jobs,
                &self.lease_jobs,
                &self.links_by_id,
                &self.links_from,
                &self.links_to,
                &self.schemas,
                &self.migrations,
                &self.indexes,
            ] {
                keyspace
                    .major_compact()
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
            }
            #[cfg(feature = "vectors")]
            self.vectors
                .major_compact()
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            self.db
                .persist(PersistMode::SyncAll)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                if self.needs_search_rebuild() {
                    self.maintenance.state = "rebuilding_search".to_string();
                    self.maintenance.phase = "search".to_string();
                } else {
                    self.maintenance.state = "idle".to_string();
                    self.maintenance.phase = "complete".to_string();
                }
                Ok(())
            },
            Err(error) => {
                self.maintenance.state = "failed".to_string();
                self.maintenance.phase = "failed".to_string();
                self.maintenance.error = Some(error.to_string());
                Err(error)
            },
        }
    }

    #[cfg(feature = "search")]
    const fn needs_search_rebuild(&self) -> bool {
        self.search_rebuild_required
    }

    #[cfg(not(feature = "search"))]
    const fn needs_search_rebuild(&self) -> bool {
        false
    }

    /// Return the current asynchronous search rebuild status, if one is active
    /// or has failed.
    #[cfg(feature = "search")]
    pub fn search_rebuild_status(&self) -> Option<SearchRebuildStatus> {
        let progress = self.search_rebuild.as_ref()?;
        Some(SearchRebuildStatus {
            state: if progress.error.is_some() || self.maintenance.state == "degraded" {
                "degraded".to_string()
            } else {
                "rebuilding".to_string()
            },
            processed: progress.processed,
            total: progress.total,
            generation: progress.generation,
            error: progress.error.clone(),
        })
    }

    /// Process one bounded batch of an asynchronous search rebuild.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the derived index cannot be created,
    /// opened, read, or committed.
    #[cfg(feature = "search")]
    pub fn search_rebuild_step(&mut self, batch_size: usize) -> ThingdResult<bool> {
        if self
            .search_queue
            .as_ref()
            .is_some_and(|queue| queue.is_stale())
            && self.search_rebuild.is_none()
        {
            self.search_rebuild_required = true;
            self.stop_search_worker();
            self.search_writer = None;
            self.search_reader = None;
            self.search_index = None;
        }
        if !self.search_rebuild_required {
            return Ok(true);
        }
        if let Some(progress) = self.search_rebuild.as_ref()
            && (progress.error.is_some() || progress.replay_overflow)
        {
            if progress.replay_overflow {
                self.maintenance.state = "degraded".to_string();
            }
            return Ok(false);
        }

        if self.search_rebuild.is_none() {
            if self.search_index.is_none() {
                let in_memory = self.is_in_memory();
                let (index, rebuild_path) = if in_memory {
                    (Self::create_search_index(true), None)
                } else {
                    let generation = self.maintenance.generation.max(1);
                    let rebuild_path = if self.codec.encrypted() {
                        None
                    } else {
                        let path = self.path.join(format!(".search-rebuild-{generation}"));
                        if path.exists() {
                            std::fs::remove_dir_all(&path).map_err(|error| {
                                ThingdError::Storage(format!(
                                    "remove stale search generation: {error}"
                                ))
                            })?;
                        }
                        Some(path)
                    };
                    let index = match rebuild_path.as_ref() {
                        Some(path) => Some(Self::create_search_index_at(path)?),
                        None => Self::init_search_index(&self.path, true)?.0,
                    };
                    (index, rebuild_path)
                };
                self.search_index = index;
                self.search_rebuild_path = rebuild_path;
                if !in_memory {
                    std::fs::write(
                        self.path.join(".thingd-search-rebuild"),
                        self.maintenance.generation.max(1).to_string(),
                    )
                    .map_err(|error| {
                        ThingdError::Storage(format!("write search rebuild marker: {error}"))
                    })?;
                }
                self.search_writer = self
                    .search_index
                    .as_ref()
                    .map(|index| {
                        index
                            .writer(SEARCH_WRITER_MEMORY_BYTES)
                            .map(|writer| Arc::new(Mutex::new(writer)))
                            .map_err(|error| {
                                ThingdError::Storage(format!("create search writer: {error}"))
                            })
                    })
                    .transpose()?;
                self.search_reader = self
                    .search_index
                    .as_ref()
                    .map(|index| {
                        index
                            .reader()
                            .map(|reader| Arc::new(Mutex::new(reader)))
                            .map_err(|error| {
                                ThingdError::Storage(format!("create search reader: {error}"))
                            })
                    })
                    .transpose()?;
            }
            self.search_rebuild = Some(SearchRebuildProgress {
                generation: self.maintenance.generation.max(1),
                phase: SearchRebuildPhase::Objects,
                object_cursor: None,
                event_cursor: None,
                processed: 0,
                total: self.objects.iter().count() as u64 + self.events.iter().count() as u64,
                replay: HashMap::new(),
                replay_overflow: false,
                error: None,
            });
        }

        let Some(mut progress) = self.search_rebuild.take() else {
            return Err(ThingdError::Storage(
                "search rebuild state was not initialized".to_string(),
            ));
        };
        let batch_size = batch_size.max(1);
        let result: ThingdResult<bool> = (|| {
            match progress.phase {
                SearchRebuildPhase::Objects => {
                    let items = match progress.object_cursor.as_ref() {
                        Some(cursor) => self
                            .objects
                            .range::<&[u8], _>((Excluded(cursor.as_slice()), Unbounded::<&[u8]>))
                            .take(batch_size)
                            .collect::<Vec<_>>(),
                        None => self.objects.iter().take(batch_size).collect::<Vec<_>>(),
                    };
                    let mut last_key = None;
                    for entry in items {
                        let (key, value) = guard_data(entry)?;
                        let object: MemoryObject = self.deserialize(&value)?;
                        self.index_object_for_search_with_commit(&object, false);
                        last_key = Some(key);
                        progress.processed += 1;
                    }
                    progress.object_cursor = last_key;
                    let objects_exhausted = progress.object_cursor.as_ref().is_none_or(|cursor| {
                        self.objects
                            .range::<&[u8], _>((Excluded(cursor.as_slice()), Unbounded::<&[u8]>))
                            .next()
                            .is_none()
                    });
                    if objects_exhausted {
                        progress.phase = SearchRebuildPhase::Events;
                    }
                },
                SearchRebuildPhase::Events => {
                    let items = match progress.event_cursor.as_ref() {
                        Some(cursor) => self
                            .events
                            .range::<&[u8], _>((Excluded(cursor.as_slice()), Unbounded::<&[u8]>))
                            .take(batch_size)
                            .collect::<Vec<_>>(),
                        None => self.events.iter().take(batch_size).collect::<Vec<_>>(),
                    };
                    let mut last_key = None;
                    for entry in items {
                        let (key, value) = guard_data(entry)?;
                        let event: MemoryEvent = self.deserialize(&value)?;
                        self.index_event_for_search_with_commit(&event, false);
                        last_key = Some(key);
                        progress.processed += 1;
                    }
                    progress.event_cursor = last_key;
                    let events_exhausted = progress.event_cursor.as_ref().is_none_or(|cursor| {
                        self.events
                            .range::<&[u8], _>((Excluded(cursor.as_slice()), Unbounded::<&[u8]>))
                            .next()
                            .is_none()
                    });
                    if events_exhausted {
                        progress.phase = SearchRebuildPhase::Replay;
                    }
                },
                SearchRebuildPhase::Replay => {
                    if progress.replay_overflow {
                        progress.error = Some(format!(
                            "search rebuild mutation replay exceeded {SEARCH_REBUILD_REPLAY_LIMIT} keys"
                        ));
                        self.maintenance.state = "degraded".to_string();
                        self.maintenance.phase = "search-replay".to_string();
                        self.maintenance.retry_count =
                            self.maintenance.retry_count.saturating_add(1);
                        return Ok(false);
                    }
                    let replay = std::mem::take(&mut progress.replay);
                    for (key, mutation) in replay {
                        self.replay_search_mutation(&key, mutation)?;
                    }
                    self.commit_search_index();
                    if self.is_in_memory() {
                        self.search_rebuild_path = None;
                    } else {
                        self.promote_search_generation()?;
                    }
                    self.search_rebuild_required = false;
                    self.search_rebuild = None;
                    self.start_search_worker();
                    if !self.is_in_memory() {
                        let _ = std::fs::remove_file(self.path.join(".thingd-search-rebuild"));
                    }
                    self.maintenance.generation = self.maintenance.generation.saturating_add(1);
                    self.maintenance.state = "idle".to_string();
                    self.maintenance.phase = "complete".to_string();
                    return Ok(true);
                },
            }
            self.commit_search_index();
            Ok(false)
        })();

        match result {
            Ok(done) => {
                if !done {
                    self.search_rebuild = Some(progress);
                }
                Ok(done)
            },
            Err(error) => {
                progress.error = Some(error.to_string());
                self.maintenance.state = "failed".to_string();
                self.maintenance.phase = "failed".to_string();
                self.search_rebuild = Some(progress);
                Err(error)
            },
        }
    }

    /// Reset a degraded rebuild for one bounded retry generation.
    #[cfg(feature = "search")]
    pub fn retry_search_rebuild(&mut self) -> bool {
        if self.maintenance.state != "degraded"
            || self.maintenance.retry_count >= self.recovery_max_retries
        {
            return false;
        }
        self.stop_search_worker();
        self.search_writer = None;
        self.search_reader = None;
        self.search_index = None;
        let _ = std::fs::remove_dir_all(self.path.join("search"));
        if let Some(path) = self.search_rebuild_path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
        let _ = std::fs::remove_file(self.path.join(".thingd-search-rebuild"));
        self.search_rebuild = None;
        self.search_rebuild_required = true;
        self.maintenance.generation = self.maintenance.generation.saturating_add(1);
        self.maintenance.state = "rebuilding_search".to_string();
        self.maintenance.phase = "search".to_string();
        self.maintenance.error = None;
        true
    }

    #[cfg(not(feature = "search"))]
    pub fn retry_search_rebuild(&mut self) -> bool {
        false
    }

    /// Validate a native storage directory without opening RocksDB or mutating files.
    pub fn validate_path(path: impl AsRef<Path>) -> ThingdResult<StorageValidationReport> {
        Self::validate_path_with_backend(path, PersistentBackend::RocksDb)
    }

    /// Validate a durable directory using an explicit backend format.
    pub fn validate_path_with_backend(
        path: impl AsRef<Path>,
        backend: PersistentBackend,
    ) -> ThingdResult<StorageValidationReport> {
        let path = path.as_ref();
        if backend == PersistentBackend::ThingDb {
            return validate_thingdb_directory(path);
        }
        validate_existing_directory(path)?.ok_or_else(|| {
            ThingdError::StorageValidation("database directory does not exist yet".to_string())
        })
    }

    /// Persist all pending RocksDB WAL state before an offline directory copy.
    pub fn checkpoint(&self) -> ThingdResult<()> {
        self.db
            .persist(PersistMode::SyncAll)
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    /// Create a consistent physical snapshot of this open persistent store.
    ///
    /// The destination must not exist. RocksDB uses its checkpoint API.
    /// Shadow-enabled ThingDB persists and
    /// copies its on-disk files while engine batches are paused. Thingd's
    /// storage and encryption markers are copied alongside them. The Tantivy
    /// search index is derived state and is rebuilt when the destination opens.
    pub fn backup_to(&self, destination: impl AsRef<Path>) -> ThingdResult<()> {
        self.backup_to_inner(destination).map(|_| ())
    }

    #[cfg(feature = "shadow-journal")]
    #[allow(dead_code)]
    pub(crate) fn shadow_checkpoint_to(&self, destination: impl AsRef<Path>) -> ThingdResult<u64> {
        self.db.enable_shadow_journal()?;
        self.backup_to_inner(destination)?.ok_or_else(|| {
            ThingdError::Storage("shadow checkpoint did not capture a journal cursor".to_string())
        })
    }

    fn backup_to_inner(&self, destination: impl AsRef<Path>) -> ThingdResult<Option<u64>> {
        if self.db.is_in_memory() {
            return Err(ThingdError::Storage(
                "physical backup is only supported for durable storage".to_string(),
            ));
        }

        let requested_destination = destination.as_ref();
        if requested_destination.exists() {
            return Err(ThingdError::Storage(format!(
                "backup destination already exists: {}",
                requested_destination.display()
            )));
        }
        if let Some(parent) = requested_destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
        }
        let destination_name = requested_destination.file_name().ok_or_else(|| {
            ThingdError::Storage("backup destination must name a directory".to_string())
        })?;
        let destination_parent = requested_destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let destination = std::fs::canonicalize(destination_parent)
            .map_err(|error| ThingdError::Storage(error.to_string()))?
            .join(destination_name);
        let source = std::fs::canonicalize(&self.path)
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        if destination.starts_with(source) {
            return Err(ThingdError::Storage(
                "backup destination must not be inside the source database".to_string(),
            ));
        }

        let result = (|| {
            let checkpoint_cursor = self
                .db
                .checkpoint_to(&destination)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            for marker in [
                STORAGE_MANIFEST_FILE,
                ".thingd-encryption",
                ".thingd-encryption-check",
            ] {
                let source = self.path.join(marker);
                if source.is_file() {
                    std::fs::copy(&source, destination.join(marker))
                        .map_err(|error| ThingdError::Storage(error.to_string()))?;
                }
            }
            Ok(checkpoint_cursor)
        })();

        if result.is_err() {
            let _ = std::fs::remove_dir_all(destination);
        }
        result
    }

    /// Re-encrypt a database into a new destination without modifying the source.
    ///
    /// The destination must not already exist. This operation is intended for
    /// offline migration and key rotation; it never changes a key implicitly.
    #[allow(clippy::items_after_statements)]
    pub fn reencrypt_to(
        source_path: impl AsRef<Path>,
        destination_path: impl AsRef<Path>,
        source_options: PersistentOpenOptions,
        destination_options: PersistentOpenOptions,
    ) -> ThingdResult<()> {
        let source_path = source_path.as_ref();
        let destination_path = destination_path.as_ref();
        if source_path == destination_path {
            return Err(ThingdError::EncryptionMigration(
                "source and destination paths must differ".to_string(),
            ));
        }
        if destination_path.exists() {
            return Err(ThingdError::EncryptionMigration(
                "destination already exists".to_string(),
            ));
        }

        if source_options.encryption.is_some()
            && destination_options.encryption.is_none()
            && !destination_options.allow_plaintext_output
        {
            return Err(ThingdError::EncryptionMigration(
                "encrypted-to-plaintext migration requires explicit opt-in".to_string(),
            ));
        }

        let result = (|| {
            let source = Self::open_with_options(source_path, source_options)?;
            let mut destination = Self::open_with_options(destination_path, destination_options)?;

            for entry in source.objects.iter() {
                let (_, value) = guard_data(entry)?;
                let object: MemoryObject = source.deserialize(&value)?;
                let key = destination.make_object_key(&object.key.collection, &object.key.id);
                let data = destination.serialize(&object)?;
                destination.objects.insert(&key, &data)?;
                #[cfg(feature = "vectors")]
                if let Some(vector) = object.vector {
                    let vkey = destination.make_vector_key(&object.key.collection, &object.key.id);
                    let vdata = destination.serialize(&StoredVector {
                        collection: object.key.collection.clone(),
                        id: object.key.id.clone(),
                        vector,
                    })?;
                    destination.vectors.insert(&vkey, &vdata)?;
                }
            }

            for entry in source.events.iter() {
                let (_, value) = guard_data(entry)?;
                let event: MemoryEvent = source.deserialize(&value)?;
                let key = destination.make_event_key(&event.stream, event.sequence);
                let data = destination.serialize(&event)?;
                destination.events.insert(&key, &data)?;
            }

            if let Some(state) = &source.change_state {
                let mut batch = destination.db.batch();
                for position in (state.floor..state.head).map(|position| position + 1) {
                    let key = Self::change_group_key(position);
                    let value = value_to_vec(source.change_feed.get(&key)?).ok_or_else(|| {
                        ThingdError::Storage("missing retained change group".into())
                    })?;
                    let group: ChangeGroup = source.deserialize(&value)?;
                    batch.insert_owned(
                        &destination.change_feed,
                        key,
                        destination.serialize(&group)?,
                    );
                }
                batch.insert(
                    &destination.change_feed,
                    CHANGE_STATE_KEY,
                    destination.serialize(state)?,
                );
                batch
                    .commit()
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                destination.change_state = Some(state.clone());
            }

            for entry in source.schemas.iter() {
                let (_, value) = guard_data(entry)?;
                let schema: StoredSchema = source.deserialize(&value)?;
                let key = destination.make_schema_key();
                destination
                    .schemas
                    .insert(key, destination.serialize(&schema)?)?;
            }

            for entry in source.migrations.iter() {
                let (_, value) = guard_data(entry)?;
                let migration: MigrationRecord = source.deserialize(&value)?;
                destination.migrations.insert(
                    destination.make_migration_key(&migration.id),
                    destination.serialize(&migration)?,
                )?;
            }

            for entry in source.indexes.iter() {
                let (_, value) = guard_data(entry)?;
                let index: IndexDefinition = source.deserialize(&value)?;
                destination.indexes.insert(
                    destination.make_index_key(&index.collection, &index.field),
                    destination.serialize(&index)?,
                )?;
            }

            for entry in source.queue_jobs.iter() {
                let (_, value) = guard_data(entry)?;
                let job: QueueJob = source.deserialize(&value)?;
                let key = destination.make_queue_key(&job.queue, &job.id);
                let data = destination.serialize(&job)?;
                destination.queue_jobs.insert(&key, &data)?;
                if job.status == QueueJobStatus::Ready {
                    let ready_key = destination.make_ready_key(
                        &job.queue,
                        job.priority,
                        &job.created_at,
                        &job.id,
                    );
                    let ready_data = destination.encode_queue_id(&job.id)?;
                    destination.ready_jobs.insert(&ready_key, &ready_data)?;
                } else if job.status == QueueJobStatus::Leased
                    && let Some(expires_at_ms) = job.lease_expires_at_ms
                {
                    let lease_key = destination.make_lease_key(&job.queue, expires_at_ms, &job.id);
                    let lease_data = destination.encode_queue_id(&job.id)?;
                    destination.lease_jobs.insert(&lease_key, &lease_data)?;
                    destination.apply_queue_lease_delta(&job.queue, 0, 1);
                    destination.apply_queue_lease_expiration_delta(
                        &job.queue,
                        &[],
                        &[expires_at_ms],
                    );
                }
            }

            #[cfg(feature = "vectors")]
            for entry in source.vectors.iter() {
                let (physical_key, value) = guard_data(entry)?;
                let vector = source.decode_vector_record(&value, &physical_key, "")?;
                let key = destination.make_vector_key(&vector.collection, &vector.id);
                let data = destination.encode_vector_record(
                    &vector.collection,
                    &vector.id,
                    &vector.vector,
                )?;
                destination.vectors.insert(&key, &data)?;
            }

            for entry in source.links_by_id.iter() {
                let (_, value) = guard_data(entry)?;
                let link: Link = source.deserialize(&value)?;
                let data = destination.serialize(&link)?;
                let index_data = destination.serialize(&link.id)?;
                destination
                    .links_by_id
                    .insert(destination.make_link_id_key(&link.id), &data)?;
                destination.links_from.insert(
                    destination.make_link_from_key(&link.from_ref, &link.link_type, &link.id),
                    &index_data,
                )?;
                destination.links_to.insert(
                    destination.make_link_to_key(&link.to_ref, &link.link_type, &link.id),
                    &index_data,
                )?;
            }

            destination
                .db
                .persist(PersistMode::SyncAll)
                .map_err(ThingdError::from)
        })();

        if result.is_err() {
            let _ = std::fs::remove_dir_all(destination_path);
        }
        result.map_err(|error: ThingdError| {
            ThingdError::EncryptionMigration(format!("logical database copy failed: {error}"))
        })
    }

    /// Repack a persistent database into a fresh native directory.
    ///
    /// Repacking is an explicit logical migration. It preserves primary
    /// records and their assigned identifiers, versions, sequences, queue
    /// state, links, schemas, migrations, and vectors while discarding journal
    /// history and derived search state.
    pub fn repack_to(
        source_path: impl AsRef<Path>,
        destination_path: impl AsRef<Path>,
        encryption: Option<EncryptionConfig>,
    ) -> ThingdResult<()> {
        Self::repack_to_with_backends(
            source_path,
            destination_path,
            PersistentBackend::RocksDb,
            PersistentBackend::RocksDb,
            encryption,
        )
    }

    /// Repack between explicit durable backends without modifying the source.
    pub fn repack_to_with_backends(
        source_path: impl AsRef<Path>,
        destination_path: impl AsRef<Path>,
        source_backend: PersistentBackend,
        destination_backend: PersistentBackend,
        encryption: Option<EncryptionConfig>,
    ) -> ThingdResult<()> {
        let source_path = source_path.as_ref();
        let destination_path = destination_path.as_ref();
        if source_path == destination_path {
            return Err(ThingdError::InvalidInput(
                "source and destination paths must differ".to_string(),
            ));
        }
        if destination_path.exists() {
            return Err(ThingdError::Conflict(
                "repack destination already exists".to_string(),
            ));
        }
        let parent = destination_path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|error| ThingdError::Storage(format!("create repack parent: {error}")))?;
        let temp_path = parent.join(format!(
            ".{}.repack-{}",
            destination_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("thingd"),
            std::process::id()
        ));
        if temp_path.exists() {
            return Err(ThingdError::Conflict(
                "repack temporary destination already exists".to_string(),
            ));
        }

        let source_options = PersistentOpenOptions {
            backend: source_backend,
            encryption,
            search_mode: PersistentSearchMode::Disabled,
            ..PersistentOpenOptions::default()
        };
        let destination_options = PersistentOpenOptions {
            backend: destination_backend,
            encryption: source_options.encryption.clone(),
            search_mode: PersistentSearchMode::Disabled,
            ..PersistentOpenOptions::default()
        };
        let result =
            Self::reencrypt_to(source_path, &temp_path, source_options, destination_options)
                .and_then(|()| {
                    Self::validate_path_with_backend(&temp_path, destination_backend)?;
                    std::fs::rename(&temp_path, destination_path).map_err(|error| {
                        ThingdError::Storage(format!("promote repacked database: {error}"))
                    })
                });
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&temp_path);
        }
        result
    }

    #[cfg(feature = "search")]
    fn search_schema() -> tantivy::schema::Schema {
        let mut schema_builder = tantivy::schema::Schema::builder();
        schema_builder.add_text_field("doc_key", tantivy::schema::STRING | tantivy::schema::STORED);
        schema_builder.add_text_field(
            "collection",
            tantivy::schema::STRING | tantivy::schema::STORED,
        );
        schema_builder.add_text_field("id", tantivy::schema::STRING | tantivy::schema::STORED);
        schema_builder.add_text_field("body", tantivy::schema::TEXT | tantivy::schema::STORED);
        schema_builder.add_text_field("kind", tantivy::schema::STRING | tantivy::schema::STORED);
        schema_builder.build()
    }

    #[cfg(feature = "search")]
    fn create_search_index(in_memory: bool) -> Option<tantivy::Index> {
        let schema = Self::search_schema();
        if in_memory {
            Some(tantivy::Index::create_in_ram(schema))
        } else {
            None
        }
    }

    #[cfg(feature = "search")]
    fn init_search_index(
        path: &Path,
        rebuild_incompatible: bool,
    ) -> ThingdResult<(Option<tantivy::Index>, bool)> {
        let search_dir = path.join("search");
        let marker_path = path.join(".thingd-search-rebuild");
        let rebuild_marker_present = marker_path.exists();

        if rebuild_marker_present && !rebuild_incompatible {
            return Ok((None, true));
        }
        if rebuild_marker_present && rebuild_incompatible && search_dir.exists() {
            std::fs::remove_dir_all(&search_dir).map_err(|error| {
                ThingdError::Storage(format!("discard stale search index: {error}"))
            })?;
        } else if rebuild_incompatible && !rebuild_marker_present {
            let _ = std::fs::remove_file(&marker_path);
        }

        // A Tantivy index is derived state. If an older SDK wrote an
        // incompatible schema (for example without `doc_key`), discard only
        // that derived directory and rebuild it from durable records. Never let
        // a schema mismatch panic or make the primary database unreadable.
        if let Ok(index) = tantivy::Index::open_in_dir(&search_dir)
            && Self::search_schema_is_compatible(&index.schema())
        {
            return Ok((Some(index), false));
        }

        if !rebuild_incompatible {
            return Ok((None, false));
        }

        if search_dir.exists() {
            std::fs::remove_dir_all(&search_dir)
                .map_err(|e| ThingdError::Storage(format!("replace legacy search index: {e}")))?;
        }
        std::fs::create_dir_all(&search_dir)
            .map_err(|e| ThingdError::Storage(format!("recreate search directory: {e}")))?;

        let schema = Self::search_schema();

        let index = tantivy::Index::create_in_dir(&search_dir, schema)
            .map_err(|e| ThingdError::Storage(format!("create search index: {e}")))?;
        Ok((Some(index), true))
    }

    #[cfg(feature = "search")]
    fn create_search_index_at(path: &Path) -> ThingdResult<tantivy::Index> {
        std::fs::create_dir_all(path)
            .map_err(|error| ThingdError::Storage(format!("create search directory: {error}")))?;
        tantivy::Index::create_in_dir(path, Self::search_schema())
            .map_err(|error| ThingdError::Storage(format!("create search index: {error}")))
    }

    #[cfg(feature = "search")]
    fn promote_search_generation(&mut self) -> ThingdResult<()> {
        let Some(rebuild_path) = self.search_rebuild_path.take() else {
            return Ok(());
        };
        self.stop_search_worker();
        self.search_writer = None;
        self.search_reader = None;
        self.search_index = None;

        let target = self.path.join("search");
        let previous = self.path.join(".search-previous");
        if previous.exists() {
            std::fs::remove_dir_all(&previous).map_err(|error| {
                ThingdError::Storage(format!("remove previous search generation: {error}"))
            })?;
        }
        if target.exists() {
            std::fs::rename(&target, &previous).map_err(|error| {
                ThingdError::Storage(format!("stage previous search generation: {error}"))
            })?;
        }
        std::fs::rename(&rebuild_path, &target)
            .map_err(|error| ThingdError::Storage(format!("promote search generation: {error}")))?;
        if previous.exists() {
            std::fs::remove_dir_all(&previous).map_err(|error| {
                ThingdError::Storage(format!("remove previous search generation: {error}"))
            })?;
        }
        let index = tantivy::Index::open_in_dir(&target).map_err(|error| {
            ThingdError::Storage(format!("reopen promoted search index: {error}"))
        })?;
        self.search_index = Some(index);
        self.search_writer = self
            .search_index
            .as_ref()
            .map(|index| {
                index
                    .writer(SEARCH_WRITER_MEMORY_BYTES)
                    .map(|writer| Arc::new(Mutex::new(writer)))
                    .map_err(|error| ThingdError::Storage(format!("reopen search writer: {error}")))
            })
            .transpose()?;
        self.search_reader = self
            .search_index
            .as_ref()
            .map(|index| {
                index
                    .reader()
                    .map(|reader| Arc::new(Mutex::new(reader)))
                    .map_err(|error| ThingdError::Storage(format!("reopen search reader: {error}")))
            })
            .transpose()?;
        let _ = std::fs::remove_file(self.path.join(".thingd-search-rebuild"));
        Ok(())
    }

    #[cfg(feature = "search")]
    fn search_schema_is_compatible(schema: &tantivy::schema::Schema) -> bool {
        ["doc_key", "collection", "id", "body", "kind"]
            .iter()
            .all(|field| schema.get_field(field).is_ok())
    }

    fn serialize<T: serde::Serialize>(&self, value: &T) -> ThingdResult<Vec<u8>> {
        let started = std::time::Instant::now();
        let data = serde_json::to_vec(value).map_err(|e| ThingdError::Storage(e.to_string()))?;
        let result = self.codec.encode_value_owned("record", data);
        if self.is_in_memory() {
            self.db.record_ram_serialization(
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            );
        }
        result
    }

    fn deserialize<T: for<'a> serde::Deserialize<'a>>(&self, bytes: &[u8]) -> ThingdResult<T> {
        let data = self.codec.decode_value("record", bytes)?;
        serde_json::from_slice(&data).map_err(|e| ThingdError::Storage(e.to_string()))
    }

    #[cfg(feature = "vectors")]
    fn encode_vector_record(
        &self,
        collection: &str,
        id: &str,
        vector: &[f32],
    ) -> ThingdResult<Vec<u8>> {
        let collection_len = u32::try_from(collection.len())
            .map_err(|error| ThingdError::InvalidInput(error.to_string()))?;
        let id_len = u32::try_from(id.len())
            .map_err(|error| ThingdError::InvalidInput(error.to_string()))?;
        let vector_len = u32::try_from(vector.len())
            .map_err(|error| ThingdError::InvalidInput(error.to_string()))?;
        let mut bytes = Vec::with_capacity(
            VECTOR_RECORD_V1.len() + 12 + collection.len() + id.len() + vector.len() * 4,
        );
        bytes.extend_from_slice(VECTOR_RECORD_V1);
        bytes.extend_from_slice(&collection_len.to_le_bytes());
        bytes.extend_from_slice(&id_len.to_le_bytes());
        bytes.extend_from_slice(&vector_len.to_le_bytes());
        bytes.extend_from_slice(collection.as_bytes());
        bytes.extend_from_slice(id.as_bytes());
        for value in vector {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        self.codec.encode_value_owned("record", bytes)
    }

    #[cfg(feature = "vectors")]
    fn decode_vector_record(
        &self,
        bytes: &[u8],
        physical_key: &[u8],
        default_collection: &str,
    ) -> ThingdResult<StoredVector> {
        let data = self.codec.decode_value("record", bytes)?;
        if let Some(raw) = data.strip_prefix(VECTOR_RECORD_V1) {
            let read_u32 = |offset: usize| -> ThingdResult<usize> {
                let raw = raw
                    .get(offset..offset + 4)
                    .ok_or_else(|| ThingdError::Storage("truncated vector record header".into()))?;
                Ok(u32::from_le_bytes(
                    raw.try_into()
                        .map_err(|_| ThingdError::Storage("invalid vector record header".into()))?,
                ) as usize)
            };
            let collection_len = read_u32(0)?;
            let id_len = read_u32(4)?;
            let vector_len = read_u32(8)?;
            let collection_end = 12usize
                .checked_add(collection_len)
                .ok_or_else(|| ThingdError::Storage("vector record length overflow".into()))?;
            let id_end = collection_end
                .checked_add(id_len)
                .ok_or_else(|| ThingdError::Storage("vector record length overflow".into()))?;
            let collection = std::str::from_utf8(
                raw.get(12..collection_end)
                    .ok_or_else(|| ThingdError::Storage("truncated vector collection".into()))?,
            )
            .map_err(|error| ThingdError::Storage(error.to_string()))?
            .to_owned();
            let id = std::str::from_utf8(
                raw.get(collection_end..id_end)
                    .ok_or_else(|| ThingdError::Storage("truncated vector id".into()))?,
            )
            .map_err(|error| ThingdError::Storage(error.to_string()))?
            .to_owned();
            let values = raw
                .get(id_end..)
                .ok_or_else(|| ThingdError::Storage("truncated vector values".into()))?;
            if values.len() != vector_len.saturating_mul(4) {
                return Err(ThingdError::Storage(
                    "stored vector length does not match its payload".into(),
                ));
            }
            let vector = values
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| f32::from_le_bytes(*chunk))
                .collect();
            return Ok(StoredVector {
                collection,
                id,
                vector,
            });
        }
        if let Ok(stored) = serde_json::from_slice::<StoredVector>(&data) {
            return Ok(stored);
        }
        let vector = serde_json::from_slice(&data)
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let separator = physical_key
            .iter()
            .rposition(|byte| *byte == 0)
            .ok_or_else(|| {
                ThingdError::Storage("legacy vector record has no collection/id separator".into())
            })?;
        let key_collection = String::from_utf8_lossy(&physical_key[..separator]).into_owned();
        let collection = if key_collection.is_empty() {
            default_collection.to_owned()
        } else {
            key_collection
        };
        Ok(StoredVector {
            collection,
            id: String::from_utf8_lossy(&physical_key[separator + 1..]).into_owned(),
            vector,
        })
    }

    fn encode_queue_id(&self, id: &str) -> ThingdResult<Vec<u8>> {
        if self.codec.encrypted() {
            return self.codec.encode_value("queue_index_id", id.as_bytes());
        }
        let mut encoded = Vec::with_capacity(RAW_QUEUE_ID_PREFIX.len() + id.len());
        encoded.extend_from_slice(RAW_QUEUE_ID_PREFIX);
        encoded.extend_from_slice(id.as_bytes());
        Ok(encoded)
    }

    fn decode_queue_id(&self, value: &[u8]) -> ThingdResult<String> {
        if let Some(raw_id) = value.strip_prefix(RAW_QUEUE_ID_PREFIX) {
            return String::from_utf8(raw_id.to_vec())
                .map_err(|error| ThingdError::Storage(error.to_string()));
        }
        if self.codec.encrypted()
            && let Ok(decoded) = self.codec.decode_value("queue_index_id", value)
        {
            return String::from_utf8(decoded)
                .map_err(|error| ThingdError::Storage(error.to_string()));
        }
        self.deserialize(value)
    }

    fn persist_event_metadata(&self, stream: &str) -> ThingdResult<()> {
        // RAM mode keeps sequence and idempotency state in the engine itself;
        // event metadata exists only to accelerate durable reopen/recovery.
        if self.is_in_memory() {
            return Ok(());
        }
        let (key, encoded) = self.encode_event_metadata(stream)?;
        self.event_meta.insert(&key, &encoded)?;
        Ok(())
    }

    fn encode_event_metadata(&self, stream: &str) -> ThingdResult<(Vec<u8>, Vec<u8>)> {
        let max_sequence = self.event_seq_counters.get(stream).copied().unwrap_or(0);
        let idempotency_keys = self
            .event_idempotency_keys
            .iter()
            .filter_map(|((stored_stream, key), sequence)| {
                (stored_stream == stream).then_some((key.clone(), *sequence))
            })
            .collect();
        let metadata = EventMetadata {
            stream: stream.to_string(),
            max_sequence,
            idempotency_keys,
        };
        let raw = serde_json::to_vec(&metadata)
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let encoded = self.codec.encode_value("event_metadata", &raw)?;
        let key = self
            .codec
            .encode_key("event_metadata.stream", stream.as_bytes());
        Ok((key, encoded))
    }

    fn persist_all_event_metadata(&self) -> ThingdResult<()> {
        let streams: Vec<String> = self.event_seq_counters.keys().cloned().collect();
        for stream in streams {
            self.persist_event_metadata(&stream)?;
        }
        Ok(())
    }

    fn invalidate_query_index_cache(&self) -> ThingdResult<()> {
        self.query_index_cache
            .lock()
            .map_err(|_| ThingdError::Storage("object query index cache lock poisoned".into()))?
            .clear();
        Ok(())
    }

    fn invalidate_query_index_collections<'a>(
        &self,
        collections: impl Iterator<Item = &'a str>,
    ) -> ThingdResult<()> {
        let collections: HashSet<_> = collections.collect();
        if !collections.is_empty() {
            self.query_index_cache
                .lock()
                .map_err(|_| ThingdError::Storage("object query index cache lock poisoned".into()))?
                .retain(|(collection, _), _| !collections.contains(collection.as_str()));
        }
        Ok(())
    }

    fn indexed_equality_candidates(
        &self,
        collection: &str,
        filters: &[(String, Value)],
    ) -> ThingdResult<Option<Vec<MemoryObject>>> {
        let Some((field, expected)) = filters.iter().find(|(field, expected)| {
            !matches!(expected, Value::Object(operators) if operators.keys().any(|operator| {
                matches!(operator.as_str(), "$gt" | "$gte" | "$lt" | "$lte" | "$ne" | "$in" | "$like")
            })) && self.index_definitions.iter().any(|index| {
                index.collection == collection && index.field == *field
            })
        }) else {
            return Ok(None);
        };
        let expected_key = serde_json::to_string(expected)
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        let cache_key = (collection.to_string(), field.clone());
        let mut cache = self
            .query_index_cache
            .lock()
            .map_err(|_| ThingdError::Storage("object query index cache lock poisoned".into()))?;
        if !cache.contains_key(&cache_key) {
            let mut values = QueryIndexValues::default();
            let prefix = self.make_object_prefix(collection);
            for entry in self.objects.prefix(&prefix) {
                let (_, data) = guard_data(entry)?;
                let object: MemoryObject = self.deserialize(&data)?;
                values.collection_size += 1;
                let Ok(body) = serde_json::from_str::<Value>(&object.body) else {
                    continue;
                };
                let Some(value) = body.get(field) else {
                    continue;
                };
                let value_key = serde_json::to_string(value)
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                values
                    .by_value
                    .entry(value_key)
                    .or_default()
                    .push(object.key);
            }
            cache.insert(cache_key.clone(), values);
        }
        let Some(index) = cache.get(&cache_key) else {
            return Ok(Some(Vec::new()));
        };
        let keys = index
            .by_value
            .get(&expected_key)
            .cloned()
            .unwrap_or_default();
        if keys.len().saturating_mul(2) >= index.collection_size {
            // A broad posting set costs more to fetch than the natural prefix
            // scan. Keep the cache warm, then let the existing bounded scan run.
            return Ok(None);
        }
        drop(cache);

        let mut objects = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(object) = self.get_object(&key.collection, &key.id)?
                && matches_object_filters(&object, filters)
            {
                objects.push(object);
            }
        }
        Ok(Some(objects))
    }

    fn make_object_key(&self, collection: &str, id: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_key("objects", collection.as_bytes(), id.as_bytes())
    }

    fn make_object_prefix(&self, collection: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_prefix("objects", collection.as_bytes())
    }

    fn make_event_key(&self, stream: &str, sequence: u64) -> Vec<u8> {
        let seq_be = sequence.to_be_bytes();
        let mut key = if self.codec.encrypted() {
            self.codec.encode_key("events.stream", stream.as_bytes())
        } else {
            let mut raw = Vec::with_capacity(stream.len() + 1);
            raw.extend_from_slice(stream.as_bytes());
            raw.push(0);
            raw
        };
        key.extend_from_slice(&seq_be);
        key
    }

    fn make_event_prefix(&self, stream: &str) -> Vec<u8> {
        if self.codec.encrypted() {
            self.codec.encode_key("events.stream", stream.as_bytes())
        } else {
            let mut prefix = stream.as_bytes().to_vec();
            prefix.push(0);
            prefix
        }
    }

    fn make_queue_key(&self, queue: &str, id: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_key("queue_jobs", queue.as_bytes(), id.as_bytes())
    }

    fn make_queue_prefix(&self, queue: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_prefix("queue_jobs", queue.as_bytes())
    }

    /// Ready jobs index key: {`queue}\0{priority_rev:8BE}\0{created_at}\0{id`}
    fn make_ready_key(&self, queue: &str, priority: i32, created_at: &str, id: &str) -> Vec<u8> {
        let priority_rev = (i32::MAX - priority).to_be_bytes();
        if self.codec.encrypted() {
            let mut key = self.codec.encode_key("ready_jobs.queue", queue.as_bytes());
            key.extend_from_slice(&priority_rev);
            key.extend_from_slice(created_at.as_bytes());
            key.extend_from_slice(&self.codec.encode_key("ready_jobs.id", id.as_bytes()));
            return key;
        }
        let mut key = Vec::new();
        key.extend_from_slice(queue.as_bytes());
        key.push(b'\0');
        key.extend_from_slice(&priority_rev);
        key.push(b'\0');
        key.extend_from_slice(created_at.as_bytes());
        key.push(b'\0');
        key.extend_from_slice(id.as_bytes());
        key
    }

    fn make_ready_prefix(&self, queue: &str) -> Vec<u8> {
        if self.codec.encrypted() {
            self.codec.encode_key("ready_jobs.queue", queue.as_bytes())
        } else {
            let mut prefix = queue.as_bytes().to_vec();
            prefix.push(0);
            prefix
        }
    }

    /// Lease index key ordered by queue, expiration, and job id.
    fn make_lease_key(&self, queue: &str, expires_at_ms: i64, id: &str) -> Vec<u8> {
        let expiry = u64::try_from(expires_at_ms)
            .unwrap_or_default()
            .to_be_bytes();
        if self.codec.encrypted() {
            let mut key = self.codec.encode_key("lease_jobs.queue", queue.as_bytes());
            key.extend_from_slice(&expiry);
            key.extend_from_slice(&self.codec.encode_key("lease_jobs.id", id.as_bytes()));
            key
        } else {
            let mut key = queue.as_bytes().to_vec();
            key.push(0);
            key.extend_from_slice(&expiry);
            key.push(0);
            key.extend_from_slice(id.as_bytes());
            key
        }
    }

    fn make_lease_prefix(&self, queue: &str) -> Vec<u8> {
        if self.codec.encrypted() {
            self.codec.encode_key("lease_jobs.queue", queue.as_bytes())
        } else {
            let mut prefix = queue.as_bytes().to_vec();
            prefix.push(0);
            prefix
        }
    }

    fn queue_has_active_leases(&self, queue: &str) -> bool {
        self.queue_lease_counts
            .get(queue)
            .is_some_and(|count| *count > 0)
    }

    fn queue_has_expired_leases(&self, queue: &str, now: i64) -> bool {
        self.queue_lease_expirations
            .get(queue)
            .and_then(|expirations| expirations.first_key_value())
            .map_or_else(
                || self.queue_has_active_leases(queue),
                |(expires_at_ms, _)| *expires_at_ms <= now,
            )
    }

    fn apply_queue_lease_expiration_delta(&mut self, queue: &str, removed: &[i64], added: &[i64]) {
        if removed.is_empty() && added.is_empty() {
            return;
        }
        let expirations = self
            .queue_lease_expirations
            .entry(queue.to_owned())
            .or_default();
        for expires_at_ms in removed {
            if let Some(count) = expirations.get_mut(expires_at_ms) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    expirations.remove(expires_at_ms);
                }
            }
        }
        for expires_at_ms in added {
            *expirations.entry(*expires_at_ms).or_default() += 1;
        }
        if expirations.is_empty() {
            self.queue_lease_expirations.remove(queue);
        }
    }

    fn apply_queue_lease_delta(&mut self, queue: &str, removed: usize, added: usize) {
        if removed == 0 && added == 0 {
            return;
        }
        let current = self
            .queue_lease_counts
            .get(queue)
            .copied()
            .unwrap_or_default();
        let updated = current.saturating_sub(removed).saturating_add(added);
        if updated == 0 {
            self.queue_lease_counts.remove(queue);
        } else {
            self.queue_lease_counts.insert(queue.to_owned(), updated);
        }
    }

    fn first_queue_ready_entry(&mut self, queue: &str) -> ThingdResult<Option<(Vec<u8>, Vec<u8>)>> {
        if let Some(cursor) = self.queue_ready_cursors.get(queue) {
            return Ok(cursor.clone());
        }

        let prefix = self.make_ready_prefix(queue);
        let entry = self
            .ready_jobs
            .first_prefix_after(&prefix, None)?
            .map(guard_data)
            .transpose()?;
        self.queue_ready_cursors
            .insert(queue.to_owned(), entry.clone());
        Ok(entry)
    }

    fn cache_queue_ready_min(&mut self, queue: &str, key: Vec<u8>, value: Vec<u8>) {
        if let Some(cursor) = self.queue_ready_cursors.get_mut(queue)
            && cursor.as_ref().is_none_or(|(current, _)| key < *current)
        {
            *cursor = Some((key, value));
        }
    }

    fn lease_expiration(&self, queue: &str, key: &[u8]) -> ThingdResult<i64> {
        let prefix = self.make_lease_prefix(queue);
        let bytes = key
            .get(prefix.len()..prefix.len().saturating_add(8))
            .ok_or_else(|| ThingdError::Storage("malformed queue lease index key".to_string()))?;
        let millis =
            u64::from_be_bytes(bytes.try_into().map_err(|_| {
                ThingdError::Storage("malformed queue lease expiration".to_string())
            })?);
        i64::try_from(millis)
            .map_err(|_| ThingdError::Storage("queue lease expiration overflows i64".to_string()))
    }

    #[cfg(feature = "vectors")]
    fn make_vector_key(&self, collection: &str, id: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_key("vectors", collection.as_bytes(), id.as_bytes())
    }

    #[cfg(feature = "vectors")]
    fn make_vector_prefix(&self, collection: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_prefix("vectors", collection.as_bytes())
    }

    fn make_link_id_key(&self, link_id: &str) -> Vec<u8> {
        self.codec.encode_key("links_by_id", link_id.as_bytes())
    }

    fn make_link_from_key(&self, from_ref: &str, link_type: &str, link_id: &str) -> Vec<u8> {
        let suffix = format!("{link_type}\0{link_id}");
        self.codec
            .encode_scoped_key("links_from", from_ref.as_bytes(), suffix.as_bytes())
    }

    fn make_link_from_prefix(&self, from_ref: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_prefix("links_from", from_ref.as_bytes())
    }

    fn make_link_to_key(&self, to_ref: &str, link_type: &str, link_id: &str) -> Vec<u8> {
        let suffix = format!("{link_type}\0{link_id}");
        self.codec
            .encode_scoped_key("links_to", to_ref.as_bytes(), suffix.as_bytes())
    }

    fn make_link_to_prefix(&self, to_ref: &str) -> Vec<u8> {
        self.codec
            .encode_scoped_prefix("links_to", to_ref.as_bytes())
    }

    fn make_schema_key(&self) -> Vec<u8> {
        self.codec.encode_key("schemas.current", b"current")
    }

    fn make_migration_key(&self, id: &str) -> Vec<u8> {
        self.codec.encode_key("migrations.id", id.as_bytes())
    }

    fn make_index_key(&self, collection: &str, field: &str) -> Vec<u8> {
        let mut value = collection.as_bytes().to_vec();
        value.push(0);
        value.extend_from_slice(field.as_bytes());
        self.codec.encode_key("indexes.definition", &value)
    }

    fn unique_cache_key(
        collection: &str,
        field: &str,
        value: &serde_json::Value,
    ) -> ThingdResult<(String, String, String)> {
        let value = serde_json::to_string(value)
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        Ok((collection.to_string(), field.to_string(), value))
    }

    fn build_unique_index_cache(
        objects: &Keyspace,
        indexes: &Keyspace,
        codec: &dyn StorageCodec,
    ) -> ThingdResult<(UniqueIndexCache, bool)> {
        let mut unique_indexes = Vec::new();
        for entry in indexes.iter() {
            let (_, value) = guard_data(entry)?;
            let decoded = codec.decode_value("record", &value)?;
            let index: IndexDefinition = serde_json::from_slice(&decoded)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            if index.unique {
                unique_indexes.push(index);
            }
        }
        if unique_indexes.is_empty() {
            return Ok((HashMap::new(), true));
        }

        let mut cache = HashMap::new();
        let mut complete = true;
        for entry in objects.iter() {
            let (_, value) = guard_data(entry)?;
            let decoded = codec.decode_value("record", &value)?;
            let object: MemoryObject = serde_json::from_slice(&decoded)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            let Ok(body) = serde_json::from_str::<serde_json::Value>(&object.body) else {
                complete = false;
                continue;
            };
            for index in unique_indexes
                .iter()
                .filter(|index| index.collection == object.key.collection)
            {
                let Some(value) = body.get(&index.field).filter(|value| !value.is_null()) else {
                    continue;
                };
                let key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                if cache.insert(key, object.key.clone()).is_some() {
                    complete = false;
                }
            }
        }
        Ok((cache, complete))
    }

    fn refresh_unique_index_cache(&mut self) -> ThingdResult<()> {
        self.index_definitions = self.load_index_definitions()?;
        let (cache, complete) =
            Self::build_unique_index_cache(&self.objects, &self.indexes, self.codec.as_ref())?;
        self.unique_index_values = cache;
        self.unique_index_cache_complete = complete;
        Ok(())
    }

    fn load_index_definitions(&self) -> ThingdResult<Vec<IndexDefinition>> {
        let mut definitions = Vec::new();
        for entry in self.indexes.iter() {
            let (_, value) = guard_data(entry)?;
            definitions.push(self.deserialize(&value)?);
        }
        definitions.sort_by(|left: &IndexDefinition, right: &IndexDefinition| {
            (&left.collection, &left.field).cmp(&(&right.collection, &right.field))
        });
        Ok(definitions)
    }

    fn update_unique_index_cache_for_object(
        &mut self,
        object: &MemoryObject,
        previous: Option<&MemoryObject>,
    ) -> ThingdResult<()> {
        if !self.unique_index_cache_complete
            || !self.index_definitions.iter().any(|index| index.unique)
        {
            return Ok(());
        }
        for index in self
            .index_definitions
            .iter()
            .filter(|index| index.unique && index.collection == object.key.collection)
        {
            if let Some(previous) = previous
                && let Ok(body) = serde_json::from_str::<serde_json::Value>(&previous.body)
                && let Some(value) = body.get(&index.field).filter(|value| !value.is_null())
            {
                let key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                self.unique_index_values.remove(&key);
            }
            if let Ok(body) = serde_json::from_str::<serde_json::Value>(&object.body)
                && let Some(value) = body.get(&index.field).filter(|value| !value.is_null())
            {
                let key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                self.unique_index_values.insert(key, object.key.clone());
            }
        }
        Ok(())
    }

    fn remove_unique_index_cache_for_object(&mut self, object: &MemoryObject) -> ThingdResult<()> {
        if !self.unique_index_cache_complete
            || !self.index_definitions.iter().any(|index| index.unique)
        {
            return Ok(());
        }
        if let Ok(body) = serde_json::from_str::<serde_json::Value>(&object.body) {
            for index in self
                .index_definitions
                .iter()
                .filter(|index| index.unique && index.collection == object.key.collection)
            {
                if let Some(value) = body.get(&index.field).filter(|value| !value.is_null()) {
                    let key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                    self.unique_index_values.remove(&key);
                }
            }
        }
        Ok(())
    }

    fn validate_unique_indexes(&self, object: &MemoryObject) -> ThingdResult<()> {
        if !self
            .index_definitions
            .iter()
            .any(|index| index.unique && index.collection == object.key.collection)
        {
            return Ok(());
        }

        let body = serde_json::from_str::<serde_json::Value>(&object.body)
            .map_err(|error| ThingdError::InvalidInput(format!("invalid object JSON: {error}")))?;
        let existing_bodies = if self.unique_index_cache_complete {
            None
        } else {
            let objects = self.list_objects(
                Some(std::slice::from_ref(&object.key.collection)),
                &ListObjectsOptions::default(),
            )?;
            Some(
                objects
                    .into_iter()
                    .filter_map(|existing| {
                        serde_json::from_str::<serde_json::Value>(&existing.body)
                            .ok()
                            .map(|existing_body| (existing.key, existing_body))
                    })
                    .collect::<Vec<_>>(),
            )
        };

        for index in self
            .index_definitions
            .iter()
            .filter(|index| index.unique && index.collection == object.key.collection)
        {
            let Some(value) = body.get(&index.field) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            if self.unique_index_cache_complete {
                let key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                if let Some(existing_key) = self.unique_index_values.get(&key)
                    && existing_key != &object.key
                {
                    return Err(ThingdError::Conflict(format!(
                        "unique index {}.{} rejects duplicate value",
                        index.collection, index.field
                    )));
                }
                continue;
            }
            if existing_bodies.as_ref().is_some_and(|existing_bodies| {
                existing_bodies.iter().any(|(existing_key, existing_body)| {
                    existing_key != &object.key
                        && existing_body
                            .get(&index.field)
                            .is_some_and(|existing_value| existing_value == value)
                })
            }) {
                return Err(ThingdError::Conflict(format!(
                    "unique index {}.{} rejects duplicate value",
                    index.collection, index.field
                )));
            }
        }
        Ok(())
    }
}

fn guard_data(kv: Guard) -> ThingdResult<(Vec<u8>, Vec<u8>)> {
    let kv = kv.into_inner()?;
    let key = kv.0.to_vec();
    let val = kv.1.to_vec();
    Ok((key, val))
}

fn timestamp_before(value: &str, cutoff_ms: i64) -> bool {
    value
        .parse::<jiff::Timestamp>()
        .is_ok_and(|timestamp| timestamp.as_millisecond() < cutoff_ms)
}

impl crate::SchemaStore for PersistentEngine {
    fn get_schema_document(&self) -> ThingdResult<Option<StoredSchema>> {
        let key = self.make_schema_key();
        value_to_vec(self.schemas.get(&key)?)
            .map(|value| self.deserialize(&value))
            .transpose()
    }

    fn put_schema_document(&mut self, schema: StoredSchema) -> ThingdResult<()> {
        let key = self.make_schema_key();
        let value = self.serialize(&schema)?;
        self.schemas.insert(key, value)?;
        Ok(())
    }

    fn list_migrations(&self) -> ThingdResult<Vec<MigrationRecord>> {
        let mut migrations = Vec::new();
        for entry in self.migrations.iter() {
            let (_, value) = guard_data(entry)?;
            migrations.push(self.deserialize(&value)?);
        }
        migrations.sort_by(|left: &MigrationRecord, right| left.id.cmp(&right.id));
        Ok(migrations)
    }

    fn record_migration(&mut self, migration: MigrationRecord) -> ThingdResult<()> {
        let key = self.make_migration_key(&migration.id);
        let value = self.serialize(&migration)?;
        self.migrations.insert(key, value)?;
        Ok(())
    }
}

impl PersistentEngine {
    fn commit_change_state(&mut self, state: Option<ChangeState>) {
        if let Some(state) = state {
            self.change_state = Some(state);
            self.change_notifier.notify();
        }
    }

    fn safe_replication_cursor(&self) -> ThingdResult<Option<u64>> {
        let mut minimum: Option<u64> = None;
        for entry in self.objects.iter() {
            let (_, value) = guard_data(entry)?;
            let object: MemoryObject = self.deserialize(&value)?;
            if object.key.collection != REPLICATION_STATE_COLLECTION {
                continue;
            }
            let Some(cursor) = serde_json::from_str::<serde_json::Value>(&object.body)
                .ok()
                .and_then(|body| body.get("lastAppliedCursor").and_then(Value::as_u64))
            else {
                continue;
            };
            minimum = Some(minimum.map_or(cursor, |current| current.min(cursor)));
        }
        Ok(minimum)
    }
}

impl PersistentEngine {
    fn read_object_at_key(&self, key: &[u8]) -> ThingdResult<Option<MemoryObject>> {
        if self.db.is_in_memory() {
            let value = self
                .objects
                .get_shared(key)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            if let Some(value) = value {
                let started = std::time::Instant::now();
                let object = self.deserialize::<MemoryObject>(value.as_slice())?;
                self.db.record_ram_deserialization(
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                return Ok(Some(object));
            }
            return Ok(None);
        }
        match value_to_vec(self.objects.get(key)?) {
            Some(data) => {
                let started = std::time::Instant::now();
                let result = self.deserialize(&data);
                self.db.record_ram_deserialization(
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                Ok(Some(result?))
            },
            None => Ok(None),
        }
    }

    fn read_object_write_metadata_at_key(
        &self,
        key: &[u8],
    ) -> ThingdResult<Option<ObjectWriteMetadata>> {
        let value = if self.db.is_in_memory() {
            self.objects
                .get_shared(key)
                .map_err(|error| ThingdError::Storage(error.to_string()))?
                .map(|value| value.as_slice().to_vec())
        } else {
            value_to_vec(self.objects.get(key)?)
        };
        value
            .map(|data| self.deserialize::<ObjectWriteMetadata>(&data))
            .transpose()
    }
}

// ── ObjectStore ──────────────────────────────────────────────────────────────

impl PersistentEngine {
    fn change_group_key(position: u64) -> Vec<u8> {
        let mut key = b"__thingd:changes:group:".to_vec();
        key.extend_from_slice(&position.to_be_bytes());
        key
    }

    fn encode_change_record<T: Serialize>(&self, value: &T) -> ThingdResult<Vec<u8>> {
        let bytes =
            serde_json::to_vec(value).map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.codec.encode_value("record", &bytes)
    }

    fn stage_changes(
        &self,
        batch: &mut crate::storage_backend::Batch,
        changes: Vec<StoreChange>,
    ) -> ThingdResult<Option<ChangeState>> {
        let Some(state) = self.change_state.as_ref().filter(|_| !changes.is_empty()) else {
            return Ok(None);
        };
        let next = state.advance()?;
        let group = ChangeGroup {
            cursor: next.cursor(),
            changes,
        };
        batch.insert_owned(
            &self.change_feed,
            Self::change_group_key(next.head),
            self.encode_change_record(&group)?,
        );
        for position in (state.floor..next.floor).map(|position| position + 1) {
            batch.remove_owned(&self.change_feed, Self::change_group_key(position));
        }
        batch.insert(
            &self.change_feed,
            CHANGE_STATE_KEY,
            self.encode_change_record(&next)?,
        );
        Ok(Some(next))
    }

    pub(crate) fn configure_change_feed(&mut self, retention: Option<u64>) -> ThingdResult<()> {
        let mut batch = self.db.batch();
        let next = if let Some(retention) = retention {
            let fresh = ChangeState::new(retention)?;
            let mut next = self.change_state.clone().unwrap_or(fresh);
            next.retention = retention;
            next.floor = next.floor.max(next.head.saturating_sub(retention));
            let old_floor = self.change_state.as_ref().map_or(0, |state| state.floor);
            for position in (old_floor..next.floor).map(|position| position + 1) {
                batch.remove_owned(&self.change_feed, Self::change_group_key(position));
            }
            batch.insert(
                &self.change_feed,
                CHANGE_STATE_KEY,
                self.encode_change_record(&next)?,
            );
            Some(next)
        } else {
            if let Some(state) = &self.change_state {
                for position in (state.floor..state.head).map(|position| position + 1) {
                    batch.remove_owned(&self.change_feed, Self::change_group_key(position));
                }
            }
            batch.remove(&self.change_feed, CHANGE_STATE_KEY);
            None
        };
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.change_state = next;
        self.change_notifier.notify();
        Ok(())
    }

    pub(crate) fn read_change_feed(
        &self,
        cursor: Option<&ChangeCursor>,
        limit: usize,
    ) -> ThingdResult<ChangePage> {
        let state = self
            .change_state
            .as_ref()
            .ok_or_else(|| ThingdError::Conflict("change capture is disabled".into()))?;
        if let Some(cursor) = cursor {
            state.validate(cursor)?;
        }
        let after = cursor.map_or(state.floor, |cursor| cursor.position);
        let mut groups = Vec::new();
        for position in (after..state.head).map(|position| position + 1).take(limit) {
            let value = value_to_vec(self.change_feed.get(Self::change_group_key(position))?)
                .ok_or_else(|| ThingdError::Storage("missing retained change group".into()))?;
            let group: ChangeGroup = self.deserialize(&value)?;
            if group.cursor.generation != state.generation || group.cursor.position != position {
                return Err(ThingdError::Storage("invalid retained change group".into()));
            }
            groups.push(group);
        }
        Ok(ChangePage {
            groups,
            head: state.cursor(),
        })
    }

    pub(crate) fn write_objects_and_events(
        &mut self,
        writes: Vec<crate::ConditionalObjectWrite>,
        deletions: Vec<crate::ConditionalObjectDelete>,
        events: Vec<MemoryEvent>,
        replication: Option<&crate::ReplicationConfig>,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        crate::store::validate_atomic_write(&writes, &deletions, &events)?;
        let (objects, versions): (Vec<_>, Vec<_>) = writes
            .into_iter()
            .map(|write| (write.object, write.expected_version))
            .unzip();
        self.write_batch(
            objects,
            Some(&versions),
            deletions,
            events,
            replication,
            false,
        )
    }

    fn write_batch(
        &mut self,
        objects: Vec<MemoryObject>,
        expected_versions: Option<&[u64]>,
        deletions: Vec<crate::ConditionalObjectDelete>,
        mut events: Vec<MemoryEvent>,
        replication: Option<&crate::ReplicationConfig>,
        preserve_metadata: bool,
    ) -> ThingdResult<crate::AtomicWriteResult> {
        if objects.is_empty() && deletions.is_empty() && events.is_empty() {
            return Ok(crate::AtomicWriteResult {
                objects: Vec::new(),
                deleted: Vec::new(),
                events: Vec::new(),
            });
        }

        let unique_indexes: Vec<&IndexDefinition> = self
            .index_definitions
            .iter()
            .filter(|index| index.unique)
            .collect();
        let mut batch = self.db.batch_with_capacity(objects.len().saturating_mul(2));
        let mut prepared: Vec<(MemoryObject, Option<MemoryObject>)> =
            Vec::with_capacity(objects.len());
        let mut prepared_by_key: HashMap<Vec<u8>, usize> = HashMap::new();
        let has_unique_indexes = !unique_indexes.is_empty();
        let mut virtual_unique = if has_unique_indexes {
            self.unique_index_values.clone()
        } else {
            HashMap::new()
        };
        let unique_cache_complete = self.unique_index_cache_complete;

        let mut deleted_objects = Vec::with_capacity(deletions.len());
        for delete in deletions {
            let key = self.make_object_key(&delete.key.collection, &delete.key.id);
            let current = self.read_object_at_key(&key)?;
            if current.as_ref().map(|object| object.version) != Some(delete.expected_version) {
                return Err(ThingdError::Conflict("delete version mismatch".into()));
            }
            let current = current.ok_or_else(|| ThingdError::Conflict("object missing".into()))?;
            if has_unique_indexes && let Ok(body) = serde_json::from_str::<Value>(&current.body) {
                for index in unique_indexes
                    .iter()
                    .filter(|index| index.collection == current.key.collection)
                {
                    if let Some(value) = body.get(&index.field).filter(|value| !value.is_null()) {
                        let cache_key =
                            Self::unique_cache_key(&index.collection, &index.field, value)?;
                        if virtual_unique
                            .get(&cache_key)
                            .is_some_and(|owner| owner == &current.key)
                        {
                            virtual_unique.remove(&cache_key);
                        }
                    }
                }
            }
            batch.remove_owned(&self.objects, key);
            #[cfg(feature = "vectors")]
            batch.remove_owned(
                &self.vectors,
                self.make_vector_key(&current.key.collection, &current.key.id),
            );
            deleted_objects.push(current);
        }

        let keys: Vec<_> = objects
            .iter()
            .map(|object| self.make_object_key(&object.key.collection, &object.key.id))
            .collect();
        let previous_values = self.objects.get_many_shared(&keys)?;
        let mut inputs = Vec::with_capacity(objects.len());
        for (position, ((object, key), previous_value)) in objects
            .into_iter()
            .zip(keys)
            .zip(previous_values)
            .enumerate()
        {
            let previous = previous_value
                .map(|value| {
                    let started = std::time::Instant::now();
                    let result = self.deserialize::<MemoryObject>(value.as_slice());
                    self.db.record_ram_deserialization(
                        u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    );
                    result
                })
                .transpose()?;
            if let Some(expected_versions) = expected_versions {
                let expected = expected_versions[position];
                let actual = previous.as_ref().map_or(0, |object| object.version);
                if expected != actual {
                    return Err(ThingdError::Conflict(format!(
                        "Version mismatch for {}/{}: expected {expected}, got {actual}",
                        object.key.collection, object.key.id
                    )));
                }
            }

            if has_unique_indexes
                && let Some(previous) = previous.as_ref()
                && let Ok(body) = serde_json::from_str::<Value>(&previous.body)
            {
                for index in unique_indexes
                    .iter()
                    .filter(|index| index.collection == previous.key.collection)
                {
                    if let Some(value) = body.get(&index.field).filter(|value| !value.is_null()) {
                        let cache_key =
                            Self::unique_cache_key(&index.collection, &index.field, value)?;
                        if virtual_unique
                            .get(&cache_key)
                            .is_some_and(|owner| owner == &previous.key)
                        {
                            virtual_unique.remove(&cache_key);
                        }
                    }
                }
            }

            inputs.push((object, key, previous));
        }

        for (mut object, key, original_previous) in inputs {
            let previous = if let Some(index) = prepared_by_key.get(&key) {
                Some(prepared[*index].0.clone())
            } else {
                original_previous
            };
            if !unique_cache_complete {
                self.validate_unique_indexes(&object)?;
            }

            let source_metadata = (
                object.version,
                object.created_at.clone(),
                object.updated_at.clone(),
            );
            let now = now_iso_string();
            if object.created_at.is_empty() {
                object.created_at.clone_from(&now);
            }
            object.updated_at = now;
            object.version = previous.as_ref().map_or(1, |current| current.version + 1);
            if let Some(previous) = previous.as_ref() {
                object.created_at.clone_from(&previous.created_at);
            }
            if preserve_metadata {
                if source_metadata.0 > 0 {
                    object.version = source_metadata.0;
                }
                if !source_metadata.1.is_empty() {
                    object.created_at = source_metadata.1;
                }
                if !source_metadata.2.is_empty() {
                    object.updated_at = source_metadata.2;
                }
            }

            if has_unique_indexes && let Ok(body) = serde_json::from_str::<Value>(&object.body) {
                for index in unique_indexes
                    .iter()
                    .filter(|index| index.collection == object.key.collection)
                {
                    let Some(value) = body.get(&index.field).filter(|value| !value.is_null())
                    else {
                        continue;
                    };
                    let cache_key = Self::unique_cache_key(&index.collection, &index.field, value)?;
                    if let Some(owner) = virtual_unique.get(&cache_key)
                        && owner != &object.key
                    {
                        return Err(ThingdError::Conflict(format!(
                            "unique index {}.{} rejects duplicate value",
                            index.collection, index.field
                        )));
                    }
                    virtual_unique.insert(cache_key, object.key.clone());
                }
            }

            let data = self.serialize(&object)?;
            let prepared_index = prepared.len();
            prepared_by_key.insert(key.clone(), prepared_index);
            batch.insert_owned(&self.objects, key, data);
            #[cfg(feature = "vectors")]
            {
                let vkey = self.make_vector_key(&object.key.collection, &object.key.id);
                if let Some(ref vector) = object.vector {
                    let vdata =
                        self.encode_vector_record(&object.key.collection, &object.key.id, vector)?;
                    batch.insert_owned(&self.vectors, vkey, vdata);
                } else if previous
                    .as_ref()
                    .is_some_and(|previous| previous.vector.is_some())
                {
                    batch.remove_owned(&self.vectors, vkey);
                }
            }
            prepared.push((object, previous));
        }

        drop(unique_indexes);

        let user_event_count = events.len();
        if let Some(config) = replication {
            let objects: Vec<_> = prepared.iter().map(|(object, _)| object.clone()).collect();
            let deleted: Vec<_> = deleted_objects
                .iter()
                .map(|object| object.key.clone())
                .collect();
            let changes =
                crate::store::atomic_replication_events(config, &objects, &deleted, &events)?;
            events.extend(changes);
        }

        // Stage event records and their stream metadata in the same storage batch.
        let mut next_sequences = if events.is_empty() {
            HashMap::new()
        } else {
            self.event_seq_counters.clone()
        };
        let mut next_idempotency = if events.is_empty() {
            HashMap::new()
        } else {
            self.event_idempotency_keys.clone()
        };
        let mut stored_events = Vec::with_capacity(events.len());
        let mut affected_streams = std::collections::BTreeSet::new();
        for mut event in events {
            if !event.idempotency_key.is_empty() {
                let key = (event.stream.clone(), event.idempotency_key.clone());
                if next_idempotency.contains_key(&key) {
                    return Err(ThingdError::Conflict(
                        "event idempotency key already exists".into(),
                    ));
                }
            }
            event.sequence = advance_event_sequence(&mut next_sequences, &event.stream);
            if !event.idempotency_key.is_empty() {
                next_idempotency.insert(
                    (event.stream.clone(), event.idempotency_key.clone()),
                    event.sequence,
                );
            }
            if event.created_at.is_empty() {
                event.created_at = now_iso_string();
            }
            let key = self.make_event_key(&event.stream, event.sequence);
            batch.insert_owned(&self.events, key, self.serialize(&event)?);
            affected_streams.insert(event.stream.clone());
            stored_events.push(event);
        }
        if !self.is_in_memory() {
            for stream in &affected_streams {
                let idempotency_keys = next_idempotency
                    .iter()
                    .filter_map(|((stored_stream, key), sequence)| {
                        (stored_stream == stream).then_some((key.clone(), *sequence))
                    })
                    .collect();
                let metadata = EventMetadata {
                    stream: stream.clone(),
                    max_sequence: next_sequences.get(stream).copied().unwrap_or(0),
                    idempotency_keys,
                };
                let raw = serde_json::to_vec(&metadata)
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                let encoded = self.codec.encode_value("event_metadata", &raw)?;
                let key = self
                    .codec
                    .encode_key("event_metadata.stream", stream.as_bytes());
                batch.insert_owned(&self.event_meta, key, encoded);
            }
        }

        let change_state = if self.change_state.is_some() {
            let mut changes: Vec<_> = deleted_objects
                .iter()
                .map(|object| StoreChange::ObjectDelete {
                    key: object.key.clone(),
                })
                .collect();
            changes.extend(
                prepared
                    .iter()
                    .map(|(object, _)| StoreChange::ObjectUpsert {
                        object: object.clone(),
                    }),
            );
            changes.extend(stored_events.iter().map(|event| StoreChange::EventAppend {
                event: event.clone(),
            }));
            self.stage_changes(&mut batch, changes)?
        } else {
            None
        };
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.commit_change_state(change_state);
        if !stored_events.is_empty() {
            self.event_seq_counters = next_sequences;
            self.event_idempotency_keys = next_idempotency;
        }
        #[cfg(feature = "search")]
        for event in &stored_events {
            self.record_search_mutation_lazy(
                || format!("event:{}/{}", event.stream, event.sequence),
                SearchReplayMutation::UpsertEvent,
            );
            self.index_event_for_search(event);
        }
        self.invalidate_query_index_collections(
            prepared
                .iter()
                .map(|(object, _)| object.key.collection.as_str())
                .chain(
                    deleted_objects
                        .iter()
                        .map(|object| object.key.collection.as_str()),
                ),
        )?;

        for object in &deleted_objects {
            self.remove_unique_index_cache_for_object(object)?;
            #[cfg(feature = "search")]
            {
                self.record_search_mutation_lazy(
                    || format!("object:{}/{}", object.key.collection, object.key.id),
                    SearchReplayMutation::DeleteObject,
                );
                self.enqueue_delete_object_for_search(&object.key.collection, &object.key.id);
            }
        }

        for (object, previous) in &prepared {
            #[cfg(feature = "search")]
            {
                self.record_search_mutation_lazy(
                    || format!("object:{}/{}", object.key.collection, object.key.id),
                    SearchReplayMutation::UpsertObject,
                );
                self.index_object_for_search(object);
            }
            self.update_unique_index_cache_for_object(object, previous.as_ref())?;
        }

        Ok(crate::AtomicWriteResult {
            objects: prepared.into_iter().map(|(object, _)| object).collect(),
            deleted: deleted_objects
                .into_iter()
                .map(|object| object.key)
                .collect(),
            events: stored_events.into_iter().take(user_event_count).collect(),
        })
    }
}

impl ObjectStore for PersistentEngine {
    fn put_object(&mut self, mut object: MemoryObject) -> ThingdResult<MemoryObject> {
        self.validate_unique_indexes(&object)?;
        let key = self.make_object_key(&object.key.collection, &object.key.id);
        let has_unique_indexes = self.index_definitions.iter().any(|index| index.unique);
        let (previous, previous_version, previous_created_at) = if has_unique_indexes {
            let previous = self.read_object_at_key(&key)?;
            let metadata = previous.as_ref().map(|object| ObjectWriteMetadata {
                version: object.version,
                created_at: object.created_at.clone(),
            });
            (
                previous,
                metadata.as_ref().map(|metadata| metadata.version),
                metadata.map(|metadata| metadata.created_at),
            )
        } else {
            let metadata = self.read_object_write_metadata_at_key(&key)?;
            (
                None,
                metadata.as_ref().map(|metadata| metadata.version),
                metadata.map(|metadata| metadata.created_at),
            )
        };

        let now = now_iso_string();
        if object.created_at.is_empty() {
            object.created_at.clone_from(&now);
        }
        object.updated_at = now;

        if let Some(version) = previous_version {
            object.version = version + 1;
            if let Some(created_at) = previous_created_at {
                object.created_at = created_at;
            }
        } else {
            object.version = 1;
        }

        let data = self.serialize(&object)?;

        // Atomic batch: object data + vector state
        let mut batch = self.db.batch();
        batch.insert_owned(&self.objects, key, data);
        #[cfg(feature = "vectors")]
        {
            let vkey = self.make_vector_key(&object.key.collection, &object.key.id);
            if let Some(ref vector) = object.vector {
                let vdata =
                    self.encode_vector_record(&object.key.collection, &object.key.id, vector)?;
                batch.insert_owned(&self.vectors, vkey, vdata);
            } else {
                batch.remove_owned(&self.vectors, vkey);
            }
        }
        let change_state = if self.change_state.is_some() {
            self.stage_changes(
                &mut batch,
                vec![StoreChange::ObjectUpsert {
                    object: object.clone(),
                }],
            )?
        } else {
            None
        };
        batch
            .commit()
            .map_err(|e| ThingdError::Storage(e.to_string()))?;
        self.commit_change_state(change_state);
        self.invalidate_query_index_collections(std::iter::once(object.key.collection.as_str()))?;

        #[cfg(feature = "search")]
        self.record_search_mutation_lazy(
            || format!("object:{}/{}", object.key.collection, object.key.id),
            SearchReplayMutation::UpsertObject,
        );
        #[cfg(feature = "search")]
        self.index_object_for_search(&object);

        self.update_unique_index_cache_for_object(&object, previous.as_ref())?;

        Ok(object)
    }

    fn put_objects_batch(&mut self, objects: Vec<MemoryObject>) -> ThingdResult<Vec<MemoryObject>> {
        Ok(self
            .write_batch(objects, None, Vec::new(), Vec::new(), None, false)?
            .objects)
    }

    fn put_object_with_options(
        &mut self,
        object: MemoryObject,
        options: PutObjectOptions,
    ) -> ThingdResult<MemoryObject> {
        let key = self.make_object_key(&object.key.collection, &object.key.id);

        if let Some(expected_version) = options.expected_version {
            let current = value_to_vec(self.objects.get(&key)?)
                .map(|existing| self.deserialize::<MemoryObject>(&existing))
                .transpose()?;
            if expected_version == 0 {
                if current.is_some() {
                    return Err(ThingdError::Conflict(format!(
                        "expected object '{}/{}' to be absent",
                        object.key.collection, object.key.id
                    )));
                }
            } else {
                match current {
                    Some(existing) => {
                        if existing.version != expected_version {
                            return Err(ThingdError::Conflict(format!(
                                "expected version {} but current version is {}",
                                expected_version, existing.version
                            )));
                        }
                    },
                    None => {
                        return Err(ThingdError::Conflict(format!(
                            "object '{}/{}' does not exist",
                            object.key.collection, object.key.id
                        )));
                    },
                }
            }
        }

        self.put_object(object)
    }

    fn put_object_with_source_metadata(
        &mut self,
        object: MemoryObject,
        options: PutObjectOptions,
    ) -> ThingdResult<MemoryObject> {
        let key = self.make_object_key(&object.key.collection, &object.key.id);

        if let Some(expected_version) = options.expected_version {
            match value_to_vec(self.objects.get(&key)?) {
                Some(existing) => {
                    let existing_obj: MemoryObject = self.deserialize(&existing)?;
                    if existing_obj.version != expected_version {
                        return Err(ThingdError::Conflict(format!(
                            "expected version {} but current version is {}",
                            expected_version, existing_obj.version
                        )));
                    }
                },
                None => {
                    return Err(ThingdError::Conflict(format!(
                        "object '{}/{}' does not exist",
                        object.key.collection, object.key.id
                    )));
                },
            }
        }

        self.write_batch(vec![object], None, Vec::new(), Vec::new(), None, true)?
            .objects
            .into_iter()
            .next()
            .ok_or_else(|| ThingdError::Storage("missing committed object".into()))
    }

    fn retain(&mut self, options: RetentionOptions) -> ThingdResult<RetentionReport> {
        let safe_replication_cursor = if options.include_replication {
            self.safe_replication_cursor()?
        } else {
            None
        };
        let mut report = RetentionReport {
            dry_run: options.dry_run,
            safe_replication_cursor,
            ..RetentionReport::default()
        };
        let mut event_deletions = Vec::new();
        for entry in self.events.iter() {
            let (key, value) = guard_data(entry)?;
            let event: MemoryEvent = self.deserialize(&value)?;
            let old = timestamp_before(&event.created_at, options.before_unix_ms);
            let eligible = if event.stream == REPLICATION_STREAM {
                if old
                    && options.include_replication
                    && safe_replication_cursor.is_some_and(|cursor| event.sequence <= cursor)
                {
                    true
                } else if old {
                    report.skipped_replication_events += 1;
                    false
                } else {
                    false
                }
            } else {
                !self.is_protected_stream(&event.stream) && old
            };
            if eligible {
                report.events += 1;
                event_deletions.push((key, event));
            }
        }

        let mut job_deletions = Vec::new();
        for entry in self.queue_jobs.iter() {
            let (key, value) = guard_data(entry)?;
            let job: QueueJob = self.deserialize(&value)?;
            let eligible = match job.status {
                QueueJobStatus::Completed => job
                    .completed_at_ms
                    .is_some_and(|timestamp| timestamp < options.before_unix_ms),
                QueueJobStatus::Dead => job
                    .dead_at_ms
                    .is_some_and(|timestamp| timestamp < options.before_unix_ms),
                _ => false,
            };
            if eligible {
                match job.status {
                    QueueJobStatus::Completed => report.completed_jobs += 1,
                    QueueJobStatus::Dead => report.dead_jobs += 1,
                    _ => unreachable!(),
                }
                job_deletions.push((key, job));
            }
        }

        if options.dry_run {
            return Ok(report);
        }

        let mut batch = self.db.batch();
        for (key, _) in &event_deletions {
            batch.remove(&self.events, key.clone());
        }
        for (key, _) in &job_deletions {
            batch.remove(&self.queue_jobs, key.clone());
        }
        if !event_deletions.is_empty() || !job_deletions.is_empty() {
            batch
                .commit()
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
        }

        let mut affected_streams = std::collections::HashSet::new();
        #[cfg(feature = "search")]
        let mut search_deletions = Vec::new();
        for (_, event) in &event_deletions {
            affected_streams.insert(event.stream.clone());
            self.event_idempotency_keys.retain(|(stream, _), sequence| {
                stream != &event.stream || *sequence != event.sequence
            });
            #[cfg(feature = "search")]
            search_deletions.push((event.stream.clone(), event.sequence));
        }
        #[cfg(feature = "search")]
        self.delete_events_from_search_index(&search_deletions);
        for stream in affected_streams {
            self.persist_event_metadata(&stream)?;
        }
        if options.compact && (!event_deletions.is_empty() || !job_deletions.is_empty()) {
            self.events
                .major_compact()
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            self.queue_jobs
                .major_compact()
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            report.compacted = true;
        }
        Ok(report)
    }

    fn get_object(&self, collection: &str, id: &str) -> ThingdResult<Option<MemoryObject>> {
        let key = self.make_object_key(collection, id);
        self.read_object_at_key(&key)
    }

    fn get_objects_batch(
        &self,
        collection: &str,
        ids: &[String],
    ) -> ThingdResult<Vec<Option<MemoryObject>>> {
        if self.db.is_in_memory() {
            let keys = ids
                .iter()
                .map(|id| self.make_object_key(collection, id))
                .collect::<Vec<_>>();
            let values = self
                .objects
                .get_many_shared(&keys)
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            return values
                .into_iter()
                .map(|value| {
                    value
                        .map(|value| self.deserialize(value.as_slice()))
                        .transpose()
                })
                .collect();
        }

        ids.iter()
            .map(|id| self.get_object(collection, id))
            .collect()
    }

    fn list_objects(
        &self,
        collections: Option<&[String]>,
        options: &ListObjectsOptions,
    ) -> ThingdResult<Vec<MemoryObject>> {
        if options.sort_by.is_none()
            && let Some([collection]) = collections
            && !options.filter.is_empty()
            && let Some(indexed) = self.indexed_equality_candidates(collection, &options.filter)?
        {
            let offset = usize::try_from(options.offset.unwrap_or(0)).unwrap_or(usize::MAX);
            let limit = options.limit.map_or(usize::MAX, |value| {
                usize::try_from(value).unwrap_or(usize::MAX)
            });
            return Ok(indexed.into_iter().skip(offset).take(limit).collect());
        }
        // Avoid materializing the whole collection when the caller requests
        // the natural key order. Sorting still requires the full candidate set.
        if options.sort_by.is_none() {
            if options.limit == Some(0) {
                return Ok(Vec::new());
            }
            let offset = options.offset.unwrap_or(0);
            let limit = options.limit.unwrap_or(u64::MAX);
            let mut skipped = 0u64;
            let mut results = Vec::new();

            if let Some(collections) = collections
                && collections.len() == 1
            {
                let prefix = self.make_object_prefix(&collections[0]);
                if options.filter.is_empty()
                    && (options.offset.is_some() || options.limit.is_some())
                {
                    let page_offset = usize::try_from(offset).unwrap_or(usize::MAX);
                    let page_limit = options.limit.map_or(usize::MAX, |value| {
                        usize::try_from(value).unwrap_or(usize::MAX)
                    });
                    for kv in self.objects.prefix_page(&prefix, page_offset, page_limit) {
                        let (_, value) = guard_data(kv)?;
                        results.push(self.deserialize(&value)?);
                    }
                    return Ok(results);
                }
                for kv in self.objects.prefix(&prefix) {
                    let (_, value) = guard_data(kv)?;
                    let object: MemoryObject = self.deserialize(&value)?;
                    if !matches_object_filters(&object, &options.filter) {
                        continue;
                    }
                    if skipped < offset {
                        skipped += 1;
                        continue;
                    }
                    results.push(object);
                    if results.len() as u64 >= limit {
                        break;
                    }
                }
            } else {
                for kv in self.objects.iter() {
                    let (_, value) = guard_data(kv)?;
                    let object: MemoryObject = self.deserialize(&value)?;
                    if let Some(collections) = collections
                        && !collections.contains(&object.key.collection)
                    {
                        continue;
                    }
                    if !matches_object_filters(&object, &options.filter) {
                        continue;
                    }
                    if skipped < offset {
                        skipped += 1;
                        continue;
                    }
                    results.push(object);
                    if results.len() as u64 >= limit {
                        break;
                    }
                }
            }
            return Ok(results);
        }

        let prefix = if let Some(collections) = collections
            && collections.len() == 1
        {
            Some(self.make_object_prefix(&collections[0]))
        } else {
            None
        };

        let mut objects: Vec<MemoryObject> = if let Some(ref prefix) = prefix {
            let mut objs = Vec::new();
            for kv in self.objects.prefix(prefix) {
                let (_, value) = guard_data(kv)?;
                objs.push(self.deserialize(&value)?);
            }
            objs
        } else {
            let mut objs = Vec::new();
            for kv in self.objects.iter() {
                let (_, value) = guard_data(kv)?;
                objs.push(self.deserialize(&value)?);
            }
            objs
        };

        if let Some(cols) = collections
            && cols.len() != 1
        {
            objects.retain(|o| cols.contains(&o.key.collection));
        }

        if !options.filter.is_empty() {
            objects.retain(|object| matches_object_filters(object, &options.filter));
        }

        if let Some(ref sort_by) = options.sort_by {
            let asc = sort_by.direction == SortDirection::Asc;
            objects.sort_by(|a, b| {
                let cmp = if sort_by.field.starts_with("$.") {
                    let path = sort_by.field.trim_start_matches('$');
                    let a_val = serde_json::from_str::<serde_json::Value>(&a.body)
                        .ok()
                        .and_then(|v| v.get(path).cloned());
                    let b_val = serde_json::from_str::<serde_json::Value>(&b.body)
                        .ok()
                        .and_then(|v| v.get(path).cloned());
                    match (&a_val, &b_val) {
                        (Some(a), Some(b)) => value_compare(a, b),
                        (Some(_), None) => std::cmp::Ordering::Greater,
                        (None, Some(_)) => std::cmp::Ordering::Less,
                        (None, None) => std::cmp::Ordering::Equal,
                    }
                } else {
                    match sort_by.field.as_str() {
                        "id" => a.key.id.cmp(&b.key.id),
                        "collection" => a.key.collection.cmp(&b.key.collection),
                        "created_at" => a.created_at.cmp(&b.created_at),
                        "updated_at" => a.updated_at.cmp(&b.updated_at),
                        "version" => a.version.cmp(&b.version),
                        _ => std::cmp::Ordering::Equal,
                    }
                };
                if asc { cmp } else { cmp.reverse() }
            });
        }

        if let Some(offset) = options.offset {
            let skip = usize::try_from(offset).unwrap_or(usize::MAX);
            objects = objects.into_iter().skip(skip).collect();
        }
        if let Some(limit) = options.limit {
            let take = usize::try_from(limit).unwrap_or(usize::MAX);
            objects.truncate(take);
        }

        Ok(objects)
    }

    fn delete_object(&mut self, collection: &str, id: &str) -> ThingdResult<bool> {
        let key = self.make_object_key(collection, id);
        let existing = value_to_vec(self.objects.get(&key)?)
            .map(|data| self.deserialize::<MemoryObject>(&data))
            .transpose()?;
        let existed = existing.is_some();

        // Atomic batch: object + vector removal
        let mut batch = self.db.batch();
        batch.remove(&self.objects, key);
        #[cfg(feature = "vectors")]
        {
            let vkey = self.make_vector_key(collection, id);
            batch.remove(&self.vectors, vkey);
        }
        let change_state = if self.change_state.is_some() {
            let changes = existing
                .iter()
                .map(|object| StoreChange::ObjectDelete {
                    key: object.key.clone(),
                })
                .collect();
            self.stage_changes(&mut batch, changes)?
        } else {
            None
        };
        batch
            .commit()
            .map_err(|e| ThingdError::Storage(e.to_string()))?;
        self.commit_change_state(change_state);
        if existed {
            self.invalidate_query_index_collections(std::iter::once(collection))?;
        }

        #[cfg(feature = "search")]
        self.record_search_mutation_lazy(
            || format!("object:{collection}/{id}"),
            SearchReplayMutation::DeleteObject,
        );
        #[cfg(feature = "search")]
        self.enqueue_delete_object_for_search(collection, id);
        if let Some(existing) = existing.as_ref() {
            self.remove_unique_index_cache_for_object(existing)?;
        }
        Ok(existed)
    }

    fn delete_objects_batch(&mut self, keys: &[(String, String)]) -> ThingdResult<u64> {
        let mut count = 0u64;
        let mut batch = self.db.batch();
        let mut deleted = Vec::new();
        let object_keys = keys
            .iter()
            .map(|(collection, id)| self.make_object_key(collection, id))
            .collect::<Vec<_>>();
        let existing_values = self.objects.get_many_shared(&object_keys)?;

        for (((collection, id), key), value) in keys.iter().zip(object_keys).zip(existing_values) {
            if let Some(data) = value {
                deleted.push(self.deserialize::<MemoryObject>(data.as_slice())?);
                batch.remove_owned(&self.objects, key);
                count += 1;
            }
            #[cfg(feature = "vectors")]
            {
                let vkey = self.make_vector_key(collection, id);
                batch.remove(&self.vectors, vkey);
            }
            #[cfg(not(feature = "vectors"))]
            let _ = (collection, id);
        }

        if count > 0 {
            let change_state = if self.change_state.is_some() {
                let changes = deleted
                    .iter()
                    .map(|object| StoreChange::ObjectDelete {
                        key: object.key.clone(),
                    })
                    .collect();
                self.stage_changes(&mut batch, changes)?
            } else {
                None
            };
            batch
                .commit()
                .map_err(|e| ThingdError::Storage(e.to_string()))?;
            self.commit_change_state(change_state);
            self.invalidate_query_index_collections(
                deleted.iter().map(|object| object.key.collection.as_str()),
            )?;
        }

        #[cfg(feature = "search")]
        for (collection, id) in keys {
            self.record_search_mutation_lazy(
                || format!("object:{collection}/{id}"),
                SearchReplayMutation::DeleteObject,
            );
            self.enqueue_delete_object_for_search(collection, id);
        }
        for object in &deleted {
            self.remove_unique_index_cache_for_object(object)?;
        }

        Ok(count)
    }

    fn count_objects(&self) -> ThingdResult<u64> {
        self.objects
            .count()
            .map(|count| count as u64)
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    fn count_objects_in_collection(&self, collection: &str) -> ThingdResult<u64> {
        let prefix = self.make_object_prefix(collection);
        self.objects
            .count_prefix(&prefix)
            .map(|count| count as u64)
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    fn list_collections(&self) -> ThingdResult<Vec<String>> {
        let mut collections: Vec<String> = Vec::new();
        for kv in self.objects.iter() {
            let (_, value) = guard_data(kv)?;
            let object: MemoryObject = self.deserialize(&value)?;
            if !collections.contains(&object.key.collection) {
                collections.push(object.key.collection);
            }
        }
        Ok(collections)
    }

    fn create_index(&mut self, collection: &str, field: &str) -> ThingdResult<()> {
        self.create_index_definition(IndexDefinition {
            collection: collection.to_string(),
            field: field.to_string(),
            unique: false,
        })
    }

    fn create_index_definition(&mut self, index: IndexDefinition) -> ThingdResult<()> {
        if index.collection.is_empty() || index.field.is_empty() {
            return Err(ThingdError::InvalidInput(
                "index collection and field are required".to_string(),
            ));
        }
        if index.unique {
            let objects = self.list_objects(
                Some(std::slice::from_ref(&index.collection)),
                &ListObjectsOptions::default(),
            )?;
            let mut values = Vec::new();
            for object in objects {
                let body =
                    serde_json::from_str::<serde_json::Value>(&object.body).map_err(|error| {
                        ThingdError::InvalidInput(format!("invalid object JSON: {error}"))
                    })?;
                if let Some(value) = body.get(&index.field).filter(|value| !value.is_null()) {
                    if values.iter().any(|existing| existing == value) {
                        return Err(ThingdError::Conflict(format!(
                            "cannot create unique index {}.{}: existing values are duplicated",
                            index.collection, index.field
                        )));
                    }
                    values.push(value.clone());
                }
            }
        }
        self.indexes.insert(
            self.make_index_key(&index.collection, &index.field),
            self.serialize(&index)?,
        )?;
        self.invalidate_query_index_cache()?;
        self.refresh_unique_index_cache()?;
        Ok(())
    }

    fn list_indexes(&self) -> ThingdResult<Vec<(String, String)>> {
        Ok(self
            .list_index_definitions()?
            .into_iter()
            .map(|index| (index.collection, index.field))
            .collect())
    }

    fn delete_index(&mut self, collection: &str, field: &str) -> ThingdResult<bool> {
        let key = self.make_index_key(collection, field);
        let existed = self.indexes.get(&key)?.is_some();
        if existed {
            self.indexes.remove(key)?;
            self.invalidate_query_index_cache()?;
            self.refresh_unique_index_cache()?;
        }
        Ok(existed)
    }

    fn list_index_definitions(&self) -> ThingdResult<Vec<IndexDefinition>> {
        Ok(self.index_definitions.clone())
    }

    fn schema(
        &self,
        collection: Option<&str>,
        options: &SchemaOptions,
    ) -> ThingdResult<Vec<CollectionSchema>> {
        let sample_size = options.sample_size.unwrap_or(50);
        let mut schemas: Vec<CollectionSchema> = Vec::new();

        let collections: Vec<String> = if let Some(c) = collection {
            vec![c.to_string()]
        } else {
            self.list_collections()?
        };

        for col in collections {
            let prefix = self.make_object_prefix(&col);
            let mut objects: Vec<MemoryObject> = Vec::new();
            let mut count = 0u64;
            for kv in self.objects.prefix(&prefix) {
                count += 1;
                if objects.len() < sample_size {
                    let (_, value) = guard_data(kv)?;
                    objects.push(self.deserialize(&value)?);
                }
            }

            let object_count = count;
            let mut fields: Vec<FieldSchema> = Vec::new();
            let mut field_types: HashMap<String, (String, bool, Vec<serde_json::Value>)> =
                HashMap::new();

            for obj in &objects {
                if let Ok(body) = serde_json::from_str::<serde_json::Value>(&obj.body)
                    && let serde_json::Value::Object(map) = body
                {
                    for (field_name, field_val) in map {
                        let entry = field_types
                            .entry(field_name)
                            .or_insert_with(|| ("unknown".into(), false, Vec::new()));
                        let t = infer_json_type(&field_val);
                        if entry.0 == "unknown" {
                            entry.0 = t;
                        } else if entry.0 != t {
                            entry.0 = "string".into();
                        }
                        if !field_val.is_null() && entry.2.len() < 3 {
                            entry.2.push(field_val);
                        }
                    }
                }
            }

            for (name, (field_type, _, sample_values)) in field_types {
                fields.push(FieldSchema {
                    name,
                    field_type,
                    nullable: false,
                    sample_values,
                });
            }

            fields.sort_by(|a, b| a.name.cmp(&b.name));

            schemas.push(CollectionSchema {
                name: col,
                object_count,
                fields,
            });
        }

        Ok(schemas)
    }
}

// ── EventLog ─────────────────────────────────────────────────────────────────

fn advance_event_sequence(counters: &mut HashMap<String, u64>, stream: &str) -> u64 {
    if let Some(sequence) = counters.get_mut(stream) {
        *sequence += 1;
        *sequence
    } else {
        counters.insert(stream.to_owned(), 1);
        1
    }
}

impl EventLog for PersistentEngine {
    fn is_protected_stream(&self, stream: &str) -> bool {
        stream.starts_with("__thingd:")
    }

    fn append_event(&mut self, mut event: MemoryEvent) -> ThingdResult<MemoryEvent> {
        if !event.idempotency_key.is_empty() {
            let idem_key = (event.stream.clone(), event.idempotency_key.clone());
            if let Some(&existing_seq) = self.event_idempotency_keys.get(&idem_key) {
                let ekey = self.make_event_key(&event.stream, existing_seq);
                if let Some(data) = value_to_vec(self.events.get(&ekey)?) {
                    let existing: MemoryEvent = self.deserialize(&data)?;
                    return Ok(existing);
                }
            }
        }

        let previous_sequence = self.event_seq_counters.get(event.stream.as_str()).copied();
        event.sequence = advance_event_sequence(&mut self.event_seq_counters, &event.stream);

        if event.created_at.is_empty() {
            event.created_at = now_iso_string();
        }

        let ekey = self.make_event_key(&event.stream, event.sequence);
        let data = self.serialize(&event)?;
        if !event.idempotency_key.is_empty() {
            self.event_idempotency_keys.insert(
                (event.stream.clone(), event.idempotency_key.clone()),
                event.sequence,
            );
        }

        let mut batch = self.db.batch();
        batch.insert_owned(&self.events, ekey, data);
        if !self.is_in_memory() {
            let (metadata_key, metadata_value) = self.encode_event_metadata(&event.stream)?;
            batch.insert_owned(&self.event_meta, metadata_key, metadata_value);
        }
        let change_state = if self.change_state.is_some() {
            self.stage_changes(
                &mut batch,
                vec![StoreChange::EventAppend {
                    event: event.clone(),
                }],
            )?
        } else {
            None
        };
        if let Err(error) = batch.commit() {
            if !event.idempotency_key.is_empty() {
                self.event_idempotency_keys
                    .remove(&(event.stream.clone(), event.idempotency_key));
            }
            match previous_sequence {
                Some(previous) => {
                    self.event_seq_counters
                        .insert(event.stream.clone(), previous);
                },
                None => {
                    self.event_seq_counters.remove(&event.stream);
                },
            }
            return Err(ThingdError::Storage(error.to_string()));
        }
        self.commit_change_state(change_state);

        #[cfg(feature = "search")]
        {
            self.record_search_mutation_lazy(
                || format!("event:{}/{}", event.stream, event.sequence),
                SearchReplayMutation::UpsertEvent,
            );
            self.index_event_for_search(&event);
        }

        Ok(event)
    }

    fn append_events_batch(&mut self, events: Vec<MemoryEvent>) -> ThingdResult<Vec<MemoryEvent>> {
        let mut results = Vec::with_capacity(events.len());
        let mut pending = Vec::with_capacity(events.len());
        let mut pending_idempotency: HashMap<(String, String), MemoryEvent> = HashMap::new();
        let mut next_sequences = self.event_seq_counters.clone();
        let mut next_idempotency = self.event_idempotency_keys.clone();
        let mut affected_streams = std::collections::BTreeSet::new();
        let mut batch = self.db.batch_with_capacity(events.len().saturating_mul(2));

        for mut event in events {
            if !event.idempotency_key.is_empty() {
                let idem_key = (event.stream.clone(), event.idempotency_key.clone());
                if let Some(&existing_seq) = next_idempotency.get(&idem_key) {
                    let ekey = self.make_event_key(&event.stream, existing_seq);
                    if let Some(data) = value_to_vec(self.events.get(&ekey)?) {
                        results.push(self.deserialize(&data)?);
                        continue;
                    }
                    if let Some(existing_event) = pending_idempotency.get(&idem_key) {
                        results.push(existing_event.clone());
                        continue;
                    }
                }
            }

            event.sequence = advance_event_sequence(&mut next_sequences, &event.stream);
            if event.created_at.is_empty() {
                event.created_at = now_iso_string();
            }
            let ekey = self.make_event_key(&event.stream, event.sequence);
            let data = self.serialize(&event)?;
            batch.insert_owned(&self.events, ekey, data);
            if !event.idempotency_key.is_empty() {
                let idem_key = (event.stream.clone(), event.idempotency_key.clone());
                next_idempotency.insert(idem_key.clone(), event.sequence);
                pending_idempotency.insert(idem_key, event.clone());
            }
            affected_streams.insert(event.stream.clone());
            results.push(event.clone());
            pending.push(event);
        }

        if pending.is_empty() {
            return Ok(results);
        }

        if !self.is_in_memory() {
            for stream in &affected_streams {
                let idempotency_keys = next_idempotency
                    .iter()
                    .filter_map(|((stored_stream, key), sequence)| {
                        (stored_stream == stream).then_some((key.clone(), *sequence))
                    })
                    .collect();
                let metadata = EventMetadata {
                    stream: stream.clone(),
                    max_sequence: next_sequences.get(stream).copied().unwrap_or(0),
                    idempotency_keys,
                };
                let raw = serde_json::to_vec(&metadata)
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                let encoded = self.codec.encode_value("event_metadata", &raw)?;
                let key = self
                    .codec
                    .encode_key("event_metadata.stream", stream.as_bytes());
                batch.insert_owned(&self.event_meta, key, encoded);
            }
        }

        let change_state = if self.change_state.is_some() {
            let changes = pending
                .iter()
                .map(|event| StoreChange::EventAppend {
                    event: event.clone(),
                })
                .collect();
            self.stage_changes(&mut batch, changes)?
        } else {
            None
        };
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.commit_change_state(change_state);
        self.event_seq_counters = next_sequences;
        self.event_idempotency_keys = next_idempotency;

        #[cfg(feature = "search")]
        for event in pending {
            self.record_search_mutation_lazy(
                || format!("event:{}/{}", event.stream, event.sequence),
                SearchReplayMutation::UpsertEvent,
            );
            self.index_event_for_search(&event);
        }
        #[cfg(not(feature = "search"))]
        drop(pending);

        Ok(results)
    }

    fn list_events(
        &self,
        stream: Option<&str>,
        options: ListEventsOptions,
    ) -> ThingdResult<Vec<MemoryEvent>> {
        const EVENT_SCAN_PAGE_SIZE: usize = 1024;
        const RAM_EVENT_SCAN_PAGE_SIZE: usize = 128;
        if options.limit == Some(0) {
            return Ok(Vec::new());
        }

        let page_size = if options.since.is_some() {
            if self.is_in_memory() {
                RAM_EVENT_SCAN_PAGE_SIZE
            } else {
                EVENT_SCAN_PAGE_SIZE
            }
        } else {
            let default_page_size = if self.is_in_memory() {
                RAM_EVENT_SCAN_PAGE_SIZE
            } else {
                EVENT_SCAN_PAGE_SIZE
            };
            options.limit.map_or(default_page_size, |limit| {
                usize::try_from(limit)
                    .unwrap_or(usize::MAX)
                    .min(default_page_size)
            })
        };
        let prefix = stream.map(|stream_name| self.make_event_prefix(stream_name));
        let mut after_key = stream
            .zip(options.from_sequence)
            .map(|(stream_name, sequence)| self.make_event_key(stream_name, sequence));
        let mut results = Vec::new();

        loop {
            let page = self
                .events
                .prefix_page_after(
                    prefix.as_deref().unwrap_or_default(),
                    after_key.as_deref(),
                    page_size,
                )
                .map(guard_data)
                .collect::<ThingdResult<Vec<_>>>()?;
            if page.is_empty() {
                break;
            }

            let page_len = page.len();
            for (key, value) in page {
                after_key = Some(key);
                let event: MemoryEvent = self.deserialize(&value)?;
                if stream.is_some_and(|stream_name| event.stream != stream_name) {
                    continue;
                }
                if stream.is_some()
                    && options
                        .from_sequence
                        .is_some_and(|from_sequence| event.sequence <= from_sequence)
                {
                    continue;
                }
                if options
                    .since
                    .as_ref()
                    .is_some_and(|since| event.created_at.as_str() < since.as_str())
                {
                    continue;
                }

                results.push(event);
                if options
                    .limit
                    .is_some_and(|limit| results.len() as u64 >= limit)
                {
                    return Ok(results);
                }
            }
            if page_len < page_size {
                break;
            }
        }

        Ok(results)
    }

    fn list_events_page(
        &self,
        stream: &str,
        options: ListEventsPageOptions,
    ) -> ThingdResult<EventPage> {
        if stream.is_empty() {
            return Err(ThingdError::InvalidInput(
                "event page stream is required".to_string(),
            ));
        }
        let limit = event_page_limit(options.limit);
        let (high_water, mut sequence) = if let Some(cursor) = options.cursor.as_deref() {
            let (high_water, before_sequence) =
                decode_event_page_cursor(cursor, stream, options.since.as_deref())?;
            (high_water, before_sequence.saturating_sub(1))
        } else {
            let high_water = self.event_seq_counters.get(stream).copied().unwrap_or(0);
            (high_water, high_water)
        };
        let scan_budget = limit.saturating_mul(64).max(limit.saturating_add(1));
        let mut scanned = 0usize;
        let mut last_scanned = sequence;
        let mut events = Vec::with_capacity(limit);
        let mut has_more = false;

        while sequence > 0 && scanned < scan_budget {
            let key = self.make_event_key(stream, sequence);
            let event = value_to_vec(self.events.get(&key)?)
                .map(|data| self.deserialize::<MemoryEvent>(&data))
                .transpose()?;
            scanned += 1;
            last_scanned = sequence;
            sequence = sequence.saturating_sub(1);
            let Some(event) = event else {
                continue;
            };
            if options
                .since
                .as_ref()
                .is_some_and(|since| event.created_at.as_str() < since.as_str())
            {
                continue;
            }
            if events.len() == limit {
                has_more = true;
                break;
            }
            events.push(event);
        }
        let scan_budget_hit = !has_more && sequence > 0 && scanned >= scan_budget;
        if scan_budget_hit {
            // Keep the walk bounded even when retention has left large sequence
            // gaps. The cursor advances through the examined gap on the next call.
            has_more = true;
        }
        let next_cursor = has_more.then(|| {
            let before_sequence = events.last().map_or(last_scanned, |event| event.sequence);
            encode_event_page_cursor(
                stream,
                options.since.as_deref(),
                high_water,
                before_sequence,
            )
        });
        events.sort_by_key(|event| std::cmp::Reverse(event.sequence));
        Ok(EventPage {
            events,
            next_cursor,
            has_more,
        })
    }

    fn delete_last_event(&mut self, stream: &str) -> ThingdResult<Option<MemoryEvent>> {
        if self.is_protected_stream(stream) {
            return Err(ThingdError::Protected(format!(
                "stream '{stream}' is protected and cannot be modified"
            )));
        }

        let mut last_key: Option<Vec<u8>> = None;
        let mut last_event: Option<MemoryEvent> = None;

        for kv in self.events.iter() {
            let (key, value) = guard_data(kv)?;
            let event: MemoryEvent = self.deserialize(&value)?;
            if event.stream == stream
                && last_event
                    .as_ref()
                    .is_none_or(|last| event.sequence > last.sequence)
            {
                last_key = Some(key);
                last_event = Some(event);
            }
        }

        if let Some(key) = last_key {
            self.events.remove(&key)?;
            if let Some(ref ev) = last_event {
                self.event_idempotency_keys
                    .retain(|(stored_stream, _), sequence| {
                        stored_stream != stream || *sequence != ev.sequence
                    });
            }
            #[cfg(feature = "search")]
            if let Some(ref ev) = last_event {
                self.record_search_mutation_lazy(
                    || format!("event:{}/{}", ev.stream, ev.sequence),
                    SearchReplayMutation::DeleteEvent,
                );
                self.enqueue_delete_event_for_search(&ev.stream, ev.sequence);
            }
            self.persist_event_metadata(stream)?;
            Ok(last_event)
        } else {
            Ok(None)
        }
    }

    fn delete_stream(&mut self, stream: &str) -> ThingdResult<u64> {
        if self.is_protected_stream(stream) {
            return Err(ThingdError::Protected(format!(
                "stream '{stream}' is protected and cannot be modified"
            )));
        }

        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        for kv in self.events.iter() {
            let (key, value) = guard_data(kv)?;
            let event: MemoryEvent = self.deserialize(&value)?;
            if event.stream == stream {
                entries.push((key, event.sequence));
            }
        }

        let count = entries.len() as u64;
        for (key, seq) in &entries {
            self.events.remove(key)?;
            #[cfg(feature = "search")]
            self.record_search_mutation_lazy(
                || format!("event:{stream}/{seq}"),
                SearchReplayMutation::DeleteEvent,
            );
            #[cfg(feature = "search")]
            self.enqueue_delete_event_for_search(stream, *seq);
        }

        self.event_seq_counters.remove(stream);
        self.event_idempotency_keys.retain(|(s, _), _| s != stream);
        let key = self
            .codec
            .encode_key("event_metadata.stream", stream.as_bytes());
        self.event_meta.remove(&key)?;

        Ok(count)
    }

    fn count_events(&self) -> ThingdResult<u64> {
        self.events
            .count()
            .map(|count| count as u64)
            .map_err(|error| ThingdError::Storage(error.to_string()))
    }

    fn list_streams(&self) -> ThingdResult<Vec<String>> {
        let mut streams: Vec<String> = Vec::new();
        for kv in self.events.iter() {
            let (_, value) = guard_data(kv)?;
            let event: MemoryEvent = self.deserialize(&value)?;
            let stream = event.stream;
            if !streams.contains(&stream) {
                streams.push(stream);
            }
        }
        Ok(streams)
    }
}

// ── QueueStore ───────────────────────────────────────────────────────────────

type QueueBatchCandidate = (Vec<u8>, Vec<u8>, Option<Vec<u8>>, QueueJob);

impl PersistentEngine {
    /// Claim or complete ready queue jobs in one atomic storage batch.
    ///
    /// This is deliberately separate from `claim_job`/`ack_job`: callers use
    /// it only when claim-time completion is semantically correct. Expired
    /// leases are requeued before the ordered ready set is selected, and all
    /// index repairs and completions share the same durability boundary.
    fn claim_batch_atomic(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
        limit: usize,
        acknowledge_immediately: bool,
    ) -> ThingdResult<Vec<QueueJob>> {
        if limit > MAX_QUEUE_BATCH_ITEMS {
            return Err(ThingdError::InvalidInput(format!(
                "queue batch exceeds the maximum of {MAX_QUEUE_BATCH_ITEMS} jobs"
            )));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }

        let now = unix_timestamp_millis();
        let ready_prefix = self.make_ready_prefix(queue);
        let mut candidates: Vec<QueueBatchCandidate> = Vec::new();
        let mut expired = Vec::new();
        let mut batch = self.db.batch_with_capacity(limit.saturating_mul(4));
        let mut operation_count = 0_u64;
        let mut lease_count_removed = 0_usize;
        let mut lease_count_added = 0_usize;
        let mut lease_expirations_removed = Vec::new();
        let mut lease_expirations_added = Vec::new();

        let lease_prefix = self.make_lease_prefix(queue);
        let mut after_lease_key = None;
        while self.queue_has_expired_leases(queue, now)
            && let Some(kv) = self
                .lease_jobs
                .first_prefix_after(&lease_prefix, after_lease_key.as_deref())?
        {
            self.queue_diagnostics.lease_entries_examined = self
                .queue_diagnostics
                .lease_entries_examined
                .saturating_add(1);
            let (lease_key, lease_value) = guard_data(kv)?;
            let expires_at_ms = self.lease_expiration(queue, &lease_key)?;
            if expires_at_ms > now {
                break;
            }
            after_lease_key = Some(lease_key.clone());
            let job_id = self.decode_queue_id(&lease_value)?;
            let queue_key = self.make_queue_key(queue, &job_id);
            let lookup_started = Instant::now();
            let job_data_result = self.queue_jobs.get(&queue_key);
            self.queue_diagnostics.lookup_duration_ns = self
                .queue_diagnostics
                .lookup_duration_ns
                .saturating_add(elapsed_nanos(lookup_started.elapsed()));
            let Some(job_data) = value_to_vec(job_data_result?) else {
                self.queue_diagnostics.stale_index_repairs =
                    self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                batch.remove_owned(&self.lease_jobs, lease_key);
                operation_count = operation_count.saturating_add(1);
                lease_count_removed = lease_count_removed.saturating_add(1);
                lease_expirations_removed.push(expires_at_ms);
                continue;
            };
            let decode_started = Instant::now();
            let job: QueueJob = self.deserialize(&job_data)?;
            self.queue_diagnostics.deserialization_duration_ns = self
                .queue_diagnostics
                .deserialization_duration_ns
                .saturating_add(elapsed_nanos(decode_started.elapsed()));
            if job.status != QueueJobStatus::Leased
                || job.lease_expires_at_ms.is_none_or(|expires| expires > now)
            {
                self.queue_diagnostics.stale_index_repairs =
                    self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                batch.remove_owned(&self.lease_jobs, lease_key);
                operation_count = operation_count.saturating_add(1);
                lease_count_removed = lease_count_removed.saturating_add(1);
                lease_expirations_removed.push(expires_at_ms);
                continue;
            }
            let ready_key = self.make_ready_key(queue, job.priority, &job.created_at, &job.id);
            expired.push((ready_key, queue_key, lease_key, job));
        }

        let mut after_key = None;
        // Fetch one extra entry so the next ready cursor can usually be taken
        // from the same ordered page instead of issuing a second durable scan
        // after the requested batch has been filled.
        let page_limit = limit.saturating_add(1);
        let mut cached_ready_entry = self.queue_ready_cursors.get(queue).cloned().flatten();
        let mut earliest_delayed_entry = None;
        let mut next_ready_entry = None;
        let mut reached_ready_end = false;
        'ready_scan: loop {
            let cursor_started = Instant::now();
            let page = if let Some(entry) = cached_ready_entry.take() {
                let mut page = vec![entry];
                if page_limit > 1 {
                    let after = page[0].0.clone();
                    page.extend(
                        self.ready_jobs
                            .prefix_page_after(&ready_prefix, Some(&after), page_limit - 1)
                            .map(guard_data)
                            .collect::<ThingdResult<Vec<_>>>()?,
                    );
                }
                page
            } else {
                self.ready_jobs
                    .prefix_page_after(&ready_prefix, after_key.as_deref(), page_limit)
                    .map(guard_data)
                    .collect::<ThingdResult<Vec<_>>>()?
            };
            let cursor_elapsed = elapsed_nanos(cursor_started.elapsed());
            self.queue_diagnostics.lookup_duration_ns = self
                .queue_diagnostics
                .lookup_duration_ns
                .saturating_add(cursor_elapsed);
            self.queue_diagnostics.ready_index_lookup_duration_ns = self
                .queue_diagnostics
                .ready_index_lookup_duration_ns
                .saturating_add(cursor_elapsed);
            if page.is_empty() {
                reached_ready_end = true;
                break;
            }

            let page_job_ids = page
                .iter()
                .map(|(ready_key, value)| {
                    if value.is_empty() {
                        let key_str = String::from_utf8_lossy(ready_key);
                        let parts: Vec<&str> = key_str.splitn(4, '\0').collect();
                        Ok((parts.len() >= 4).then(|| parts[3].to_owned()))
                    } else {
                        self.decode_queue_id(value).map(Some)
                    }
                })
                .collect::<ThingdResult<Vec<_>>>()?;
            for (page_index, ((ready_key, value), job_id)) in
                page.iter().zip(page_job_ids).enumerate()
            {
                self.queue_diagnostics.ready_entries_examined = self
                    .queue_diagnostics
                    .ready_entries_examined
                    .saturating_add(1);
                after_key = Some(ready_key.clone());
                let Some(job_id) = job_id else {
                    continue;
                };
                let queue_key = self.make_queue_key(queue, &job_id);
                let lookup_started = Instant::now();
                let job_data_result = self.queue_jobs.get(&queue_key);
                let lookup_elapsed = elapsed_nanos(lookup_started.elapsed());
                self.queue_diagnostics.lookup_duration_ns = self
                    .queue_diagnostics
                    .lookup_duration_ns
                    .saturating_add(lookup_elapsed);
                self.queue_diagnostics.queue_record_lookup_duration_ns = self
                    .queue_diagnostics
                    .queue_record_lookup_duration_ns
                    .saturating_add(lookup_elapsed);
                let Some(job_data) = value_to_vec(job_data_result?) else {
                    self.queue_diagnostics.stale_index_repairs =
                        self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                    batch.remove_owned(&self.ready_jobs, ready_key.clone());
                    operation_count = operation_count.saturating_add(1);
                    continue;
                };
                let decode_started = Instant::now();
                let job: QueueJob = self.deserialize(&job_data)?;
                self.queue_diagnostics.deserialization_duration_ns = self
                    .queue_diagnostics
                    .deserialization_duration_ns
                    .saturating_add(elapsed_nanos(decode_started.elapsed()));
                if job.status != QueueJobStatus::Ready {
                    self.queue_diagnostics.stale_index_repairs =
                        self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                    batch.remove_owned(&self.ready_jobs, ready_key.clone());
                    operation_count = operation_count.saturating_add(1);
                } else if job.available_at_ms > now {
                    if earliest_delayed_entry.is_none() {
                        earliest_delayed_entry = Some((ready_key.clone(), value.clone()));
                    }
                } else {
                    candidates.push((ready_key.clone(), queue_key, None, job));
                    if candidates.len() >= limit {
                        next_ready_entry = page.get(page_index.saturating_add(1)).cloned();
                        break 'ready_scan;
                    }
                }
            }
        }

        if candidates.len() >= limit && next_ready_entry.is_none() && !reached_ready_end {
            let cursor_started = Instant::now();
            next_ready_entry = self
                .ready_jobs
                .first_prefix_after(&ready_prefix, after_key.as_deref())?
                .map(guard_data)
                .transpose()?;
            let cursor_elapsed = elapsed_nanos(cursor_started.elapsed());
            self.queue_diagnostics.lookup_duration_ns = self
                .queue_diagnostics
                .lookup_duration_ns
                .saturating_add(cursor_elapsed);
            self.queue_diagnostics.ready_index_lookup_duration_ns = self
                .queue_diagnostics
                .ready_index_lookup_duration_ns
                .saturating_add(cursor_elapsed);
        }

        candidates.extend(
            expired
                .into_iter()
                .map(|(ready_key, queue_key, lease_key, job)| {
                    (ready_key, queue_key, Some(lease_key), job)
                }),
        );
        candidates.sort_by(|left, right| left.0.cmp(&right.0));

        let mut completed = Vec::with_capacity(limit.min(candidates.len()));
        let mut requeued_ready_entries = Vec::new();
        for (ready_key, queue_key, lease_key, mut job) in candidates {
            let was_expired = lease_key.is_some();
            if let Some(lease_key) = lease_key {
                lease_count_removed = lease_count_removed.saturating_add(1);
                if let Some(expires_at_ms) = job.lease_expires_at_ms {
                    lease_expirations_removed.push(expires_at_ms);
                }
                batch.remove_owned(&self.lease_jobs, lease_key);
                operation_count = operation_count.saturating_add(1);
            }
            if completed.len() < limit {
                batch.remove_owned(&self.ready_jobs, ready_key);
                job.attempts = job.attempts.saturating_add(1);
                job.leased_at_ms = Some(now);
                let lease_duration_ms = i64::try_from(options.lease_ms).unwrap_or(i64::MAX);
                job.lease_expires_at_ms = Some(now.saturating_add(lease_duration_ms));
                job.lease_id = Some(uuid::Uuid::new_v4().to_string());
                if acknowledge_immediately {
                    job.status = QueueJobStatus::Completed;
                    job.completed_at_ms = Some(now);
                } else {
                    job.status = QueueJobStatus::Leased;
                    job.completed_at_ms = None;
                }
                let encode_started = Instant::now();
                let data = self.serialize(&job)?;
                self.queue_diagnostics.serialization_duration_ns = self
                    .queue_diagnostics
                    .serialization_duration_ns
                    .saturating_add(elapsed_nanos(encode_started.elapsed()));
                batch.insert_owned(&self.queue_jobs, queue_key, data);
                operation_count = operation_count.saturating_add(2);
                if !acknowledge_immediately {
                    let lease_key = self.make_lease_key(
                        queue,
                        job.lease_expires_at_ms.unwrap_or_default(),
                        &job.id,
                    );
                    batch.insert_owned(&self.lease_jobs, lease_key, self.encode_queue_id(&job.id)?);
                    operation_count = operation_count.saturating_add(1);
                    lease_count_added = lease_count_added.saturating_add(1);
                    lease_expirations_added.push(job.lease_expires_at_ms.unwrap_or_default());
                }
                completed.push(job);
            } else if was_expired {
                job.status = QueueJobStatus::Ready;
                job.leased_at_ms = None;
                job.lease_expires_at_ms = None;
                job.lease_id = None;
                let encode_started = Instant::now();
                let data = self.serialize(&job)?;
                self.queue_diagnostics.serialization_duration_ns = self
                    .queue_diagnostics
                    .serialization_duration_ns
                    .saturating_add(elapsed_nanos(encode_started.elapsed()));
                batch.insert_owned(&self.queue_jobs, queue_key, data);
                let ready_value = self.encode_queue_id(&job.id)?;
                batch.insert_owned(&self.ready_jobs, ready_key.clone(), ready_value.clone());
                requeued_ready_entries.push((ready_key, ready_value));
                operation_count = operation_count.saturating_add(2);
            }
        }

        if operation_count > 0 {
            batch
                .commit()
                .map_err(|error| ThingdError::Storage(error.to_string()))?;
            self.apply_queue_lease_delta(queue, lease_count_removed, lease_count_added);
            self.apply_queue_lease_expiration_delta(
                queue,
                &lease_expirations_removed,
                &lease_expirations_added,
            );
            self.queue_diagnostics.transition_count =
                self.queue_diagnostics.transition_count.saturating_add(1);
            self.queue_diagnostics.transition_operations = self
                .queue_diagnostics
                .transition_operations
                .saturating_add(operation_count);
        }
        let mut ready_cursor = earliest_delayed_entry.or(next_ready_entry);
        for (ready_key, ready_value) in requeued_ready_entries {
            if ready_cursor
                .as_ref()
                .is_none_or(|(current_key, _)| ready_key < *current_key)
            {
                ready_cursor = Some((ready_key, ready_value));
            }
        }
        self.queue_ready_cursors
            .insert(queue.to_owned(), ready_cursor);
        Ok(completed)
    }
}

impl QueueStore for PersistentEngine {
    fn ack_job_with_lease(
        &mut self,
        queue: &str,
        id: &str,
        lease_id: &str,
    ) -> ThingdResult<Option<QueueJob>> {
        self.check_queue_lease(queue, id, lease_id)?;
        self.ack_job(queue, id)
    }

    fn nack_job_with_lease(
        &mut self,
        queue: &str,
        id: &str,
        lease_id: &str,
        options: QueueNackOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        self.check_queue_lease(queue, id, lease_id)?;
        self.nack_job_with_options(queue, id, options)
    }

    fn check_queue_lease(&self, queue: &str, id: &str, lease_id: &str) -> ThingdResult<()> {
        let key = self.make_queue_key(queue, id);
        let job = value_to_vec(self.queue_jobs.get(&key)?)
            .map(|data| self.deserialize::<QueueJob>(&data))
            .transpose()?;
        let valid = job.as_ref().is_some_and(|job| {
            job.status == QueueJobStatus::Leased
                && job.lease_id.as_deref() == Some(lease_id)
                && job
                    .lease_expires_at_ms
                    .is_some_and(|expiry| expiry > unix_timestamp_millis())
        });
        if valid {
            Ok(())
        } else {
            Err(ThingdError::Conflict(
                "queue lease is no longer active".to_string(),
            ))
        }
    }

    fn push_job(&mut self, mut job: QueueJob) -> ThingdResult<QueueJob> {
        if job.created_at.is_empty() {
            job.created_at = now_iso_string();
        }
        let key = self.make_queue_key(&job.queue, &job.id);
        if let Some(existing) = value_to_vec(self.queue_jobs.get(&key)?) {
            return self.deserialize(&existing);
        }
        let data = self.serialize(&job)?;
        let ready_entry = if job.status == QueueJobStatus::Ready {
            Some((
                self.make_ready_key(&job.queue, job.priority, &job.created_at, &job.id),
                self.encode_queue_id(&job.id)?,
            ))
        } else {
            None
        };
        let mut batch = self.db.batch();
        batch.insert_owned(&self.queue_jobs, key, data);
        if let Some((rkey, rdata)) = &ready_entry {
            batch.insert(&self.ready_jobs, rkey, rdata);
        }
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        if let Some((ready_key, ready_value)) = ready_entry {
            self.cache_queue_ready_min(&job.queue, ready_key, ready_value);
        }
        self.queue_diagnostics.transition_count =
            self.queue_diagnostics.transition_count.saturating_add(1);
        self.queue_diagnostics.transition_operations = self
            .queue_diagnostics
            .transition_operations
            .saturating_add(if job.status == QueueJobStatus::Ready {
                2
            } else {
                1
            });
        Ok(job)
    }

    fn push_jobs_batch(&mut self, jobs: Vec<QueueJob>) -> ThingdResult<Vec<QueueJob>> {
        let mut results = Vec::with_capacity(jobs.len());
        let mut ready_keys = Vec::new();
        let mut inserted: HashMap<Vec<u8>, QueueJob> = HashMap::new();
        let mut batch = self.db.batch_with_capacity(jobs.len().saturating_mul(2));
        for job in jobs {
            let mut job = job;
            if job.created_at.is_empty() {
                job.created_at = now_iso_string();
            }
            let key = self.make_queue_key(&job.queue, &job.id);
            if let Some(existing) = inserted.get(&key) {
                results.push(existing.clone());
                continue;
            }
            if let Some(existing) = value_to_vec(self.queue_jobs.get(&key)?) {
                results.push(self.deserialize(&existing)?);
                continue;
            }
            let data = self.serialize(&job)?;
            inserted.insert(key.clone(), job.clone());
            batch.insert_owned(&self.queue_jobs, key, data);
            if job.status == QueueJobStatus::Ready {
                let rkey = self.make_ready_key(&job.queue, job.priority, &job.created_at, &job.id);
                let rdata = self.encode_queue_id(&job.id)?;
                batch.insert(&self.ready_jobs, &rkey, &rdata);
                ready_keys.push((job.queue.clone(), rkey, rdata));
            }
            results.push(job);
        }
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        for (queue, ready_key, ready_value) in ready_keys {
            self.cache_queue_ready_min(&queue, ready_key, ready_value);
        }
        self.queue_diagnostics.transition_count =
            self.queue_diagnostics.transition_count.saturating_add(1);
        self.queue_diagnostics.transition_operations = self
            .queue_diagnostics
            .transition_operations
            .saturating_add(inserted.len() as u64 * 2);
        Ok(results)
    }

    fn claim_jobs_with_options(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
        limit: usize,
    ) -> ThingdResult<Vec<QueueJob>> {
        let started = Instant::now();
        let result = self.claim_batch_atomic(queue, options, limit, false);
        let elapsed = elapsed_nanos(started.elapsed());
        if let Ok(jobs) = &result {
            self.queue_diagnostics.claim_count = self
                .queue_diagnostics
                .claim_count
                .saturating_add(jobs.len() as u64);
        }
        self.queue_diagnostics.claim_duration_ns = self
            .queue_diagnostics
            .claim_duration_ns
            .saturating_add(elapsed);
        self.queue_diagnostics.transition_duration_ns = self
            .queue_diagnostics
            .transition_duration_ns
            .saturating_add(elapsed);
        result
    }

    fn claim_job_with_options(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        let started = Instant::now();
        let result = (|| {
            let now = unix_timestamp_millis();
            let acknowledge_immediately = self.queue_claim_mode == QueueClaimMode::ClaimAndAck;

            // Reclaim only leases that can have expired. The old implementation
            // scanned every queue job for every claim, which made large queues
            // quadratic even when only one job was active.
            let lease_prefix = self.make_lease_prefix(queue);
            let mut expiry_batch = self.db.batch();
            let mut expiry_writes = false;
            let mut expired_lease_count = 0_usize;
            let mut expired_lease_expirations = Vec::new();
            let mut expired_ready_keys = Vec::new();
            let mut after_lease_key = None;
            while self.queue_has_expired_leases(queue, now)
                && let Some(kv) = self
                    .lease_jobs
                    .first_prefix_after(&lease_prefix, after_lease_key.as_deref())?
            {
                self.queue_diagnostics.lease_entries_examined = self
                    .queue_diagnostics
                    .lease_entries_examined
                    .saturating_add(1);
                let (lease_key, lease_value) = guard_data(kv)?;
                let expires_at_ms = self.lease_expiration(queue, &lease_key)?;
                if expires_at_ms > now {
                    break;
                }
                after_lease_key = Some(lease_key.clone());
                let job_id = self.decode_queue_id(&lease_value)?;
                let qkey = self.make_queue_key(queue, &job_id);
                let lookup_started = Instant::now();
                let job_data_result = self.queue_jobs.get(&qkey);
                self.queue_diagnostics.lookup_duration_ns = self
                    .queue_diagnostics
                    .lookup_duration_ns
                    .saturating_add(elapsed_nanos(lookup_started.elapsed()));
                let Some(job_data) = value_to_vec(job_data_result?) else {
                    self.queue_diagnostics.stale_index_repairs =
                        self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                    expiry_batch.remove(&self.lease_jobs, lease_key);
                    expiry_writes = true;
                    expired_lease_count = expired_lease_count.saturating_add(1);
                    expired_lease_expirations.push(expires_at_ms);
                    continue;
                };
                let decode_started = Instant::now();
                let mut job: QueueJob = self.deserialize(&job_data)?;
                self.queue_diagnostics.deserialization_duration_ns = self
                    .queue_diagnostics
                    .deserialization_duration_ns
                    .saturating_add(elapsed_nanos(decode_started.elapsed()));
                expiry_batch.remove(&self.lease_jobs, lease_key);
                expiry_writes = true;
                expired_lease_count = expired_lease_count.saturating_add(1);
                expired_lease_expirations.push(expires_at_ms);
                if job.status == QueueJobStatus::Leased
                    && job.lease_expires_at_ms.is_some_and(|exp| exp <= now)
                {
                    job.status = QueueJobStatus::Ready;
                    job.leased_at_ms = None;
                    job.lease_expires_at_ms = None;
                    job.lease_id = None;
                    let encode_started = Instant::now();
                    let data = self.serialize(&job)?;
                    self.queue_diagnostics.serialization_duration_ns = self
                        .queue_diagnostics
                        .serialization_duration_ns
                        .saturating_add(elapsed_nanos(encode_started.elapsed()));
                    let rkey =
                        self.make_ready_key(&job.queue, job.priority, &job.created_at, &job.id);
                    let rdata = self.encode_queue_id(&job.id)?;
                    expiry_batch.insert(&self.queue_jobs, &qkey, &data);
                    expiry_batch.insert(&self.ready_jobs, &rkey, &rdata);
                    expired_ready_keys.push((rkey, rdata));
                }
            }
            if expiry_writes {
                expiry_batch
                    .commit()
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                self.apply_queue_lease_delta(queue, expired_lease_count, 0);
                self.apply_queue_lease_expiration_delta(queue, &expired_lease_expirations, &[]);
                for (ready_key, ready_value) in expired_ready_keys {
                    self.cache_queue_ready_min(queue, ready_key, ready_value);
                }
                self.queue_diagnostics.transition_count =
                    self.queue_diagnostics.transition_count.saturating_add(1);
                self.queue_diagnostics.transition_operations = self
                    .queue_diagnostics
                    .transition_operations
                    .saturating_add(3);
            }

            // Keep a queue-local cursor so repeated claims do not re-read all
            // immutable-table tombstones left by earlier claims.
            let prefix = self.make_ready_prefix(queue);
            let mut after_key = None;
            let mut first_ready_lookup = true;
            let mut earliest_delayed_key = None;
            loop {
                let cursor_started = Instant::now();
                let next = if first_ready_lookup {
                    first_ready_lookup = false;
                    self.first_queue_ready_entry(queue)?
                } else {
                    self.ready_jobs
                        .first_prefix_after(&prefix, after_key.as_deref())?
                        .map(guard_data)
                        .transpose()?
                };
                let cursor_elapsed = elapsed_nanos(cursor_started.elapsed());
                self.queue_diagnostics.lookup_duration_ns = self
                    .queue_diagnostics
                    .lookup_duration_ns
                    .saturating_add(cursor_elapsed);
                self.queue_diagnostics.ready_index_lookup_duration_ns = self
                    .queue_diagnostics
                    .ready_index_lookup_duration_ns
                    .saturating_add(cursor_elapsed);
                let Some((key, value)) = next else {
                    break;
                };
                self.queue_diagnostics.ready_entries_examined = self
                    .queue_diagnostics
                    .ready_entries_examined
                    .saturating_add(1);
                after_key = Some(key.clone());
                let job_id = if value.is_empty() {
                    let key_str = String::from_utf8_lossy(&key);
                    let parts: Vec<&str> = key_str.splitn(4, '\0').collect();
                    if parts.len() < 4 {
                        continue;
                    }
                    parts[3].to_string()
                } else {
                    self.decode_queue_id(&value)?
                };
                let rkey = key;

                // Read full job from queue_jobs
                let qkey = self.make_queue_key(queue, &job_id);
                let lookup_started = Instant::now();
                let job_data_result = self.queue_jobs.get(&qkey);
                let lookup_elapsed = elapsed_nanos(lookup_started.elapsed());
                self.queue_diagnostics.lookup_duration_ns = self
                    .queue_diagnostics
                    .lookup_duration_ns
                    .saturating_add(lookup_elapsed);
                self.queue_diagnostics.queue_record_lookup_duration_ns = self
                    .queue_diagnostics
                    .queue_record_lookup_duration_ns
                    .saturating_add(lookup_elapsed);
                let Some(job_data) = value_to_vec(job_data_result?) else {
                    // Job record missing — remove stale index entry
                    self.queue_diagnostics.stale_index_repairs =
                        self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                    let mut batch = self.db.batch();
                    batch.remove(&self.ready_jobs, &rkey);
                    let next_cursor = self
                        .ready_jobs
                        .first_prefix_after(&prefix, Some(&rkey))?
                        .map(guard_data)
                        .transpose()?;
                    batch
                        .commit()
                        .map_err(|error| ThingdError::Storage(error.to_string()))?;
                    self.queue_ready_cursors
                        .insert(queue.to_owned(), next_cursor);
                    continue;
                };
                let decode_started = Instant::now();
                let mut job: QueueJob = self.deserialize(&job_data)?;
                self.queue_diagnostics.deserialization_duration_ns = self
                    .queue_diagnostics
                    .deserialization_duration_ns
                    .saturating_add(elapsed_nanos(decode_started.elapsed()));
                // Release expired lease if this job was previously leased
                if job.status == QueueJobStatus::Leased
                    && job.lease_expires_at_ms.is_some_and(|exp| exp <= now)
                {
                    job.status = QueueJobStatus::Ready;
                    job.leased_at_ms = None;
                    job.lease_expires_at_ms = None;
                    job.lease_id = None;
                }

                // Skip (and remove) stale entries for completed or dead jobs
                if job.status != QueueJobStatus::Ready {
                    self.queue_diagnostics.stale_index_repairs =
                        self.queue_diagnostics.stale_index_repairs.saturating_add(1);
                    let mut batch = self.db.batch();
                    batch.remove(&self.ready_jobs, &rkey);
                    let next_cursor = self
                        .ready_jobs
                        .first_prefix_after(&prefix, Some(&rkey))?
                        .map(guard_data)
                        .transpose()?;
                    batch
                        .commit()
                        .map_err(|error| ThingdError::Storage(error.to_string()))?;
                    self.queue_ready_cursors
                        .insert(queue.to_owned(), next_cursor);
                    continue;
                }

                // Job is delayed — skip it but keep the index entry so it can be claimed later
                if job.available_at_ms > now {
                    if earliest_delayed_key.is_none() {
                        earliest_delayed_key = Some((rkey, value));
                    }
                    continue;
                }

                // Claim this job
                job.status = QueueJobStatus::Leased;
                job.attempts = job.attempts.saturating_add(1);
                job.leased_at_ms = Some(now);
                let lease_duration_ms = i64::try_from(options.lease_ms).unwrap_or(i64::MAX);
                job.lease_expires_at_ms = Some(now.saturating_add(lease_duration_ms));
                job.lease_id = Some(uuid::Uuid::new_v4().to_string());
                if acknowledge_immediately {
                    job.status = QueueJobStatus::Completed;
                    job.completed_at_ms = Some(now);
                }
                let encode_started = Instant::now();
                let data = self.serialize(&job)?;
                self.queue_diagnostics.serialization_duration_ns = self
                    .queue_diagnostics
                    .serialization_duration_ns
                    .saturating_add(elapsed_nanos(encode_started.elapsed()));
                let mut batch =
                    self.db
                        .batch_with_capacity(if acknowledge_immediately { 2 } else { 3 });
                let next_cursor = self
                    .ready_jobs
                    .first_prefix_after(&prefix, Some(&rkey))?
                    .map(guard_data)
                    .transpose()?;
                batch.remove_owned(&self.ready_jobs, rkey);
                batch.insert_owned(&self.queue_jobs, qkey, data);
                if !acknowledge_immediately {
                    let lease_key = self.make_lease_key(
                        queue,
                        job.lease_expires_at_ms.unwrap_or_default(),
                        &job.id,
                    );
                    let lease_value = self.encode_queue_id(&job.id)?;
                    batch.insert_owned(&self.lease_jobs, lease_key, lease_value);
                }
                batch
                    .commit()
                    .map_err(|error| ThingdError::Storage(error.to_string()))?;
                self.queue_ready_cursors
                    .insert(queue.to_owned(), earliest_delayed_key.or(next_cursor));
                if !acknowledge_immediately {
                    self.apply_queue_lease_delta(queue, 0, 1);
                    self.apply_queue_lease_expiration_delta(
                        queue,
                        &[],
                        &[job.lease_expires_at_ms.unwrap_or_default()],
                    );
                }
                self.queue_diagnostics.transition_count =
                    self.queue_diagnostics.transition_count.saturating_add(1);
                self.queue_diagnostics.transition_operations = self
                    .queue_diagnostics
                    .transition_operations
                    .saturating_add(if acknowledge_immediately { 2 } else { 3 });
                return Ok(Some(job));
            }

            self.queue_ready_cursors
                .insert(queue.to_owned(), earliest_delayed_key);
            Ok(None)
        })();
        let elapsed = started.elapsed().as_nanos();
        self.queue_diagnostics.claim_count = self.queue_diagnostics.claim_count.saturating_add(1);
        self.queue_diagnostics.claim_duration_ns = self
            .queue_diagnostics
            .claim_duration_ns
            .saturating_add(elapsed);
        self.queue_diagnostics.transition_duration_ns = self
            .queue_diagnostics
            .transition_duration_ns
            .saturating_add(elapsed);
        result
    }

    fn claim_and_ack(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        self.queue_claim_mode = QueueClaimMode::ClaimAndAck;
        let result = self.claim_job_with_options(queue, options);
        self.queue_claim_mode = QueueClaimMode::Claim;
        result
    }

    fn claim_and_ack_batch(
        &mut self,
        queue: &str,
        options: QueueClaimOptions,
        limit: usize,
    ) -> ThingdResult<Vec<QueueJob>> {
        self.claim_batch_atomic(queue, options, limit, true)
    }

    fn ack_job(&mut self, queue: &str, id: &str) -> ThingdResult<Option<QueueJob>> {
        let started = Instant::now();
        let result = (|| {
            let key = self.make_queue_key(queue, id);
            let lookup_started = Instant::now();
            let job_data_result = self.queue_jobs.get(&key);
            self.queue_diagnostics.lookup_duration_ns = self
                .queue_diagnostics
                .lookup_duration_ns
                .saturating_add(elapsed_nanos(lookup_started.elapsed()));
            match value_to_vec(job_data_result?) {
                Some(data) => {
                    let decode_started = Instant::now();
                    let mut job: QueueJob = self.deserialize(&data)?;
                    self.queue_diagnostics.deserialization_duration_ns = self
                        .queue_diagnostics
                        .deserialization_duration_ns
                        .saturating_add(elapsed_nanos(decode_started.elapsed()));
                    if job.status != QueueJobStatus::Leased {
                        return Ok(None);
                    }
                    job.status = QueueJobStatus::Completed;
                    job.completed_at_ms = Some(unix_timestamp_millis());
                    let encode_started = Instant::now();
                    let new_data = self.serialize(&job)?;
                    self.queue_diagnostics.serialization_duration_ns = self
                        .queue_diagnostics
                        .serialization_duration_ns
                        .saturating_add(elapsed_nanos(encode_started.elapsed()));
                    let mut batch = self.db.batch_with_capacity(2);
                    batch.insert_owned(&self.queue_jobs, key, new_data);
                    let lease_expiration = job.lease_expires_at_ms;
                    if let Some(expires_at_ms) = lease_expiration {
                        let lease_key = self.make_lease_key(queue, expires_at_ms, id);
                        batch.remove_owned(&self.lease_jobs, lease_key);
                    }
                    batch
                        .commit()
                        .map_err(|error| ThingdError::Storage(error.to_string()))?;
                    if let Some(expires_at_ms) = lease_expiration {
                        self.apply_queue_lease_delta(queue, 1, 0);
                        self.apply_queue_lease_expiration_delta(queue, &[expires_at_ms], &[]);
                    }
                    self.queue_diagnostics.transition_count =
                        self.queue_diagnostics.transition_count.saturating_add(1);
                    self.queue_diagnostics.transition_operations = self
                        .queue_diagnostics
                        .transition_operations
                        .saturating_add(2);
                    Ok(Some(job))
                },
                None => Ok(None),
            }
        })();
        let elapsed = started.elapsed().as_nanos();
        self.queue_diagnostics.ack_count = self.queue_diagnostics.ack_count.saturating_add(1);
        self.queue_diagnostics.ack_duration_ns = self
            .queue_diagnostics
            .ack_duration_ns
            .saturating_add(elapsed);
        self.queue_diagnostics.transition_duration_ns = self
            .queue_diagnostics
            .transition_duration_ns
            .saturating_add(elapsed);
        result
    }

    fn ack_jobs(&mut self, queue: &str, ids: &[String]) -> ThingdResult<Vec<QueueJob>> {
        if ids.len() > MAX_QUEUE_BATCH_ITEMS {
            return Err(ThingdError::InvalidInput(format!(
                "queue ack batch exceeds the maximum of {MAX_QUEUE_BATCH_ITEMS} jobs"
            )));
        }
        let mut unique_ids = std::collections::HashSet::with_capacity(ids.len());
        if ids.iter().any(|id| !unique_ids.insert(id.as_str())) {
            return Err(ThingdError::InvalidInput(
                "queue ack batch contains duplicate job IDs".to_string(),
            ));
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let started = Instant::now();
        let now = unix_timestamp_millis();
        let mut jobs = Vec::with_capacity(ids.len());
        let mut encoded = Vec::with_capacity(ids.len());
        let mut lease_count_removed = 0_usize;
        let mut lease_expirations_removed = Vec::with_capacity(ids.len());
        for id in ids {
            let key = self.make_queue_key(queue, id);
            let Some(data) = value_to_vec(self.queue_jobs.get(&key)?) else {
                return Err(ThingdError::Conflict(format!(
                    "job {id} was not found in queue '{queue}'"
                )));
            };
            let mut job: QueueJob = self.deserialize(&data)?;
            if job.status != QueueJobStatus::Leased {
                return Err(ThingdError::Conflict(format!(
                    "job {id} must be leased before batch ack"
                )));
            }
            job.status = QueueJobStatus::Completed;
            job.completed_at_ms = Some(now);
            if job.lease_expires_at_ms.is_some() {
                lease_count_removed = lease_count_removed.saturating_add(1);
                lease_expirations_removed.push(job.lease_expires_at_ms.unwrap_or_default());
            }
            encoded.push((key, self.serialize(&job)?, job.lease_expires_at_ms));
            jobs.push(job);
        }

        let mut batch = self.db.batch_with_capacity(ids.len().saturating_mul(2));
        for ((key, value, lease_expires_at_ms), id) in encoded.into_iter().zip(ids) {
            batch.insert_owned(&self.queue_jobs, key, value);
            if let Some(expires_at_ms) = lease_expires_at_ms {
                batch.remove_owned(
                    &self.lease_jobs,
                    self.make_lease_key(queue, expires_at_ms, id),
                );
            }
        }
        batch
            .commit()
            .map_err(|error| ThingdError::Storage(error.to_string()))?;
        self.apply_queue_lease_delta(queue, lease_count_removed, 0);
        self.apply_queue_lease_expiration_delta(queue, &lease_expirations_removed, &[]);

        self.queue_diagnostics.ack_count = self
            .queue_diagnostics
            .ack_count
            .saturating_add(ids.len() as u64);
        self.queue_diagnostics.ack_duration_ns = self
            .queue_diagnostics
            .ack_duration_ns
            .saturating_add(elapsed_nanos(started.elapsed()));
        self.queue_diagnostics.transition_count =
            self.queue_diagnostics.transition_count.saturating_add(1);
        self.queue_diagnostics.transition_operations = self
            .queue_diagnostics
            .transition_operations
            .saturating_add(ids.len() as u64 * 2);
        self.queue_diagnostics.transition_duration_ns = self
            .queue_diagnostics
            .transition_duration_ns
            .saturating_add(elapsed_nanos(started.elapsed()));
        Ok(jobs)
    }

    fn nack_job_with_options(
        &mut self,
        queue: &str,
        id: &str,
        options: QueueNackOptions,
    ) -> ThingdResult<Option<QueueJob>> {
        let started = Instant::now();
        let result = (|| {
            let key = self.make_queue_key(queue, id);
            match value_to_vec(self.queue_jobs.get(&key)?) {
                Some(data) => {
                    let mut job: QueueJob = self.deserialize(&data)?;
                    if job.status != QueueJobStatus::Leased {
                        return Ok(None);
                    }
                    let previous_lease_expires_at_ms = job.lease_expires_at_ms;
                    job.last_error = options.error;
                    job.leased_at_ms = None;
                    job.lease_expires_at_ms = None;
                    job.lease_id = None;

                    let is_dead = job.attempts >= job.max_attempts;
                    if is_dead {
                        job.status = QueueJobStatus::Dead;
                        job.dead_at_ms = Some(unix_timestamp_millis());
                    } else {
                        job.status = QueueJobStatus::Ready;
                        job.available_at_ms = unix_timestamp_millis() + options.delay_ms as i64;
                    }

                    let new_data = self.serialize(&job)?;
                    let mut batch = self.db.batch_with_capacity(if is_dead { 2 } else { 3 });
                    batch.insert_owned(&self.queue_jobs, key, new_data);
                    if let Some(expires_at_ms) = previous_lease_expires_at_ms {
                        let lease_key = self.make_lease_key(queue, expires_at_ms, id);
                        batch.remove_owned(&self.lease_jobs, lease_key);
                    }

                    // Re-index if retrying
                    let ready_entry = if is_dead {
                        None
                    } else {
                        Some((
                            self.make_ready_key(&job.queue, job.priority, &job.created_at, &job.id),
                            self.encode_queue_id(&job.id)?,
                        ))
                    };
                    if let Some((rkey, rdata)) = &ready_entry {
                        batch.insert(&self.ready_jobs, rkey, rdata);
                    }

                    batch
                        .commit()
                        .map_err(|error| ThingdError::Storage(error.to_string()))?;
                    if previous_lease_expires_at_ms.is_some() {
                        self.apply_queue_lease_delta(queue, 1, 0);
                        self.apply_queue_lease_expiration_delta(
                            queue,
                            &[previous_lease_expires_at_ms.unwrap_or_default()],
                            &[],
                        );
                    }
                    if let Some((ready_key, ready_value)) = ready_entry {
                        self.cache_queue_ready_min(queue, ready_key, ready_value);
                    }
                    self.queue_diagnostics.transition_count =
                        self.queue_diagnostics.transition_count.saturating_add(1);
                    self.queue_diagnostics.transition_operations = self
                        .queue_diagnostics
                        .transition_operations
                        .saturating_add(if is_dead { 2 } else { 3 });

                    Ok(Some(job))
                },
                None => Ok(None),
            }
        })();
        let elapsed = started.elapsed().as_nanos();
        self.queue_diagnostics.nack_count = self.queue_diagnostics.nack_count.saturating_add(1);
        self.queue_diagnostics.nack_duration_ns = self
            .queue_diagnostics
            .nack_duration_ns
            .saturating_add(elapsed);
        self.queue_diagnostics.transition_duration_ns = self
            .queue_diagnostics
            .transition_duration_ns
            .saturating_add(elapsed);
        result
    }

    fn list_jobs(&self, queue: &str) -> ThingdResult<Vec<QueueJob>> {
        let prefix = self.make_queue_prefix(queue);
        let mut jobs = Vec::new();
        for kv in self.queue_jobs.prefix(&prefix) {
            let (_, value) = guard_data(kv)?;
            jobs.push(self.deserialize(&value)?);
        }
        Ok(jobs)
    }

    fn list_dead_jobs(&self, queue: &str) -> ThingdResult<Vec<QueueJob>> {
        let prefix = self.make_queue_prefix(queue);
        let mut jobs = Vec::new();
        for kv in self.queue_jobs.prefix(&prefix) {
            let (_, value) = guard_data(kv)?;
            let job: QueueJob = self.deserialize(&value)?;
            if job.status == QueueJobStatus::Dead {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    fn list_queues(&self) -> ThingdResult<Vec<String>> {
        let mut queues: Vec<String> = Vec::new();
        for kv in self.queue_jobs.iter() {
            let (_, value) = guard_data(kv)?;
            let job: QueueJob = self.deserialize(&value)?;
            if !queues.contains(&job.queue) {
                queues.push(job.queue);
            }
        }
        Ok(queues)
    }

    fn count_active_jobs(&self) -> ThingdResult<u64> {
        let mut count = 0u64;
        for kv in self.queue_jobs.iter() {
            let (_, value) = guard_data(kv)?;
            let job: QueueJob = self.deserialize(&value)?;
            if job.status == QueueJobStatus::Ready || job.status == QueueJobStatus::Leased {
                count += 1;
            }
        }
        Ok(count)
    }

    fn count_dead_jobs(&self) -> ThingdResult<u64> {
        let mut count = 0u64;
        for kv in self.queue_jobs.iter() {
            let (_, value) = guard_data(kv)?;
            let job: QueueJob = self.deserialize(&value)?;
            if job.status == QueueJobStatus::Dead {
                count += 1;
            }
        }
        Ok(count)
    }
}

// ── Searcher ─────────────────────────────────────────────────────────────────

impl Searcher for PersistentEngine {
    fn search(&self, query: &str, options: SearchOptions) -> ThingdResult<Vec<SearchHit>> {
        let started = std::time::Instant::now();
        let result = (|| {
            #[cfg(feature = "search")]
            if self.maintenance.state != "idle"
                || self.search_rebuild.is_some()
                || self.search_mode == PersistentSearchMode::PersistentNoRebuild
                || self
                    .search_queue
                    .as_ref()
                    .is_some_and(|queue| queue.needs_fallback())
            {
                return self.search_naive(query, options);
            }
            // Try Tantivy search first
            #[cfg(feature = "search")]
            if let (Some(index), Some(reader)) = (&self.search_index, &self.search_reader) {
                return self.search_tantivy(index, reader, query, options);
            }

            // Fallback: naive substring search (same as MemoryEngine)
            self.search_naive(query, options)
        })();
        self.db
            .record_ram_search(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        result
    }
}

fn normalize_search_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect()
}

impl PersistentEngine {
    #[cfg(feature = "search")]
    fn record_search_mutation(&mut self, key: String, mutation: SearchReplayMutation) {
        let Some(progress) = self.search_rebuild.as_mut() else {
            return;
        };
        if progress.replay.len() >= SEARCH_REBUILD_REPLAY_LIMIT
            && !progress.replay.contains_key(&key)
        {
            progress.replay_overflow = true;
            return;
        }
        progress.replay.insert(key, mutation);
    }

    #[cfg(feature = "search")]
    fn record_search_mutation_lazy(
        &mut self,
        key: impl FnOnce() -> String,
        mutation: SearchReplayMutation,
    ) {
        if self.search_rebuild.is_some() {
            self.record_search_mutation(key(), mutation);
        }
    }

    #[cfg(feature = "search")]
    fn replay_search_mutation(
        &self,
        key: &str,
        mutation: SearchReplayMutation,
    ) -> ThingdResult<()> {
        match mutation {
            SearchReplayMutation::UpsertObject => {
                let Some((collection, id)) = key.strip_prefix("object:").and_then(|value| {
                    value
                        .split_once('/')
                        .map(|(collection, id)| (collection.to_string(), id.to_string()))
                }) else {
                    return Ok(());
                };
                let object_key = self.make_object_key(&collection, &id);
                if let Some(value) = value_to_vec(self.objects.get(&object_key)?) {
                    let object: MemoryObject = self.deserialize(&value)?;
                    self.index_object_for_search_with_commit(&object, false);
                } else {
                    self.delete_object_from_search_index(&collection, &id);
                }
            },
            SearchReplayMutation::DeleteObject => {
                let Some((collection, id)) = key.strip_prefix("object:").and_then(|value| {
                    value
                        .split_once('/')
                        .map(|(collection, id)| (collection.to_string(), id.to_string()))
                }) else {
                    return Ok(());
                };
                self.delete_object_from_search_index(&collection, &id);
            },
            SearchReplayMutation::UpsertEvent => {
                let Some(value) = key.strip_prefix("event:") else {
                    return Ok(());
                };
                let Some((stream, sequence)) = value.rsplit_once('/') else {
                    return Ok(());
                };
                let Ok(sequence) = sequence.parse::<u64>() else {
                    return Ok(());
                };
                let event_key = self.make_event_key(stream, sequence);
                if let Some(value) = value_to_vec(self.events.get(&event_key)?) {
                    let event: MemoryEvent = self.deserialize(&value)?;
                    self.index_event_for_search_with_commit(&event, false);
                } else {
                    self.delete_event_from_search_index(stream, sequence);
                }
            },
            SearchReplayMutation::DeleteEvent => {
                let Some(value) = key.strip_prefix("event:") else {
                    return Ok(());
                };
                let Some((stream, sequence)) = value.rsplit_once('/') else {
                    return Ok(());
                };
                if let Ok(sequence) = sequence.parse::<u64>() {
                    self.delete_event_from_search_index(stream, sequence);
                }
            },
        }
        Ok(())
    }

    #[cfg(feature = "search")]
    fn index_object_for_search(&self, object: &MemoryObject) {
        if self.search_mode == PersistentSearchMode::PersistentNoRebuild {
            return;
        }
        if let Some(queue) = &self.search_queue {
            queue.enqueue(
                format!("object:{}/{}", object.key.collection, object.key.id),
                SearchIndexMutation::UpsertObject {
                    collection: object.key.collection.clone(),
                    id: object.key.id.clone(),
                    body: object.body.clone(),
                },
            );
        }
    }

    #[cfg(feature = "search")]
    fn index_object_for_search_with_commit(&self, object: &MemoryObject, commit: bool) {
        let Some(ref index) = self.search_index else {
            return;
        };
        let schema = index.schema();
        let doc_key_field = schema.get_field("doc_key").unwrap();
        let body_field = schema.get_field("body").unwrap();
        let collection_field = schema.get_field("collection").unwrap();
        let id_field = schema.get_field("id").unwrap();
        let kind_field = schema.get_field("kind").unwrap();

        let Some(ref writer) = self.search_writer else {
            return;
        };
        let Ok(mut writer) = writer.lock() else {
            return;
        };

        let doc_key = format!("{}/{}", object.key.collection, object.key.id);
        // Remove existing document with the same doc_key to prevent duplicates
        let term = tantivy::Term::from_field_text(doc_key_field, &doc_key);
        let _ = writer.delete_term(term);

        let mut doc = tantivy::TantivyDocument::new();
        doc.add_text(doc_key_field, &doc_key);
        doc.add_text(collection_field, &object.key.collection);
        doc.add_text(id_field, &object.key.id);
        doc.add_text(body_field, &object.body);
        doc.add_text(kind_field, "object");

        let _ = writer.add_document(doc);
        if commit {
            let _ = writer.commit();
            drop(writer);
            self.reload_search_reader();
        }
    }

    #[cfg(feature = "search")]
    fn index_event_for_search(&self, event: &MemoryEvent) {
        if self.search_mode == PersistentSearchMode::PersistentNoRebuild {
            return;
        }
        if let Some(queue) = &self.search_queue {
            queue.enqueue(
                format!("event:{}/{}", event.stream, event.sequence),
                SearchIndexMutation::UpsertEvent {
                    stream: event.stream.clone(),
                    sequence: event.sequence,
                    body: event.body.clone(),
                },
            );
        }
    }

    #[cfg(feature = "search")]
    fn index_event_for_search_with_commit(&self, event: &MemoryEvent, commit: bool) {
        let Some(ref index) = self.search_index else {
            return;
        };
        let schema = index.schema();
        let doc_key_field = schema.get_field("doc_key").unwrap();
        let body_field = schema.get_field("body").unwrap();
        let collection_field = schema.get_field("collection").unwrap();
        let id_field = schema.get_field("id").unwrap();
        let kind_field = schema.get_field("kind").unwrap();

        let Some(ref writer) = self.search_writer else {
            return;
        };
        let Ok(mut writer) = writer.lock() else {
            return;
        };

        let mut doc = tantivy::TantivyDocument::new();
        let doc_key = format!("event:{}/{}", event.stream, event.sequence);
        doc.add_text(doc_key_field, &doc_key);
        doc.add_text(collection_field, &event.stream);
        doc.add_text(id_field, event.sequence.to_string());
        doc.add_text(body_field, &event.body);
        doc.add_text(kind_field, "event");

        let _ = writer.add_document(doc);
        if commit {
            let _ = writer.commit();
            drop(writer);
            self.reload_search_reader();
        }
    }

    #[cfg(feature = "search")]
    fn commit_search_index(&self) {
        let Some(ref writer) = self.search_writer else {
            return;
        };
        let Ok(mut writer) = writer.lock() else {
            return;
        };
        let _ = writer.commit();
        drop(writer);
        self.reload_search_reader();
    }

    #[cfg(feature = "search")]
    fn reload_search_reader(&self) {
        if let Some(ref reader) = self.search_reader
            && let Ok(reader) = reader.lock()
        {
            let _ = reader.reload();
        }
    }

    #[cfg(feature = "search")]
    fn delete_event_from_search_index(&self, stream: &str, sequence: u64) {
        let Some(ref index) = self.search_index else {
            return;
        };
        let schema = index.schema();
        let doc_key_field = schema.get_field("doc_key").unwrap();

        let Some(ref writer) = self.search_writer else {
            return;
        };
        let Ok(mut writer) = writer.lock() else {
            return;
        };

        let doc_key = format!("event:{stream}/{sequence}");
        let term = tantivy::Term::from_field_text(doc_key_field, &doc_key);
        let _ = writer.delete_term(term);
        let _ = writer.commit();
        drop(writer);
        self.reload_search_reader();
    }

    #[cfg(feature = "search")]
    fn enqueue_delete_event_for_search(&self, stream: &str, sequence: u64) {
        if self.search_mode == PersistentSearchMode::PersistentNoRebuild {
            return;
        }
        if let Some(queue) = &self.search_queue {
            queue.enqueue(
                format!("event:{stream}/{sequence}"),
                SearchIndexMutation::DeleteEvent {
                    stream: stream.to_string(),
                    sequence,
                },
            );
        }
    }

    #[cfg(feature = "search")]
    fn enqueue_delete_object_for_search(&self, collection: &str, id: &str) {
        if self.search_mode == PersistentSearchMode::PersistentNoRebuild {
            return;
        }
        if let Some(queue) = &self.search_queue {
            queue.enqueue(
                format!("object:{collection}/{id}"),
                SearchIndexMutation::DeleteObject {
                    collection: collection.to_string(),
                    id: id.to_string(),
                },
            );
        }
    }

    #[cfg(feature = "search")]
    fn delete_events_from_search_index(&mut self, events: &[(String, u64)]) {
        if events.is_empty() {
            return;
        }
        for (stream, sequence) in events {
            self.record_search_mutation(
                format!("event:{stream}/{sequence}"),
                SearchReplayMutation::DeleteEvent,
            );
            self.enqueue_delete_event_for_search(stream, *sequence);
        }
    }

    #[cfg(feature = "search")]
    fn delete_object_from_search_index(&self, collection: &str, id: &str) {
        let Some(ref index) = self.search_index else {
            return;
        };
        let schema = index.schema();
        let doc_key_field = schema.get_field("doc_key").unwrap();

        let Some(ref writer) = self.search_writer else {
            return;
        };
        let Ok(mut writer) = writer.lock() else {
            return;
        };

        let doc_key = format!("{collection}/{id}");
        let term = tantivy::Term::from_field_text(doc_key_field, &doc_key);
        let _ = writer.delete_term(term);
        let _ = writer.commit();
        drop(writer);
        self.reload_search_reader();
    }

    #[cfg(feature = "search")]
    fn search_tantivy(
        &self,
        index: &tantivy::Index,
        reader: &Arc<Mutex<tantivy::IndexReader>>,
        query: &str,
        options: SearchOptions,
    ) -> ThingdResult<Vec<SearchHit>> {
        use tantivy::query::QueryParser;
        use tantivy::schema::Value;

        let reader = reader
            .lock()
            .map_err(|_| ThingdError::Storage("search reader lock poisoned".to_string()))?;
        let searcher = reader.searcher();
        let schema = index.schema();

        let body_field = schema.get_field("body").unwrap();
        let collection_field = schema.get_field("collection").unwrap();
        let id_field = schema.get_field("id").unwrap();
        let kind_field = schema.get_field("kind").unwrap();

        let mut parser = QueryParser::for_index(index, vec![body_field]);
        parser.set_conjunction_by_default();

        let tantivy_query = parser
            .parse_query(query)
            .map_err(|e| ThingdError::InvalidInput(e.to_string()))?;

        let limit = options.limit.unwrap_or(10).min(1000);
        if limit == 0 {
            return Ok(Vec::new());
        }

        let collector = FilteredSearchCollector {
            limit,
            hits: Arc::new(Mutex::new(BinaryHeap::with_capacity(limit))),
            collections: options.collections,
            filter: options.filter,
            collection_field,
            body_field,
        };
        let doc_ids = searcher
            .search(&tantivy_query, &collector)
            .map_err(|e| ThingdError::Storage(e.to_string()))?;

        let mut hits = Vec::new();

        for candidate in doc_ids {
            let score = candidate.score;
            let doc = searcher
                .doc::<tantivy::TantivyDocument>(candidate.address)
                .map_err(|e| ThingdError::Storage(e.to_string()))?;

            let collection = doc
                .get_first(collection_field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let id = doc
                .get_first(id_field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let body = doc
                .get_first(body_field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let kind = doc
                .get_first(kind_field)
                .and_then(|v| v.as_str())
                .unwrap_or("object")
                .to_string();

            let col = collection.clone();
            let doc_id = id.clone();
            let doc_body = body.clone();

            if kind == "object"
                && let Some(obj_data) = self
                    .objects
                    .get(self.make_object_key(&col, &doc_id))
                    .ok()
                    .and_then(value_to_vec)
                && let Ok(obj) = self.deserialize::<MemoryObject>(&obj_data)
            {
                hits.push(SearchHit {
                    kind: "object".to_string(),
                    collection: col,
                    id: doc_id,
                    text: doc_body.clone(),
                    score: score.into(),
                    body: doc_body,
                    version: Some(obj.version),
                    created_at: obj.created_at,
                    updated_at: Some(obj.updated_at),
                    event_type: None,
                });
            } else if kind == "event"
                && let Ok(seq) = id.parse::<u64>()
                && let Some(ev_data) = self
                    .events
                    .get(self.make_event_key(&collection, seq))
                    .ok()
                    .and_then(value_to_vec)
                && let Ok(event) = self.deserialize::<MemoryEvent>(&ev_data)
            {
                hits.push(SearchHit {
                    kind: "event".to_string(),
                    collection: collection.clone(),
                    id: seq.to_string(),
                    text: body.clone(),
                    score: score.into(),
                    body,
                    version: None,
                    created_at: event.created_at,
                    updated_at: None,
                    event_type: Some(event.event_type),
                });
            }
        }

        drop(reader);
        Ok(hits)
    }

    fn search_naive(&self, query: &str, options: SearchOptions) -> ThingdResult<Vec<SearchHit>> {
        let query_words: Vec<String> = query
            .split_whitespace()
            .map(normalize_search_text)
            .filter(|w: &String| !w.is_empty())
            .collect();

        if query_words.is_empty() {
            return Ok(Vec::new());
        }

        let mut hits = Vec::new();

        for kv in self.objects.iter() {
            let (_, value) = guard_data(kv)?;
            let object: MemoryObject = self.deserialize(&value)?;

            if let Some(ref collections) = options.collections
                && !collections.contains(&object.key.collection)
            {
                continue;
            }

            if let Some(ref filter) = options.filter
                && !matches_filter_memory(&object.body, filter)
            {
                continue;
            }

            let text_to_search = normalize_search_text(&format!(
                "{} {} {}",
                object.key.collection, object.key.id, object.body
            ));
            let matches_all = query_words.iter().all(|word| text_to_search.contains(word));

            if matches_all {
                hits.push(SearchHit {
                    kind: "object".to_string(),
                    collection: object.key.collection.clone(),
                    id: object.key.id.clone(),
                    text: object.body.clone(),
                    score: 1.0,
                    body: object.body.clone(),
                    version: Some(object.version),
                    created_at: object.created_at.clone(),
                    updated_at: Some(object.updated_at),
                    event_type: None,
                });
            }
        }

        for kv in self.events.iter() {
            let (_, value) = guard_data(kv)?;
            let event: MemoryEvent = self.deserialize(&value)?;

            if let Some(ref collections) = options.collections
                && !collections.contains(&event.stream)
            {
                continue;
            }

            if let Some(ref filter) = options.filter
                && !matches_filter_memory(&event.body, filter)
            {
                continue;
            }

            let text_to_search = normalize_search_text(&format!(
                "{} {} {}",
                event.stream, event.event_type, event.body
            ));
            let matches_all = query_words.iter().all(|word| text_to_search.contains(word));

            if matches_all {
                hits.push(SearchHit {
                    kind: "event".to_string(),
                    collection: event.stream.clone(),
                    id: event.sequence.to_string(),
                    text: event.body.clone(),
                    score: 1.0,
                    body: event.body.clone(),
                    version: None,
                    created_at: event.created_at.clone(),
                    updated_at: None,
                    event_type: Some(event.event_type),
                });
            }
        }

        if let Some(limit) = options.limit {
            hits.truncate(limit);
        }

        Ok(hits)
    }
}

#[cfg(feature = "search")]
#[derive(Clone, Copy, Debug)]
struct RankedSearchDoc {
    score: f32,
    address: tantivy::DocAddress,
}

#[cfg(feature = "search")]
impl PartialEq for RankedSearchDoc {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.address == other.address
    }
}

#[cfg(feature = "search")]
impl Eq for RankedSearchDoc {}

#[cfg(feature = "search")]
impl PartialOrd for RankedSearchDoc {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

#[cfg(feature = "search")]
impl Ord for RankedSearchDoc {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // BinaryHeap keeps the least relevant retained hit at its root.
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.address.cmp(&other.address))
    }
}

#[cfg(feature = "search")]
fn retain_top_search_hit(
    hits: &mut BinaryHeap<RankedSearchDoc>,
    candidate: RankedSearchDoc,
    limit: usize,
) {
    if hits.len() < limit {
        hits.push(candidate);
    } else if hits.peek().is_some_and(|worst| candidate < *worst) {
        hits.pop();
        hits.push(candidate);
    }
}

#[cfg(feature = "search")]
struct FilteredSearchCollector {
    limit: usize,
    hits: Arc<Mutex<BinaryHeap<RankedSearchDoc>>>,
    collections: Option<Vec<String>>,
    filter: Option<Value>,
    collection_field: tantivy::schema::Field,
    body_field: tantivy::schema::Field,
}

#[cfg(feature = "search")]
struct FilteredSearchSegmentHits {
    error: Option<String>,
}

#[cfg(feature = "search")]
struct FilteredSearchSegmentCollector {
    limit: usize,
    segment_ord: tantivy::SegmentOrdinal,
    store_reader: Option<tantivy::store::StoreReader>,
    hits: Arc<Mutex<BinaryHeap<RankedSearchDoc>>>,
    collections: Option<Vec<String>>,
    filter: Option<Value>,
    collection_field: tantivy::schema::Field,
    body_field: tantivy::schema::Field,
    error: Option<String>,
}

#[cfg(feature = "search")]
impl tantivy::collector::Collector for FilteredSearchCollector {
    type Fruit = Vec<RankedSearchDoc>;
    type Child = FilteredSearchSegmentCollector;

    fn for_segment(
        &self,
        segment_ord: tantivy::SegmentOrdinal,
        segment: &tantivy::SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let store_reader = if self.collections.is_some() || self.filter.is_some() {
            Some(segment.get_store_reader(8)?)
        } else {
            None
        };
        Ok(FilteredSearchSegmentCollector {
            limit: self.limit,
            segment_ord,
            store_reader,
            hits: Arc::clone(&self.hits),
            collections: self.collections.clone(),
            filter: self.filter.clone(),
            collection_field: self.collection_field,
            body_field: self.body_field,
            error: None,
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<FilteredSearchSegmentHits>,
    ) -> tantivy::Result<Self::Fruit> {
        for segment in segment_fruits {
            if let Some(error) = segment.error {
                return Err(tantivy::TantivyError::InvalidArgument(format!(
                    "failed to read stored search document while applying filters: {error}"
                )));
            }
        }
        let mut ranked_hits = {
            let mut hits = self.hits.lock().map_err(|_| {
                tantivy::TantivyError::InvalidArgument(
                    "filtered search result heap was poisoned".to_string(),
                )
            })?;
            std::mem::take(&mut *hits).into_vec()
        };
        ranked_hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.address.cmp(&b.address))
        });
        Ok(ranked_hits)
    }
}

#[cfg(feature = "search")]
impl tantivy::collector::SegmentCollector for FilteredSearchSegmentCollector {
    type Fruit = FilteredSearchSegmentHits;

    fn collect(&mut self, doc_id: tantivy::DocId, score: tantivy::Score) {
        if self.error.is_some() {
            return;
        }

        if self.collections.is_some() || self.filter.is_some() {
            use tantivy::schema::Value as _;
            let Some(store_reader) = self.store_reader.as_ref() else {
                self.error = Some("search filter is missing its stored-field reader".to_string());
                return;
            };
            let doc = match store_reader.get::<tantivy::TantivyDocument>(doc_id) {
                Ok(doc) => doc,
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                },
            };

            if let Some(collections) = &self.collections {
                let collection = doc
                    .get_first(self.collection_field)
                    .and_then(|value| value.as_str());
                if !collection.is_some_and(|value| collections.iter().any(|c| c == value)) {
                    return;
                }
            }

            if let Some(filter) = &self.filter {
                let body = doc
                    .get_first(self.body_field)
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if !matches_filter_memory(body, filter) {
                    return;
                }
            }
        }

        if let Ok(mut hits) = self.hits.lock() {
            retain_top_search_hit(
                &mut hits,
                RankedSearchDoc {
                    score,
                    address: tantivy::DocAddress::new(self.segment_ord, doc_id),
                },
                self.limit,
            );
        } else {
            self.error = Some("filtered search result heap was poisoned".to_string());
        }
    }

    fn harvest(self) -> Self::Fruit {
        FilteredSearchSegmentHits { error: self.error }
    }
}

// ── LinkStore ────────────────────────────────────────────────────────────────

impl LinkStore for PersistentEngine {
    fn create_link(&mut self, mut link: Link) -> ThingdResult<Link> {
        let id = self.next_link_id.fetch_add(1, Ordering::Relaxed);
        link.id = format!("link-{id}");
        if link.created_at.is_empty() {
            link.created_at = now_iso_string();
        }

        let data = self.serialize(&link)?;

        let link_id_key = self.make_link_id_key(&link.id);
        let index_data = self.serialize(&link.id)?;
        let mut batch = self.db.batch();
        batch.insert(&self.links_by_id, &link_id_key, &data);
        batch.insert(
            &self.links_from,
            self.make_link_from_key(&link.from_ref, &link.link_type, &link.id),
            &index_data,
        );
        batch.insert(
            &self.links_to,
            self.make_link_to_key(&link.to_ref, &link.link_type, &link.id),
            &index_data,
        );
        batch.commit()?;

        Ok(link)
    }

    fn import_link(&mut self, link: Link) -> ThingdResult<Link> {
        if link.id.is_empty() {
            return Err(ThingdError::InvalidInput(
                "Link id is required for import".to_string(),
            ));
        }
        if let Some(existing) = self.get_link(&link.id)? {
            if existing == link {
                return Ok(link);
            }
            return Err(ThingdError::Conflict(format!(
                "Link '{}' already exists with different data",
                link.id
            )));
        }

        let data = self.serialize(&link)?;
        let link_id_key = self.make_link_id_key(&link.id);
        let index_data = self.serialize(&link.id)?;
        let mut batch = self.db.batch();
        batch.insert(&self.links_by_id, &link_id_key, &data);
        batch.insert(
            &self.links_from,
            self.make_link_from_key(&link.from_ref, &link.link_type, &link.id),
            &index_data,
        );
        batch.insert(
            &self.links_to,
            self.make_link_to_key(&link.to_ref, &link.link_type, &link.id),
            &index_data,
        );
        batch.commit()?;
        if let Some(sequence) = link
            .id
            .strip_prefix("link-")
            .and_then(|id| id.parse::<u64>().ok())
        {
            self.next_link_id.fetch_max(sequence + 1, Ordering::Relaxed);
        }
        Ok(link)
    }

    fn list_links(&self, offset: usize, limit: usize) -> ThingdResult<Vec<Link>> {
        let mut links = Vec::new();
        for (index, entry) in self.links_by_id.iter().enumerate() {
            if index < offset {
                continue;
            }
            if links.len() >= limit {
                break;
            }
            let (_, value) = guard_data(entry)?;
            if !value.is_empty() {
                links.push(self.deserialize(&value)?);
            }
        }
        links.sort_by(|left: &Link, right: &Link| left.id.cmp(&right.id));
        Ok(links)
    }

    fn delete_link(&mut self, id: &str) -> ThingdResult<bool> {
        let link_id_key = self.make_link_id_key(id);
        if let Some(data) = value_to_vec(self.links_by_id.get(&link_id_key)?) {
            let link: Link = self.deserialize(&data)?;
            let mut batch = self.db.batch();
            batch.remove(&self.links_by_id, &link_id_key);
            batch.remove(
                &self.links_from,
                self.make_link_from_key(&link.from_ref, &link.link_type, id),
            );
            batch.remove(
                &self.links_to,
                self.make_link_to_key(&link.to_ref, &link.link_type, id),
            );
            batch.commit()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_link(&self, id: &str) -> ThingdResult<Option<Link>> {
        match value_to_vec(self.links_by_id.get(self.make_link_id_key(id))?) {
            Some(data) => Ok(Some(self.deserialize(&data)?)),
            None => Ok(None),
        }
    }

    fn get_neighbors(
        &self,
        reference: &str,
        direction: LinkDirection,
        options: LinkQueryOptions,
    ) -> ThingdResult<Vec<Link>> {
        let mut results: Vec<Link> = Vec::new();
        let outgoing_prefix = self.make_link_from_prefix(reference);
        let incoming_prefix = self.make_link_to_prefix(reference);

        if direction == LinkDirection::Outgoing || direction == LinkDirection::Both {
            for kv in self.links_from.prefix(&outgoing_prefix) {
                let (key, value) = guard_data(kv)?;
                let link_id = if value.is_empty() {
                    let key_str = String::from_utf8_lossy(&key);
                    key_str.splitn(3, '\0').nth(2).unwrap_or("").to_string()
                } else {
                    self.deserialize::<String>(&value)?
                };
                if let Some(data) =
                    value_to_vec(self.links_by_id.get(self.make_link_id_key(&link_id))?)
                {
                    let link: Link = self.deserialize(&data)?;
                    if options
                        .link_type
                        .as_ref()
                        .is_none_or(|link_type| link.link_type == *link_type)
                    {
                        results.push(link);
                    }
                }
            }
        }

        if direction == LinkDirection::Incoming || direction == LinkDirection::Both {
            for kv in self.links_to.prefix(&incoming_prefix) {
                let (key, value) = guard_data(kv)?;
                let link_id = if value.is_empty() {
                    let key_str = String::from_utf8_lossy(&key);
                    key_str.splitn(3, '\0').nth(2).unwrap_or("").to_string()
                } else {
                    self.deserialize::<String>(&value)?
                };
                if let Some(data) =
                    value_to_vec(self.links_by_id.get(self.make_link_id_key(&link_id))?)
                {
                    let link: Link = self.deserialize(&data)?;
                    if options
                        .link_type
                        .as_ref()
                        .is_none_or(|link_type| link.link_type == *link_type)
                    {
                        results.push(link);
                    }
                }
            }
        }

        if let Some(limit) = options.limit {
            results.truncate(limit);
        }

        Ok(results)
    }

    fn count_links(&self) -> ThingdResult<u64> {
        let mut count = 0u64;
        for kv in self.links_by_id.iter() {
            let _ = kv;
            count += 1;
        }
        Ok(count)
    }
}

// ── AggregateStore ───────────────────────────────────────────────────────────

impl AggregateStore for PersistentEngine {
    fn aggregate(
        &self,
        collection: &str,
        options: &AggregateOptions,
    ) -> ThingdResult<AggregateResult> {
        let prefix = self.make_object_prefix(collection);
        let mut objects: Vec<MemoryObject> = Vec::new();

        for kv in self.objects.prefix(&prefix) {
            let (_, value) = guard_data(kv)?;
            let obj: MemoryObject = self.deserialize(&value)?;

            if options.filter.is_empty() {
                objects.push(obj);
            } else {
                let Ok(body) = serde_json::from_str::<serde_json::Value>(&obj.body) else {
                    continue;
                };
                let matches = options
                    .filter
                    .iter()
                    .all(|(key, expected)| body.get(key.as_str()).is_some_and(|v| v == expected));
                if matches {
                    objects.push(obj);
                }
            }
        }

        if let Some(group_field) = &options.group_by {
            let mut groups: HashMap<String, Vec<MemoryObject>> = HashMap::new();
            for obj in &objects {
                let key = extract_field_str(&obj.body, group_field);
                groups.entry(key).or_default().push(obj.clone());
            }

            let mut group_results: Vec<AggregateGroupResult> = groups
                .iter()
                .map(|(key, objs)| AggregateGroupResult {
                    key: key.clone(),
                    value: compute_aggregate(objs, options.function, options.field.as_deref()),
                })
                .collect();
            group_results.sort_by(|a, b| {
                b.value
                    .partial_cmp(&a.value)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            let total = group_results.iter().map(|g| g.value).sum();

            Ok(AggregateResult {
                total,
                groups: group_results,
            })
        } else {
            let total = compute_aggregate(&objects, options.function, options.field.as_deref());
            Ok(AggregateResult {
                total,
                groups: vec![],
            })
        }
    }

    fn timeseries(
        &self,
        collection: &str,
        options: &TimeSeriesOptions,
    ) -> ThingdResult<TimeSeriesResult> {
        let prefix = self.make_object_prefix(collection);
        let mut bucket_map: HashMap<String, Vec<f64>> = HashMap::new();

        for kv in self.objects.prefix(&prefix) {
            let (_, value) = guard_data(kv)?;
            let obj: MemoryObject = self.deserialize(&value)?;

            if !options.filter.is_empty() {
                let Ok(body) = serde_json::from_str::<serde_json::Value>(&obj.body) else {
                    continue;
                };
                let matches = options
                    .filter
                    .iter()
                    .all(|(key, expected)| body.get(key.as_str()).is_some_and(|v| v == expected));
                if !matches {
                    continue;
                }
            }

            let bucket_label = bucket_label_for_date(&obj.created_at, options.bucket);

            if let Some(ref from) = options.from
                && bucket_label.as_str() < from.as_str()
            {
                continue;
            }
            if let Some(ref to) = options.to
                && bucket_label.as_str() > to.as_str()
            {
                continue;
            }

            if options.function == AggregateFunction::Count {
                bucket_map.entry(bucket_label).or_default().push(1.0);
            } else if let Some(ref field) = options.field
                && let Ok(body) = serde_json::from_str::<serde_json::Value>(&obj.body)
                && let Some(val) = body.get(field.as_str()).and_then(serde_json::Value::as_f64)
            {
                bucket_map.entry(bucket_label).or_default().push(val);
            }
        }

        let mut bucket_list: Vec<(String, f64)> = bucket_map
            .into_iter()
            .map(|(label, values)| {
                let value = match options.function {
                    AggregateFunction::Count => values.len() as f64,
                    AggregateFunction::Sum => values.iter().sum(),
                    AggregateFunction::Avg => {
                        if values.is_empty() {
                            0.0
                        } else {
                            values.iter().sum::<f64>() / values.len() as f64
                        }
                    },
                    AggregateFunction::Min => values.iter().copied().fold(f64::MAX, f64::min),
                    AggregateFunction::Max => {
                        values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                    },
                };
                (label, value)
            })
            .collect();

        bucket_list.sort_by(|a, b| a.0.cmp(&b.0));

        let buckets: Vec<TimeSeriesBucket> = bucket_list
            .into_iter()
            .map(|(label, value)| TimeSeriesBucket { label, value })
            .collect();

        Ok(TimeSeriesResult { buckets })
    }
}

// ── VectorStore ──────────────────────────────────────────────────────────────

impl crate::store::VectorStore for PersistentEngine {
    fn vector_search(
        &self,
        collection: &str,
        query_vector: &[f32],
        options: VectorSearchOptions,
    ) -> ThingdResult<Vec<VectorSearchHit>> {
        if query_vector.is_empty() {
            return Err(ThingdError::InvalidInput(
                "query vector must not be empty".to_string(),
            ));
        }

        #[cfg(not(feature = "vectors"))]
        {
            let _ = (collection, query_vector, options);
            Ok(vec![])
        }

        #[cfg(feature = "vectors")]
        {
            let prefix = self.make_vector_prefix(collection);
            let mut candidates: Vec<(f64, String)> = Vec::new();

            for kv in self.vectors.prefix(&prefix) {
                let (physical_key, value) = guard_data(kv)?;
                let stored = self.decode_vector_record(&value, &physical_key, collection)?;

                if stored.vector.len() != query_vector.len() {
                    return Err(ThingdError::InvalidInput(format!(
                        "query vector dimension {} does not match stored vector dimension {}",
                        query_vector.len(),
                        stored.vector.len()
                    )));
                }

                let score = crate::cosine_similarity(query_vector, &stored.vector);
                candidates.push((score, stored.id));
            }

            // With no filter, keep only the best existing objects in a bounded
            // heap. Preserve scan order for equal scores. Non-finite scores use
            // the original stable-sort path below.
            if let Some(limit) = options.top_k
                && options.filter.is_none()
                && candidates.iter().all(|(score, _)| score.is_finite())
            {
                struct RankedHit {
                    order: usize,
                    hit: VectorSearchHit,
                }
                impl PartialEq for RankedHit {
                    fn eq(&self, other: &Self) -> bool {
                        self.cmp(other) == std::cmp::Ordering::Equal
                    }
                }
                impl Eq for RankedHit {}
                impl PartialOrd for RankedHit {
                    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                        Some(self.cmp(other))
                    }
                }
                impl Ord for RankedHit {
                    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                        other
                            .hit
                            .score
                            .partial_cmp(&self.hit.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| self.order.cmp(&other.order))
                    }
                }
                let mut best = std::collections::BinaryHeap::<RankedHit>::new();
                for (order, (score, id)) in candidates.into_iter().enumerate() {
                    if limit == 0
                        || best
                            .peek()
                            .is_some_and(|worst| best.len() == limit && score <= worst.hit.score)
                    {
                        continue;
                    }
                    let Some(value) = self.get_object(collection, &id)? else {
                        continue;
                    };
                    best.push(RankedHit {
                        order,
                        hit: VectorSearchHit { id, score, value },
                    });
                    if best.len() > limit {
                        best.pop();
                    }
                }
                let mut best = best.into_vec();
                best.sort_by(|a, b| {
                    b.hit
                        .score
                        .partial_cmp(&a.hit.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.order.cmp(&b.order))
                });
                return Ok(best.into_iter().map(|ranked| ranked.hit).collect());
            }

            candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

            let mut hits: Vec<VectorSearchHit> = Vec::with_capacity(
                options
                    .top_k
                    .map_or(candidates.len(), |k| k.min(candidates.len())),
            );
            if options.top_k == Some(0) {
                return Ok(hits);
            }

            for (score, id) in candidates {
                let Some(object) = self.get_object(collection, &id)? else {
                    continue;
                };

                if let Some(ref filter) = options.filter
                    && !matches_filter_memory(&object.body, filter)
                {
                    continue;
                }

                hits.push(VectorSearchHit {
                    id,
                    score,
                    value: object,
                });

                if options.top_k.is_some_and(|top_k| hits.len() >= top_k) {
                    break;
                }
            }

            Ok(hits)
        }
    }

    fn add_vector(&mut self, collection: &str, id: &str, vector: &[f32]) -> ThingdResult<()> {
        #[cfg(not(feature = "vectors"))]
        {
            let _ = (collection, id, vector);
        }

        #[cfg(feature = "vectors")]
        {
            let vkey = self.make_vector_key(collection, id);
            let vdata = self.encode_vector_record(collection, id, vector)?;
            self.vectors.insert(&vkey, &vdata)?;
        }

        Ok(())
    }

    fn remove_vector(&mut self, collection: &str, id: &str) -> ThingdResult<()> {
        #[cfg(not(feature = "vectors"))]
        {
            let _ = (collection, id);
        }

        #[cfg(feature = "vectors")]
        {
            let vkey = self.make_vector_key(collection, id);
            let _ = self.vectors.remove(&vkey);
        }

        Ok(())
    }
}

// ── Helper functions ─────────────────────────────────────────────────────────

fn value_compare(a: &serde_json::Value, b: &serde_json::Value) -> std::cmp::Ordering {
    match (a, b) {
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => {
            let a_f = a.as_f64().unwrap_or(0.0);
            let b_f = b.as_f64().unwrap_or(0.0);
            a_f.partial_cmp(&b_f).unwrap_or(std::cmp::Ordering::Equal)
        },
        (serde_json::Value::String(a), serde_json::Value::String(b)) => a.cmp(b),
        (serde_json::Value::Bool(a), serde_json::Value::Bool(b)) => a.cmp(b),
        _ => format!("{a}").cmp(&format!("{b}")),
    }
}

fn like_match(s: &str, pattern: &str) -> bool {
    let parts = pattern.split('%');
    let mut pos = 0;
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if let Some(idx) = s[pos..].find(part) {
            pos += idx + part.len();
        } else {
            return false;
        }
    }
    true
}

fn matches_filter_memory(body_str: &str, filter: &serde_json::Value) -> bool {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body_str) else {
        return false;
    };
    if let serde_json::Value::Object(map) = filter {
        map.iter()
            .all(|(key, expected)| body.get(key.as_str()).is_some_and(|v| v == expected))
    } else {
        false
    }
}

fn matches_object_filters(object: &MemoryObject, filters: &[(String, serde_json::Value)]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&object.body) else {
        return false;
    };
    filters.iter().all(|(key, expected)| {
        let field_val = body.get(key.as_str());
        match expected {
            serde_json::Value::Object(ops)
                if ops.keys().any(|k| {
                    matches!(
                        k.as_str(),
                        "$gt" | "$gte" | "$lt" | "$lte" | "$ne" | "$in" | "$like"
                    )
                }) =>
            {
                let Some(fv) = field_val else {
                    return false;
                };
                ops.iter().all(|(op, operand)| match op.as_str() {
                    "$gt" => value_compare(fv, operand) == std::cmp::Ordering::Greater,
                    "$gte" => matches!(
                        value_compare(fv, operand),
                        std::cmp::Ordering::Greater | std::cmp::Ordering::Equal
                    ),
                    "$lt" => value_compare(fv, operand) == std::cmp::Ordering::Less,
                    "$lte" => matches!(
                        value_compare(fv, operand),
                        std::cmp::Ordering::Less | std::cmp::Ordering::Equal
                    ),
                    "$ne" => value_compare(fv, operand) != std::cmp::Ordering::Equal,
                    "$in" => operand
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| fv == item)),
                    "$like" => {
                        if let (Some(s), Some(pattern)) = (fv.as_str(), operand.as_str()) {
                            like_match(s, pattern)
                        } else {
                            false
                        }
                    },
                    _ => true,
                })
            },
            _ => field_val.is_some_and(|value| value == expected),
        }
    })
}

fn extract_field_str(body_str: &str, field: &str) -> String {
    if let Ok(body) = serde_json::from_str::<serde_json::Value>(body_str)
        && let Some(val) = body.get(field)
    {
        if let Some(s) = val.as_str() {
            return s.to_string();
        }
        return format!("{val}");
    }
    String::new()
}

fn compute_aggregate(
    objects: &[MemoryObject],
    function: AggregateFunction,
    field: Option<&str>,
) -> f64 {
    if function == AggregateFunction::Count {
        objects.len() as f64
    } else {
        let values: Vec<f64> = objects
            .iter()
            .filter_map(|obj| {
                field.and_then(|f| {
                    let Ok(body) = serde_json::from_str::<serde_json::Value>(&obj.body) else {
                        return None;
                    };
                    body.get(f).and_then(serde_json::Value::as_f64)
                })
            })
            .collect();

        match function {
            AggregateFunction::Sum => values.iter().sum(),
            AggregateFunction::Avg => {
                if values.is_empty() {
                    0.0
                } else {
                    values.iter().sum::<f64>() / values.len() as f64
                }
            },
            AggregateFunction::Min => values.iter().copied().fold(f64::MAX, f64::min),
            AggregateFunction::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            _ => values.len() as f64,
        }
    }
}

fn infer_json_type(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(_) => "boolean".to_string(),
        serde_json::Value::Number(_) => "number".to_string(),
        serde_json::Value::String(s) => {
            if s.parse::<jiff::Timestamp>().is_ok() {
                "date".to_string()
            } else {
                "string".to_string()
            }
        },
        serde_json::Value::Array(_) => "array".to_string(),
        serde_json::Value::Object(_) => "object".to_string(),
    }
}

fn bucket_label_for_date(iso_date: &str, bucket: TimeBucket) -> String {
    if let Ok(timestamp) = iso_date.parse::<jiff::Timestamp>() {
        match bucket {
            TimeBucket::Hour => timestamp.strftime("%Y-%m-%dT%H:00:00Z").to_string(),
            TimeBucket::Day => timestamp.strftime("%Y-%m-%d").to_string(),
            TimeBucket::Week => timestamp.strftime("%Y-W%V").to_string(),
            TimeBucket::Month => timestamp.strftime("%Y-%m").to_string(),
        }
    } else {
        iso_date.to_string()
    }
}

#[cfg(all(test, feature = "rocksdb-backend"))]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;
    #[cfg(feature = "vectors")]
    use crate::VectorSearchOptions;
    #[cfg(feature = "vectors")]
    use crate::store::VectorStore;
    use crate::store::{AggregateStore, EventLog, LinkStore, ObjectStore, QueueStore, Searcher};
    use crate::{
        Link, ListObjectsOptions, MemoryEvent, MemoryObject, PersistentSearchMode,
        QueueClaimOptions, QueueJob, QueueJobStatus, QueueNackOptions, SearchOptions, TimeBucket,
    };
    use std::sync::{Mutex as TestMutex, OnceLock};

    #[cfg(feature = "search")]
    #[test]
    fn filtered_search_global_heap_stays_within_requested_limit() {
        let limit = 7;
        let hits = Arc::new(Mutex::new(BinaryHeap::with_capacity(limit)));
        std::thread::scope(|scope| {
            for segment_ord in 0..32 {
                let hits = Arc::clone(&hits);
                scope.spawn(move || {
                    for doc_id in 0..16 {
                        let mut hits = hits.lock().unwrap();
                        retain_top_search_hit(
                            &mut hits,
                            RankedSearchDoc {
                                score: (segment_ord * 16 + doc_id) as f32,
                                address: tantivy::DocAddress::new(segment_ord, doc_id),
                            },
                            limit,
                        );
                        assert!(hits.len() <= limit);
                        drop(hits);
                    }
                });
            }
        });
        let hits = Arc::try_unwrap(hits).unwrap().into_inner().unwrap();
        assert_eq!(hits.len(), limit);
        assert_eq!(hits.peek().unwrap().score, 505.0);
    }

    /// Create a test engine with a temp directory that stays alive for the caller.
    fn setup() -> (PersistentEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let engine = PersistentEngine::open(dir.path()).unwrap();
        (engine, dir)
    }

    #[cfg(feature = "rocksdb-backend")]
    #[test]
    fn change_journal_keeps_legacy_rocksdb_column_families_openable() {
        use crate::ThingStore;

        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open(dir.path()).unwrap();
        engine.configure_changes(Some(10)).unwrap();
        engine
            .put_object(MemoryObject::new("orders", "one", "{}"))
            .unwrap();
        drop(engine);

        // These are the column families opened by the previous release.
        let legacy = [
            "default",
            "objects",
            "events",
            "event_meta",
            "queue_jobs",
            "ready_jobs",
            "lease_jobs",
            "links_by_id",
            "links_from",
            "links_to",
            "schemas",
            "migrations",
            "indexes",
            "vectors",
        ];
        let db = rocksdb::DB::open_cf(&rocksdb::Options::default(), dir.path(), legacy).unwrap();
        drop(db);
        let engine = PersistentEngine::open(dir.path()).unwrap();
        assert_eq!(engine.read_changes(None, 10).unwrap().groups.len(), 1);
    }

    #[test]
    fn persistent_open_writes_and_validates_storage_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let _engine = PersistentEngine::open(dir.path()).unwrap();
        let report = PersistentEngine::validate_path(dir.path()).unwrap();
        assert_eq!(report.format_version, STORAGE_FORMAT_VERSION);
        assert!(!report.legacy_manifest);
        assert!(report.lock_present);
        assert!(report.keyspaces_present);
        assert!(dir.path().join(STORAGE_MANIFEST_FILE).is_file());
    }

    #[cfg(feature = "shadow-postgres")]
    #[test]
    fn shadow_restore_publication_does_not_replace_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".restore-staging");
        let destination = dir.path().join("restored");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("data"), b"verified").unwrap();
        std::fs::create_dir(&destination).unwrap();

        assert!(publish_shadow_restore(&staging, &destination).is_err());
        assert!(destination.is_dir());
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
        assert_eq!(std::fs::read(staging.join("data")).unwrap(), b"verified");
    }

    #[cfg(feature = "shadow-postgres")]
    #[test]
    fn shadow_status_reports_backlog_overflow_before_worker_update() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open(dir.path()).unwrap();
        engine.db.enable_shadow_journal_with_limit(1).unwrap();
        {
            let mut status = engine.shadow_status.lock().unwrap();
            status.instance_id = Some("status-test".to_string());
            status.state = ShadowState::Ready;
            status.committed_cursor = Some(0);
        }

        engine
            .put_object(MemoryObject::new(
                "status-test",
                "overflow",
                r#"{"value":"captured locally"}"#,
            ))
            .unwrap();

        let status = engine.shadow_status();
        assert_eq!(status.state, ShadowState::RebuildRequired);
        assert!(status.unsynced_tail_at_risk);
    }

    #[test]
    fn physical_backup_is_a_consistent_point_in_time_snapshot_while_source_is_open() {
        let source_dir = tempfile::tempdir().unwrap();
        let source_path = source_dir.path().join("source");
        let mut source = PersistentEngine::open(&source_path).unwrap();
        source
            .put_object(MemoryObject::new(
                "customers",
                "before",
                r#"{"name":"Ada"}"#,
            ))
            .unwrap();
        let backup_path = source_dir.path().join("backup");

        source.backup_to(&backup_path).unwrap();

        source
            .put_object(MemoryObject::new(
                "customers",
                "after",
                r#"{"name":"Grace"}"#,
            ))
            .unwrap();
        let backup = PersistentEngine::open(&backup_path).unwrap();
        assert!(backup.get_object("customers", "before").unwrap().is_some());
        assert!(backup.get_object("customers", "after").unwrap().is_none());
        assert!(backup_path.join(STORAGE_MANIFEST_FILE).is_file());

        let error = source.backup_to(&backup_path).unwrap_err().to_string();
        assert!(error.contains("backup destination already exists"));

        let nested_backup = source_path.join("nested-backup");
        let error = source.backup_to(&nested_backup).unwrap_err().to_string();
        assert!(error.contains("must not be inside the source database"));
    }

    #[test]
    fn physical_backup_rejects_unsupported_in_memory_backend() {
        let engine =
            PersistentEngine::open_in_memory_with_backend(PersistentBackend::ThingDb).unwrap();
        let destination = tempfile::tempdir().unwrap().path().join("backup");

        let error = engine.backup_to(destination).unwrap_err().to_string();

        assert!(error.contains("only supported for durable storage"));
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn thingdb_shadow_checkpoint_restores_a_consistent_point_in_time_copy() {
        let source_dir = tempfile::tempdir().unwrap();
        let source_path = source_dir.path().join("source");
        let options = PersistentOpenOptions {
            backend: PersistentBackend::ThingDb,
            ..PersistentOpenOptions::default()
        };
        let mut source =
            PersistentEngine::open_with_options(&source_path, options.clone()).unwrap();
        source
            .put_object(MemoryObject::new(
                "customers",
                "before",
                r#"{"name":"Ada"}"#,
            ))
            .unwrap();
        let backup_path = source_dir.path().join("backup");

        let checkpoint_cursor = source.shadow_checkpoint_for_test(&backup_path).unwrap();

        source
            .put_object(MemoryObject::new(
                "customers",
                "after",
                r#"{"name":"Grace"}"#,
            ))
            .unwrap();
        let tail = source.shadow_entries_for_test(checkpoint_cursor).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].sequence, checkpoint_cursor + 1);
        let backup = PersistentEngine::open_with_options(&backup_path, options).unwrap();
        assert!(backup.get_object("customers", "before").unwrap().is_some());
        assert!(backup.get_object("customers", "after").unwrap().is_none());
    }

    #[test]
    fn persistent_retention_is_dry_run_by_default_and_preserves_protected_events() {
        let (mut engine, _dir) = setup();
        let mut old = MemoryEvent::new("old", "test", "{}");
        old.created_at = "2020-01-01T00:00:00Z".to_string();
        engine.append_event(old).unwrap();
        let mut protected = MemoryEvent::new("__thingd:system", "test", "{}");
        protected.created_at = "2020-01-01T00:00:00Z".to_string();
        engine.append_event(protected).unwrap();
        let mut replication = MemoryEvent::new(REPLICATION_STREAM, "object.upsert", "{}");
        replication.created_at = "2020-01-01T00:00:00Z".to_string();
        engine.append_event(replication).unwrap();

        let preview = engine
            .retain(RetentionOptions {
                before_unix_ms: 1_700_000_000_000,
                dry_run: true,
                compact: false,
                include_replication: false,
            })
            .unwrap();
        assert_eq!(preview.events, 1);
        assert_eq!(preview.skipped_replication_events, 1);
        assert_eq!(preview.safe_replication_cursor, None);
        assert_eq!(engine.count_events().unwrap(), 3);

        engine
            .put_object(MemoryObject::new(
                REPLICATION_STATE_COLLECTION,
                "source:replica-a",
                r#"{"sourceId":"replica-a","lastAppliedCursor":1}"#,
            ))
            .unwrap();
        let checkpointed = engine
            .retain(RetentionOptions {
                before_unix_ms: 1_700_000_000_000,
                dry_run: true,
                compact: false,
                include_replication: true,
            })
            .unwrap();
        assert_eq!(checkpointed.events, 2);
        assert_eq!(checkpointed.safe_replication_cursor, Some(1));

        let deleted = engine
            .retain(RetentionOptions {
                before_unix_ms: 1_700_000_000_000,
                dry_run: false,
                compact: true,
                include_replication: false,
            })
            .unwrap();
        assert_eq!(deleted.events, 1);
        assert!(deleted.compacted);
        assert_eq!(engine.count_events().unwrap(), 2);
        assert_eq!(
            engine
                .list_events(Some("__thingd:system"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn validation_rejects_existing_directory_without_lock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(STORAGE_KEYSPACES_DIR)).unwrap();
        std::fs::write(dir.path().join("0.jnl"), []).unwrap();
        let result = PersistentEngine::validate_path(dir.path());
        assert!(matches!(
            result,
            Err(ThingdError::StorageValidation(message)) if message.contains("lock")
        ));
    }

    #[test]
    fn validation_rejects_legacy_storage_directory_for_rocksdb_runtime() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(STORAGE_KEYSPACES_DIR)).unwrap();
        std::fs::write(dir.path().join(STORAGE_LOCK_FILE), []).unwrap();
        std::fs::write(dir.path().join("0.jnl"), []).unwrap();
        let result = PersistentEngine::validate_path(dir.path());
        assert!(matches!(
            result,
            Err(ThingdError::UnsupportedStorageFormat(message))
                if message.contains("legacy storage format")
        ));
    }

    #[test]
    fn validation_rejects_unsupported_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(STORAGE_KEYSPACES_DIR)).unwrap();
        std::fs::write(dir.path().join(STORAGE_LOCK_FILE), []).unwrap();
        std::fs::write(
            dir.path().join(STORAGE_MANIFEST_FILE),
            r#"{"format_version":99,"contract":"future","keyspaces":[],"search_schema_version":1}"#,
        )
        .unwrap();
        let result = PersistentEngine::validate_path(dir.path());
        assert!(matches!(
            result,
            Err(ThingdError::UnsupportedStorageFormat(message)) if message.contains("format version")
        ));
    }

    #[cfg(feature = "search")]
    #[test]
    fn disabled_search_mode_does_not_create_search_directory() {
        let dir = tempfile::tempdir().unwrap();
        let options = PersistentOpenOptions {
            search_mode: PersistentSearchMode::Disabled,
            ..PersistentOpenOptions::default()
        };
        let mut engine = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        engine
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"hello"}"#))
            .unwrap();
        assert!(!dir.path().join("search").exists());
        assert_eq!(
            engine
                .search("hello", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn no_rebuild_search_mode_uses_fallback_without_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let options = PersistentOpenOptions {
            search_mode: PersistentSearchMode::PersistentNoRebuild,
            ..PersistentOpenOptions::default()
        };
        let mut engine = PersistentEngine::open_with_options(dir.path(), options.clone()).unwrap();
        engine
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"hello"}"#))
            .unwrap();
        drop(engine);
        let reopened = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert!(!dir.path().join("search").exists());
        assert_eq!(
            reopened
                .search("hello", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn recovery_search_mode_defers_index_creation_until_maintenance() {
        let dir = tempfile::tempdir().unwrap();
        let engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                search_mode: PersistentSearchMode::PersistentRecovery,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert!(engine.search_rebuild_required());
        assert!(!dir.path().join("search").exists());
        assert_eq!(
            engine.storage_maintenance_status().state,
            "rebuilding_search"
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn recovery_search_mode_reuses_compatible_index_without_rebuilding() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(MemoryObject::new("notes", "one", r#"{"text":"ready"}"#))
                .unwrap();
        }
        let engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                search_mode: PersistentSearchMode::PersistentRecovery,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert!(!engine.search_rebuild_required());
        assert_eq!(engine.storage_maintenance_status().state, "idle");
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_rebuild_interleaves_writes_and_replays_mutations() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(MemoryObject::new("notes", "one", r#"{"text":"before"}"#))
                .unwrap();
        }
        std::fs::remove_dir_all(dir.path().join("search")).unwrap();

        let options = PersistentOpenOptions {
            search_mode: PersistentSearchMode::PersistentAsync,
            ..PersistentOpenOptions::default()
        };
        let mut engine = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert!(engine.search_rebuild_required());
        engine.search_rebuild_step(1).unwrap();
        engine
            .put_object(MemoryObject::new("notes", "two", r#"{"text":"during"}"#))
            .unwrap();
        while !engine.search_rebuild_step(1).unwrap() {}

        let hits = engine.search("during", SearchOptions::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(!engine.search_rebuild_required());
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_rebuild_overflow_enters_degraded_state_without_rescanning() {
        let dir = tempfile::tempdir().unwrap();
        let options = PersistentOpenOptions {
            search_mode: PersistentSearchMode::PersistentAsync,
            ..PersistentOpenOptions::default()
        };
        let mut engine = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        engine.search_rebuild_step(1).unwrap();
        engine.search_rebuild.as_mut().unwrap().phase = SearchRebuildPhase::Replay;
        for index in 0..=SEARCH_REBUILD_REPLAY_LIMIT {
            engine.record_search_mutation(
                format!("object:notes/{index}"),
                SearchReplayMutation::UpsertObject,
            );
        }
        assert!(!engine.search_rebuild_step(1).unwrap());
        let status = engine.search_rebuild_status().unwrap();
        assert_eq!(status.state, "degraded");
        assert_eq!(status.processed, 0);
        assert_eq!(engine.storage_maintenance_status().state, "degraded");
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_rebuild_marker_forces_restart_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let options = PersistentOpenOptions {
            search_mode: PersistentSearchMode::PersistentAsync,
            ..PersistentOpenOptions::default()
        };
        {
            let mut engine =
                PersistentEngine::open_with_options(dir.path(), options.clone()).unwrap();
            engine.search_rebuild_step(1).unwrap();
            assert!(dir.path().join(".thingd-search-rebuild").exists());
        }
        let reopened = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert!(reopened.search_rebuild_required());
        assert_eq!(
            reopened.storage_maintenance_status().state,
            "rebuilding_search"
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn stale_search_queue_is_rebuilt_on_next_persistent_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(MemoryObject::new(
                    "notes",
                    "one",
                    r#"{"text":"search survives queue recovery"}"#,
                ))
                .unwrap();
            engine
                .search_queue
                .as_ref()
                .unwrap()
                .record_error("simulate an incomplete search-index flush".to_string());
        }

        assert!(dir.path().join(".thingd-search-rebuild").exists());
        let reopened = PersistentEngine::open(dir.path()).unwrap();
        assert_eq!(
            reopened
                .search("survives", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert!(!dir.path().join(".thingd-search-rebuild").exists());
    }

    #[test]
    fn compact_storage_reports_maintenance_completion() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                search_mode: PersistentSearchMode::Disabled,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        engine
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"hello"}"#))
            .unwrap();
        engine.compact_storage().unwrap();
        assert_eq!(engine.storage_maintenance_status().state, "idle");
        assert!(engine.journal_count() >= 1);
    }

    #[test]
    fn journal_ceiling_request_transitions_idle_store_to_compacting() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                max_journal_bytes: 1,
                search_mode: PersistentSearchMode::Disabled,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        engine
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"hello"}"#))
            .unwrap();
        engine.maintenance.state = "idle".to_string();
        assert_eq!(engine.storage_maintenance_status().state, "idle");
        assert!(engine.request_storage_recovery());
        assert!(!engine.request_storage_recovery());
        assert_eq!(engine.storage_maintenance_status().state, "compacting");
    }

    #[test]
    fn repack_preserves_primary_records_and_rejects_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        let mut engine = PersistentEngine::open_with_options(
            &source,
            PersistentOpenOptions {
                search_mode: PersistentSearchMode::Disabled,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        let object = MemoryObject::new("notes", "one", r#"{"text":"hello"}"#);
        let stored_object = engine.put_object(object).unwrap();
        engine
            .append_event(MemoryEvent::new("audit", "created", r#"{"id":"one"}"#))
            .unwrap();
        drop(engine);

        PersistentEngine::repack_to(&source, &destination, None).unwrap();
        let repacked = PersistentEngine::open_with_options(
            &destination,
            PersistentOpenOptions {
                search_mode: PersistentSearchMode::Disabled,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            repacked.get_object("notes", "one").unwrap(),
            Some(stored_object)
        );
        assert_eq!(repacked.count_events().unwrap(), 1);
        assert!(matches!(
            PersistentEngine::repack_to(&source, &destination, None),
            Err(ThingdError::Conflict(message)) if message.contains("already exists")
        ));
    }

    #[test]
    fn encrypted_database_reopens_and_rejects_missing_or_wrong_keys() {
        let dir = tempfile::tempdir().unwrap();
        let key = [9_u8; 32];
        let options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&key).unwrap()),
            ..PersistentOpenOptions::default()
        };
        {
            let mut engine =
                PersistentEngine::open_with_options(dir.path(), options.clone()).unwrap();
            engine
                .put_object(MemoryObject::new("private", "id", r#"{"secret":"value"}"#))
                .unwrap();
        }
        let missing =
            PersistentEngine::open_with_options(dir.path(), PersistentOpenOptions::default());
        assert!(matches!(missing, Err(ThingdError::EncryptionRequired(_))));
        let wrong = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                encryption: Some(EncryptionConfig::from_key(&[8_u8; 32]).unwrap()),
                ..PersistentOpenOptions::default()
            },
        );
        assert!(matches!(
            wrong,
            Err(ThingdError::EncryptionAuthentication(_))
        ));
        let engine = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert_eq!(
            engine.get_object("private", "id").unwrap().unwrap().body,
            r#"{"secret":"value"}"#
        );
    }

    #[test]
    fn encrypted_thingdb_reopens_and_rejects_missing_or_wrong_keys() {
        let dir = tempfile::tempdir().unwrap();
        let key = [0x2a_u8; 32];
        let options = PersistentOpenOptions {
            backend: PersistentBackend::ThingDb,
            encryption: Some(EncryptionConfig::from_key(&key).unwrap()),
            ..PersistentOpenOptions::default()
        };
        {
            let mut engine = PersistentEngine::open_with_options(&dir, options.clone()).unwrap();
            engine
                .put_object(MemoryObject::new(
                    "private",
                    "id",
                    r#"{"secret":"thingdb"}"#,
                ))
                .unwrap();
        }
        assert!(matches!(
            PersistentEngine::open_with_options(
                &dir,
                PersistentOpenOptions {
                    backend: PersistentBackend::ThingDb,
                    ..PersistentOpenOptions::default()
                }
            ),
            Err(ThingdError::EncryptionRequired(_))
        ));
        assert!(matches!(
            PersistentEngine::open_with_options(
                &dir,
                PersistentOpenOptions {
                    backend: PersistentBackend::ThingDb,
                    encryption: Some(EncryptionConfig::from_key(&[0x2b_u8; 32]).unwrap()),
                    ..PersistentOpenOptions::default()
                }
            ),
            Err(ThingdError::EncryptionAuthentication(_))
        ));
        let engine = PersistentEngine::open_with_options(&dir, options).unwrap();
        assert_eq!(
            engine.get_object("private", "id").unwrap().unwrap().body,
            r#"{"secret":"thingdb"}"#
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn encrypted_search_rebuilds_in_memory_without_search_directory() {
        let dir = tempfile::tempdir().unwrap();
        let key = [7_u8; 32];
        let options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&key).unwrap()),
            ..PersistentOpenOptions::default()
        };
        {
            let mut engine =
                PersistentEngine::open_with_options(dir.path(), options.clone()).unwrap();
            engine
                .put_object(MemoryObject::new(
                    "private_collection",
                    "private_id",
                    r#"{"body":"encrypted_search_term"}"#,
                ))
                .unwrap();
            engine
                .append_event(MemoryEvent::new(
                    "private_stream",
                    "event-id",
                    "encrypted event",
                ))
                .unwrap();
            engine
                .push_job(QueueJob::new(
                    "private_queue",
                    "private_job",
                    "private payload",
                    2,
                ))
                .unwrap();
            engine
                .put_object(MemoryObject::new("private_nodes", "a", "{}"))
                .unwrap();
            engine
                .put_object(MemoryObject::new("private_nodes", "b", "{}"))
                .unwrap();
            engine
                .create_link(Link::new(
                    "private_nodes/a",
                    "private_link",
                    "private_nodes/b",
                ))
                .unwrap();
            assert_eq!(
                engine
                    .search("encrypted_search_term", SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );
        }
        assert!(!dir.path().join("search").exists());
        for bytes in walk_files(dir.path()) {
            assert!(
                !bytes
                    .windows("private_collection".len())
                    .any(|w| w == b"private_collection")
            );
            assert!(
                !bytes
                    .windows("private_id".len())
                    .any(|w| w == b"private_id")
            );
            assert!(
                !bytes
                    .windows("encrypted_search_term".len())
                    .any(|w| w == b"encrypted_search_term")
            );
            for identifier in [
                "private_stream",
                "private_queue",
                "private_job",
                "private_nodes",
                "private_link",
                "private payload",
            ] {
                assert!(
                    !bytes
                        .windows(identifier.len())
                        .any(|w| w == identifier.as_bytes()),
                    "plaintext identifier leaked: {identifier}"
                );
            }
        }

        let mut reopened = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert_eq!(
            reopened
                .search("encrypted_search_term", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
        reopened
            .delete_object("private_collection", "private_id")
            .unwrap();
        assert_eq!(
            reopened
                .search("encrypted_search_term", SearchOptions::default())
                .unwrap(),
            Vec::<crate::SearchHit>::new()
        );
    }

    fn walk_files(path: &std::path::Path) -> Vec<Vec<u8>> {
        let mut files = Vec::new();
        let Ok(entries) = std::fs::read_dir(path) else {
            return files;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walk_files(&path));
            } else if let Ok(bytes) = std::fs::read(path) {
                files.push(bytes);
            }
        }
        files
    }

    #[test]
    fn reencrypts_without_modifying_source() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source");
        let destination_path = root.path().join("encrypted");
        {
            let mut source = PersistentEngine::open(&source_path).unwrap();
            source
                .put_object(MemoryObject::new("users", "alice", r#"{"name":"Alice"}"#))
                .unwrap();
        }
        let destination_options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&[3_u8; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        PersistentEngine::reencrypt_to(
            &source_path,
            &destination_path,
            PersistentOpenOptions::default(),
            destination_options.clone(),
        )
        .unwrap();
        let source = PersistentEngine::open(&source_path).unwrap();
        assert!(source.get_object("users", "alice").unwrap().is_some());
        let destination =
            PersistentEngine::open_with_options(&destination_path, destination_options).unwrap();
        assert_eq!(
            destination
                .get_object("users", "alice")
                .unwrap()
                .unwrap()
                .body,
            r#"{"name":"Alice"}"#
        );
    }

    #[cfg(feature = "rocksdb-backend")]
    #[test]
    fn repacks_rocksdb_into_thingdb_without_overwriting_source() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("rocksdb-source");
        let destination_path = root.path().join("thingdb-destination");
        {
            let mut source = PersistentEngine::open(&source_path).unwrap();
            source
                .put_object(MemoryObject::new("users", "alice", r#"{"name":"Alice"}"#))
                .unwrap();
            source
                .append_event(MemoryEvent::new("audit", "created", "body"))
                .unwrap();
        }

        PersistentEngine::repack_to_with_backends(
            &source_path,
            &destination_path,
            PersistentBackend::RocksDb,
            PersistentBackend::ThingDb,
            None,
        )
        .unwrap();

        let destination = PersistentEngine::open_with_options(
            &destination_path,
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            destination
                .get_object("users", "alice")
                .unwrap()
                .unwrap()
                .body,
            r#"{"name":"Alice"}"#
        );
        assert_eq!(
            destination
                .list_events(Some("audit"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert!(source_path.join("CURRENT").is_file());
        assert!(destination_path.join("MANIFEST.json").is_file());
    }

    #[test]
    fn rotates_encrypted_database_without_overwriting_source() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source-encrypted");
        let destination_path = root.path().join("rotated-encrypted");
        let source_options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&[0x11_u8; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        let destination_options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&[0x22_u8; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        {
            let mut source =
                PersistentEngine::open_with_options(&source_path, source_options.clone()).unwrap();
            source
                .put_object(MemoryObject::new("objects", "object", r#"{"value":true}"#))
                .unwrap();
            source
                .append_event(MemoryEvent::new("events", "created", "event body"))
                .unwrap();
            source
                .push_job(QueueJob::new("queue", "job", "payload", 2))
                .unwrap();
        }
        PersistentEngine::reencrypt_to(
            &source_path,
            &destination_path,
            source_options,
            destination_options.clone(),
        )
        .unwrap();

        let destination =
            PersistentEngine::open_with_options(&destination_path, destination_options).unwrap();
        assert!(
            destination
                .get_object("objects", "object")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            destination
                .list_events(Some("events"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(destination.list_jobs("queue").unwrap().len(), 1);
        let old_key = PersistentEngine::open_with_options(
            &destination_path,
            PersistentOpenOptions {
                encryption: Some(EncryptionConfig::from_key(&[0x11_u8; 32]).unwrap()),
                ..PersistentOpenOptions::default()
            },
        );
        assert!(matches!(
            old_key,
            Err(ThingdError::EncryptionAuthentication(_))
        ));
        assert!(
            PersistentEngine::reencrypt_to(
                &source_path,
                root.path().join("plaintext-refused"),
                PersistentOpenOptions {
                    encryption: Some(EncryptionConfig::from_key(&[0x11_u8; 32]).unwrap()),
                    ..PersistentOpenOptions::default()
                },
                PersistentOpenOptions::default(),
            )
            .is_err()
        );
    }

    // ── ObjectStore ───────────────────────────────────────────────────────

    #[test]
    fn persistent_stores_and_reads_objects() {
        let (mut engine, _dir) = setup();
        let object = engine
            .put_object(MemoryObject::new(
                "decisions",
                "rust-core",
                r#"{"text":"Use Rust"}"#,
            ))
            .unwrap();
        let stored = engine
            .get_object("decisions", "rust-core")
            .unwrap()
            .unwrap();
        assert_eq!(object.version, 1);
        assert_eq!(stored.key.collection, "decisions");
        assert_eq!(stored.key.id, "rust-core");
    }

    #[test]
    fn persistent_object_created_at_preserved_on_update() {
        let (mut engine, _dir) = setup();
        let first = engine
            .put_object(MemoryObject::new("col", "id", r#"{"v":1}"#))
            .unwrap();
        assert_ne!(first.created_at, "");
        let second = engine
            .put_object(MemoryObject::new("col", "id", r#"{"v":2}"#))
            .unwrap();
        assert_eq!(second.created_at, first.created_at);
        assert!(second.updated_at >= first.created_at);
    }

    #[test]
    fn persistent_object_version_increments_on_update() {
        let (mut engine, _dir) = setup();
        let v1 = engine
            .put_object(MemoryObject::new("col", "x", "{}"))
            .unwrap();
        assert_eq!(v1.version, 1);
        let v2 = engine
            .put_object(MemoryObject::new("col", "x", r#"{"v":2}"#))
            .unwrap();
        assert_eq!(v2.version, 2);
    }

    #[test]
    fn persistent_lists_objects_with_filter() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("w", "a", r#"{"color":"red","size":1}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "b", r#"{"color":"blue","size":2}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "c", r#"{"color":"red","size":3}"#))
            .unwrap();
        let opts = ListObjectsOptions {
            filter: vec![("color".into(), serde_json::json!("red"))],
            ..Default::default()
        };
        let results = engine
            .list_objects(Some(&["w".to_string()]), &opts)
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|o| o.body.contains("\"red\"")));
    }

    #[test]
    fn persistent_list_objects_pagination() {
        let (mut engine, _dir) = setup();
        for i in 0..5u32 {
            engine
                .put_object(MemoryObject::new("col", format!("id-{i}"), "{}"))
                .unwrap();
        }
        let limit_opts = ListObjectsOptions {
            limit: Some(3),
            ..Default::default()
        };
        assert_eq!(
            engine
                .list_objects(Some(&["col".to_string()]), &limit_opts)
                .unwrap()
                .len(),
            3
        );
        let offset_opts = ListObjectsOptions {
            offset: Some(3),
            ..Default::default()
        };
        assert_eq!(
            engine
                .list_objects(Some(&["col".to_string()]), &offset_opts)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn persistent_query_index_cache_survives_unrelated_writes() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .create_index_definition(IndexDefinition {
                collection: "indexed".into(),
                field: "status".into(),
                unique: false,
            })
            .unwrap();
        engine
            .put_object(MemoryObject::new("indexed", "a", r#"{"status":"active"}"#))
            .unwrap();
        let options = ListObjectsOptions {
            filter: vec![("status".into(), serde_json::json!("active"))],
            ..Default::default()
        };
        engine
            .list_objects(Some(&["indexed".into()]), &options)
            .unwrap();
        let cache_key = ("indexed".to_string(), "status".to_string());
        assert!(
            engine
                .query_index_cache
                .lock()
                .unwrap()
                .contains_key(&cache_key)
        );
        engine
            .put_object(MemoryObject::new("other", "b", "{}"))
            .unwrap();
        engine
            .put_objects_batch(vec![MemoryObject::new("other", "c", "{}")])
            .unwrap();
        engine
            .delete_objects_batch(&[("other".into(), "c".into())])
            .unwrap();
        assert!(
            engine
                .query_index_cache
                .lock()
                .unwrap()
                .contains_key(&cache_key)
        );
        engine.delete_object("indexed", "a").unwrap();
        assert!(
            !engine
                .query_index_cache
                .lock()
                .unwrap()
                .contains_key(&cache_key)
        );
        assert_eq!(
            engine
                .list_objects(Some(&["indexed".into()]), &options)
                .unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn persistent_declared_index_filter_cache_tracks_mutations_and_offsets() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .create_index_definition(IndexDefinition {
                collection: "indexed".into(),
                field: "status".into(),
                unique: false,
            })
            .unwrap();
        for (id, body) in [
            ("a", r#"{"status":"active"}"#),
            ("b", r#"{"status":"active"}"#),
            ("c", r#"{"status":null}"#),
            ("d", "{}"),
        ] {
            engine
                .put_object(MemoryObject::new("indexed", id, body))
                .unwrap();
        }
        let active = ListObjectsOptions {
            filter: vec![("status".into(), serde_json::json!("active"))],
            offset: Some(1),
            limit: Some(1),
            ..Default::default()
        };
        assert_eq!(
            engine
                .list_objects(Some(&["indexed".into()]), &active)
                .unwrap()[0]
                .key
                .id,
            "b"
        );

        engine
            .put_object(MemoryObject::new(
                "indexed",
                "b",
                r#"{"status":"inactive"}"#,
            ))
            .unwrap();
        engine
            .put_objects_batch(vec![MemoryObject::new(
                "indexed",
                "d",
                r#"{"status":"active"}"#,
            )])
            .unwrap();
        let active_after_update = ListObjectsOptions {
            filter: vec![("status".into(), serde_json::json!("active"))],
            ..Default::default()
        };
        assert_eq!(
            engine
                .list_objects(Some(&["indexed".into()]), &active_after_update)
                .unwrap()
                .iter()
                .map(|object| object.key.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "d"]
        );
        let null_status = ListObjectsOptions {
            filter: vec![("status".into(), serde_json::Value::Null)],
            ..Default::default()
        };
        assert_eq!(
            engine
                .list_objects(Some(&["indexed".into()]), &null_status)
                .unwrap()
                .iter()
                .map(|object| object.key.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c"]
        );
        engine.delete_object("indexed", "a").unwrap();
        assert_eq!(
            engine
                .list_objects(Some(&["indexed".into()]), &active_after_update)
                .unwrap()
                .iter()
                .map(|object| object.key.id.as_str())
                .collect::<Vec<_>>(),
            vec!["d"]
        );
    }

    #[test]
    fn thingdb_ram_object_page_only_visits_the_requested_prefix_range() {
        let mut engine = setup_thingdb_memory();
        for index in 0..1_000_u32 {
            engine
                .put_object(MemoryObject::new("page", format!("id-{index:04}"), "{}"))
                .unwrap();
        }

        let before = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined;
        let page = engine
            .list_objects(
                Some(&["page".to_string()]),
                &ListObjectsOptions {
                    offset: Some(100),
                    limit: Some(25),
                    ..Default::default()
                },
            )
            .unwrap();
        let examined = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined
            .saturating_sub(before);

        assert_eq!(page.len(), 25);
        assert_eq!(page.first().unwrap().key.id, "id-0100");
        assert_eq!(page.last().unwrap().key.id, "id-0124");
        assert_eq!(examined, 125);

        let empty_page = engine
            .list_objects(
                Some(&["page".to_string()]),
                &ListObjectsOptions {
                    limit: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(empty_page, Vec::new());
    }

    #[test]
    fn thingdb_ram_event_limit_only_materializes_requested_events() {
        let mut engine = setup_thingdb_memory();
        for index in 0..512_u32 {
            engine
                .append_event(MemoryEvent::new(
                    "page-stream",
                    "page-event",
                    format!("event-{index}"),
                ))
                .unwrap();
        }

        let before = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined;
        let events = engine
            .list_events(
                Some("page-stream"),
                ListEventsOptions {
                    from_sequence: None,
                    limit: Some(25),
                    since: None,
                },
            )
            .unwrap();
        let examined = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined
            .saturating_sub(before);

        assert_eq!(events.len(), 25);
        assert_eq!(events.first().unwrap().sequence, 1);
        assert_eq!(events.last().unwrap().sequence, 25);
        assert_eq!(examined, 25);
    }

    #[test]
    fn thingdb_ram_batched_object_reads_preserve_order_and_missing_values() {
        let mut engine = setup_thingdb_memory();
        engine
            .put_objects_batch(vec![
                MemoryObject::new("batch-read", "a", r#"{"value":1}"#),
                MemoryObject::new("batch-read", "b", r#"{"value":2}"#),
            ])
            .unwrap();

        let values = engine
            .get_objects_batch(
                "batch-read",
                &[
                    "b".to_string(),
                    "missing".to_string(),
                    "a".to_string(),
                    "b".to_string(),
                ],
            )
            .unwrap();

        assert_eq!(values.len(), 4);
        assert_eq!(
            values[0].as_ref().map(|object| object.key.id.as_str()),
            Some("b")
        );
        assert!(values[1].is_none());
        assert_eq!(
            values[2].as_ref().map(|object| object.key.id.as_str()),
            Some("a")
        );
        assert_eq!(
            values[3].as_ref().map(|object| object.key.id.as_str()),
            Some("b")
        );
    }

    #[test]
    fn thingdb_ram_event_sequence_cursor_seeks_without_scanning_prior_events() {
        let mut engine = setup_thingdb_memory();
        for index in 0..512_u32 {
            engine
                .append_event(MemoryEvent::new(
                    "cursor-stream",
                    "cursor-event",
                    format!("event-{index}"),
                ))
                .unwrap();
        }

        let before = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined;
        let events = engine
            .list_events(
                Some("cursor-stream"),
                ListEventsOptions {
                    from_sequence: Some(400),
                    limit: Some(25),
                    since: None,
                },
            )
            .unwrap();
        let examined = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined
            .saturating_sub(before);

        assert_eq!(events.len(), 25);
        assert_eq!(events.first().unwrap().sequence, 401);
        assert_eq!(events.last().unwrap().sequence, 425);
        assert_eq!(examined, 25);
    }

    #[test]
    fn rocksdb_event_sequence_cursor_preserves_exclusive_ordered_results() {
        let (mut engine, _dir) = setup();
        for index in 0..512_u32 {
            engine
                .append_event(MemoryEvent::new(
                    "rocks-cursor-stream",
                    "cursor-event",
                    format!("event-{index}"),
                ))
                .unwrap();
        }

        let events = engine
            .list_events(
                Some("rocks-cursor-stream"),
                ListEventsOptions {
                    from_sequence: Some(400),
                    limit: Some(25),
                    since: None,
                },
            )
            .unwrap();

        assert_eq!(events.len(), 25);
        assert_eq!(events.first().unwrap().sequence, 401);
        assert_eq!(events.last().unwrap().sequence, 425);
    }

    #[test]
    fn thingdb_ram_since_filter_stops_after_enough_matches_in_bounded_pages() {
        let mut engine = setup_thingdb_memory();
        for index in 0..512_u32 {
            let mut event =
                MemoryEvent::new("since-stream", "since-event", format!("event-{index}"));
            event.created_at = if index < 32 {
                "2026-01-02T00:00:00Z".to_string()
            } else {
                "2026-01-01T00:00:00Z".to_string()
            };
            engine.append_event(event).unwrap();
        }

        let before = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined;
        let events = engine
            .list_events(
                Some("since-stream"),
                ListEventsOptions {
                    from_sequence: None,
                    limit: Some(25),
                    since: Some("2026-01-02T00:00:00Z".to_string()),
                },
            )
            .unwrap();
        let examined = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined
            .saturating_sub(before);

        assert_eq!(events.len(), 25);
        assert_eq!(events.first().unwrap().sequence, 1);
        assert_eq!(events.last().unwrap().sequence, 25);
        assert_eq!(examined, 128);
    }

    #[test]
    fn thingdb_ram_object_and_event_counts_skip_value_materialization() {
        let mut engine = setup_thingdb_memory();
        for index in 0..128_u32 {
            engine
                .put_object(MemoryObject::new(
                    if index % 2 == 0 { "counted" } else { "other" },
                    format!("id-{index}"),
                    "{}",
                ))
                .unwrap();
            engine
                .append_event(MemoryEvent::new(
                    "count-stream",
                    "count-event",
                    format!("event-{index}"),
                ))
                .unwrap();
        }

        let before = engine.db.ram_diagnostics().unwrap().iteration_count;
        assert_eq!(engine.count_objects().unwrap(), 128);
        assert_eq!(engine.count_objects_in_collection("counted").unwrap(), 64);
        assert_eq!(engine.count_events().unwrap(), 128);
        assert_eq!(engine.db.ram_diagnostics().unwrap().iteration_count, before);
    }

    #[test]
    fn persistent_list_objects_sort_by_created_at_desc() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("w", "a", r#"{"x":1}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "b", r#"{"x":2}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "c", r#"{"x":3}"#))
            .unwrap();
        let opts = ListObjectsOptions {
            sort_by: Some(crate::SortBy::desc("created_at")),
            ..Default::default()
        };
        let results = engine
            .list_objects(Some(&["w".to_string()]), &opts)
            .unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn persistent_list_objects_sort_by_id_asc() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("w", "c", r#"{"x":3}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "a", r#"{"x":1}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "b", r#"{"x":2}"#))
            .unwrap();
        let opts = ListObjectsOptions {
            sort_by: Some(crate::SortBy::asc("id")),
            ..Default::default()
        };
        let results = engine
            .list_objects(Some(&["w".to_string()]), &opts)
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].key.id, "a");
        assert_eq!(results[1].key.id, "b");
        assert_eq!(results[2].key.id, "c");
    }

    #[test]
    fn persistent_cas_succeeds_on_matching_version() {
        let (mut engine, _dir) = setup();
        let stored = engine
            .put_object(MemoryObject::new("col", "id", r#"{"v":1}"#))
            .unwrap();
        assert_eq!(stored.version, 1);
        let opts = crate::PutObjectOptions {
            expected_version: Some(1),
            ..Default::default()
        };
        let updated = engine
            .put_object_with_options(MemoryObject::new("col", "id", r#"{"v":2}"#), opts)
            .unwrap();
        assert_eq!(updated.version, 2);
    }

    #[test]
    fn persistent_cas_fails_on_version_mismatch() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("col", "id", r#"{"v":1}"#))
            .unwrap();
        let opts = crate::PutObjectOptions {
            expected_version: Some(42),
            ..Default::default()
        };
        let err = engine
            .put_object_with_options(MemoryObject::new("col", "id", r#"{"v":2}"#), opts)
            .unwrap_err();
        assert!(matches!(err, crate::ThingdError::Conflict(_)));
    }

    #[test]
    fn persistent_cas_fails_on_nonexistent_object() {
        let (mut engine, _dir) = setup();
        let opts = crate::PutObjectOptions {
            expected_version: Some(1),
            ..Default::default()
        };
        let err = engine
            .put_object_with_options(MemoryObject::new("col", "id", r#"{"v":1}"#), opts)
            .unwrap_err();
        assert!(matches!(err, crate::ThingdError::Conflict(_)));
    }

    #[test]
    fn thingdb_object_batch_commits_once_and_versions_repeated_keys() {
        let (mut engine, _dir) = setup_thingdb();
        let results = engine
            .put_objects_batch(vec![
                MemoryObject::new("batch", "one", r#"{"value":1}"#),
                MemoryObject::new("batch", "two", r#"{"value":2}"#),
                MemoryObject::new("batch", "one", r#"{"value":3}"#),
            ])
            .unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].version, 1);
        assert_eq!(results[1].version, 1);
        assert_eq!(results[2].version, 2);
        assert_eq!(
            engine.get_object("batch", "one").unwrap().unwrap().version,
            2
        );
        assert_eq!(engine.count_objects().unwrap(), 2);
        let diagnostics = engine.wal_diagnostics().unwrap().unwrap();
        assert_eq!(diagnostics.logical_commit_count, 1);
        assert_eq!(diagnostics.physical_sync_count, 1);
    }

    #[test]
    fn thingdb_object_batch_validates_unique_indexes_against_final_state() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .create_index_definition(IndexDefinition {
                collection: "accounts".to_string(),
                field: "email".to_string(),
                unique: true,
            })
            .unwrap();
        engine
            .put_objects_batch(vec![
                MemoryObject::new("accounts", "one", r#"{"email":"one@example.com"}"#),
                MemoryObject::new("accounts", "two", r#"{"email":"two@example.com"}"#),
            ])
            .unwrap();

        engine
            .put_objects_batch(vec![
                MemoryObject::new("accounts", "one", r#"{"email":"two@example.com"}"#),
                MemoryObject::new("accounts", "two", r#"{"email":"one@example.com"}"#),
            ])
            .unwrap();
        assert_eq!(
            engine.get_object("accounts", "one").unwrap().unwrap().body,
            r#"{"email":"two@example.com"}"#
        );
        assert_eq!(
            engine.get_object("accounts", "two").unwrap().unwrap().body,
            r#"{"email":"one@example.com"}"#
        );
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn thingdb_object_batch_only_removes_existing_vectors() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .put_objects_batch(vec![
                MemoryObject::new("vectors", "plain-a", "{}"),
                MemoryObject::new("vectors", "plain-b", "{}"),
            ])
            .unwrap();
        assert_eq!(engine.vectors.count().unwrap(), 0);

        engine
            .put_objects_batch(vec![
                MemoryObject::new("vectors", "has-vector", "{}").with_vector(vec![1.0, 0.0]),
            ])
            .unwrap();
        assert_eq!(engine.vectors.count().unwrap(), 1);

        engine
            .put_objects_batch(vec![MemoryObject::new("vectors", "has-vector", "{}")])
            .unwrap();
        assert_eq!(engine.vectors.count().unwrap(), 0);

        engine
            .put_objects_batch(vec![
                MemoryObject::new("vectors", "same-batch", "{}").with_vector(vec![0.0, 1.0]),
                MemoryObject::new("vectors", "same-batch", "{}"),
            ])
            .unwrap();
        assert_eq!(engine.vectors.count().unwrap(), 0);
    }

    #[test]
    fn persistent_delete_objects_batch() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("w", "a", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "b", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("w", "c", "{}"))
            .unwrap();
        let keys = vec![
            ("w".to_string(), "a".to_string()),
            ("w".to_string(), "b".to_string()),
        ];
        let deleted = engine.delete_objects_batch(&keys).unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(engine.count_objects().unwrap(), 1);
        assert!(engine.get_object("w", "a").unwrap().is_none());
        assert!(engine.get_object("w", "c").unwrap().is_some());

        let repeated_keys = vec![
            ("w".to_string(), "c".to_string()),
            ("w".to_string(), "c".to_string()),
            ("w".to_string(), "missing".to_string()),
        ];
        assert_eq!(engine.delete_objects_batch(&repeated_keys).unwrap(), 2);
        assert_eq!(engine.count_objects().unwrap(), 0);
    }

    // ── EventLog ──────────────────────────────────────────────────────────

    #[test]
    fn persistent_appends_events_with_sequence_numbers() {
        let (mut engine, _dir) = setup();
        let event = engine
            .append_event(MemoryEvent::new(
                "project:thingd",
                "decision.made",
                "MCP-native object storage",
            ))
            .unwrap();
        assert_eq!(event.sequence, 1);
        assert_eq!(
            engine
                .list_events(Some("project:thingd"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn persistent_event_idempotency() {
        let (mut engine, _dir) = setup();
        let mut event = MemoryEvent::new("stream", "test", r#"{"key":"val"}"#);
        event.idempotency_key = "idem-1".to_string();
        let first = engine.append_event(event.clone()).unwrap();
        assert_eq!(first.sequence, 1);
        let second = engine.append_event(event).unwrap();
        assert_eq!(second.sequence, first.sequence);
        assert_eq!(second.body, first.body);
    }

    #[test]
    fn thingdb_single_event_and_metadata_commit_together() {
        let (mut engine, dir) = setup_thingdb();
        let before = engine
            .wal_diagnostics()
            .unwrap()
            .expect("ThingDB diagnostics should be available")
            .logical_commit_count;

        engine
            .append_event(MemoryEvent::new("atomic-stream", "created", "one"))
            .unwrap();

        let after = engine
            .wal_diagnostics()
            .unwrap()
            .expect("ThingDB diagnostics should be available");
        assert_eq!(after.logical_commit_count - before, 1);
        drop(engine);

        let mut reopened = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            reopened
                .list_events(Some("atomic-stream"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            reopened
                .append_event(MemoryEvent::new("atomic-stream", "next", "two"))
                .unwrap()
                .sequence,
            2
        );
    }

    #[test]
    fn thingdb_event_batch_commits_once_and_preserves_in_batch_idempotency() {
        let (mut engine, dir) = setup_thingdb();
        let mut first = MemoryEvent::new("batch-stream", "created", "first");
        first.idempotency_key = "same-key".to_string();
        let mut duplicate = first.clone();
        duplicate.body = "duplicate-must-not-be-written".to_string();
        let third = MemoryEvent::new("batch-stream", "updated", "third");

        let results = engine
            .append_events_batch(vec![first, duplicate, third])
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].sequence, 1);
        assert_eq!(results[1].sequence, 1);
        assert_eq!(results[1].body, "first");
        assert_eq!(results[2].sequence, 2);

        let listed = engine
            .list_events(Some("batch-stream"), ListEventsOptions::default())
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].body, "first");
        assert_eq!(listed[1].body, "third");

        let diagnostics = engine.wal_diagnostics().unwrap().unwrap();
        assert_eq!(diagnostics.logical_commit_count, 1);
        assert_eq!(diagnostics.physical_sync_count, 1);

        drop(engine);
        let reopened = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        let listed_after_reopen = reopened
            .list_events(Some("batch-stream"), ListEventsOptions::default())
            .unwrap();
        assert_eq!(listed_after_reopen, listed);
    }

    #[test]
    fn persistent_deletes_last_event_from_stream() {
        let (mut engine, _dir) = setup();
        engine
            .append_event(MemoryEvent::new("match:1", "turn.recorded", "{}"))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("match:1", "turn.recorded", "{}"))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("match:2", "turn.recorded", "{}"))
            .unwrap();
        let deleted = engine.delete_last_event("match:1").unwrap().unwrap();
        assert_eq!(deleted.sequence, 2);
        let remaining = engine
            .list_events(Some("match:1"), ListEventsOptions::default())
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].sequence, 1);
        let match2 = engine
            .list_events(Some("match:2"), ListEventsOptions::default())
            .unwrap();
        assert_eq!(match2.len(), 1);
    }

    #[test]
    fn persistent_deletes_stream_and_returns_count() {
        let (mut engine, _dir) = setup();
        engine
            .append_event(MemoryEvent::new("match:1", "turn.recorded", "{}"))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("match:1", "turn.recorded", "{}"))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("match:2", "turn.recorded", "{}"))
            .unwrap();
        assert_eq!(engine.delete_stream("match:1").unwrap(), 2);
        assert_eq!(
            engine
                .list_events(Some("match:1"), ListEventsOptions::default())
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            engine
                .list_events(Some("match:2"), ListEventsOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn persistent_lists_streams() {
        let (mut engine, _dir) = setup();
        assert_eq!(engine.list_streams().unwrap(), Vec::<String>::new());
        engine
            .append_event(MemoryEvent::new("s1", "t", "e1"))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("s2", "t", "e2"))
            .unwrap();
        let mut streams = engine.list_streams().unwrap();
        streams.sort();
        assert_eq!(streams, vec!["s1", "s2"]);
    }

    // ── QueueStore ────────────────────────────────────────────────────────

    fn verify_duplicate_push_preserves_job(mut engine: PersistentEngine) {
        let original = QueueJob::new("orders", "same", "original", 3);
        engine.push_job(original.clone()).unwrap();
        let duplicate = QueueJob::new("orders", "same", "replacement", 1);
        assert_eq!(
            engine.push_job(duplicate.clone()).unwrap().body,
            original.body
        );
        let claimed = engine.claim_job("orders").unwrap().unwrap();
        assert_eq!(
            engine.push_job(duplicate.clone()).unwrap().status,
            QueueJobStatus::Leased
        );
        assert_eq!(
            engine
                .ack_job("orders", &claimed.id)
                .unwrap()
                .unwrap()
                .status,
            QueueJobStatus::Completed
        );
        assert_eq!(
            engine.push_job(duplicate.clone()).unwrap().status,
            QueueJobStatus::Completed
        );
        let results = engine
            .push_jobs_batch(vec![
                duplicate,
                QueueJob::new("orders", "new", "first", 3),
                QueueJob::new("orders", "new", "second", 3),
            ])
            .unwrap();
        assert_eq!(results[0].status, QueueJobStatus::Completed);
        assert_eq!(results[1].body, results[2].body);
        assert_eq!(engine.claim_job("orders").unwrap().unwrap().id, "new");
        assert!(engine.claim_job("orders").unwrap().is_none());
    }

    #[test]
    fn persistent_duplicate_push_preserves_existing_job() {
        let (engine, _dir) = setup();
        verify_duplicate_push_preserves_job(engine);
    }

    #[test]
    fn thingdb_duplicate_push_preserves_existing_job() {
        let (engine, _dir) = setup_thingdb();
        verify_duplicate_push_preserves_job(engine);
    }

    #[test]
    fn persistent_duplicate_push_stays_idempotent_after_reopen() {
        let (mut engine, dir) = setup();
        engine
            .push_job(QueueJob::new("orders", "key", "original", 1))
            .unwrap();
        engine.claim_job("orders").unwrap().unwrap();
        engine.nack_job("orders", "key").unwrap().unwrap();
        drop(engine);
        let mut engine = PersistentEngine::open(dir.path()).unwrap();
        let repeated = engine
            .push_job(QueueJob::new("orders", "key", "replacement", 3))
            .unwrap();
        assert_eq!(repeated.status, QueueJobStatus::Dead);
        assert_eq!(repeated.body, "original");
        assert!(engine.claim_job("orders").unwrap().is_none());
        let other = engine
            .push_job(QueueJob::new("other", "key", "independent", 3))
            .unwrap();
        assert_eq!(other.body, "independent");
    }

    fn verify_lease_fencing(mut engine: PersistentEngine) {
        engine
            .push_job(QueueJob::new("work", "job", "payload", 3))
            .unwrap();
        let expired = engine
            .claim_job_with_options("work", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        let current = engine.claim_job("work").unwrap().unwrap();
        let old_lease = expired.lease_id.unwrap();
        let new_lease = current.lease_id.unwrap();
        assert_ne!(old_lease, new_lease);
        assert!(
            engine
                .ack_job_with_lease("work", "job", &old_lease)
                .is_err()
        );
        assert!(
            engine
                .nack_job_with_lease("work", "job", &old_lease, QueueNackOptions::default())
                .is_err()
        );
        assert_eq!(
            engine
                .ack_job_with_lease("work", "job", &new_lease)
                .unwrap()
                .unwrap()
                .status,
            QueueJobStatus::Completed
        );
    }

    #[test]
    fn persistent_rejects_stale_lease() {
        let (engine, _dir) = setup();
        verify_lease_fencing(engine);
    }

    #[test]
    fn thingdb_rejects_stale_lease() {
        let (engine, _dir) = setup_thingdb();
        verify_lease_fencing(engine);
    }

    #[test]
    fn persistent_claims_and_acks_queue_jobs() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3))
            .unwrap();
        let claimed = engine.claim_job("embed").unwrap().unwrap();
        let acked = engine.ack_job("embed", "job-1").unwrap().unwrap();
        assert_eq!(claimed.status, QueueJobStatus::Leased);
        assert_eq!(claimed.attempts, 1);
        assert_eq!(acked.status, QueueJobStatus::Completed);
    }

    #[test]
    fn thingdb_queue_index_ids_accept_raw_and_legacy_values() {
        let (engine, _dir) = setup_thingdb();
        let raw = engine.encode_queue_id("job-raw").unwrap();
        assert_eq!(engine.decode_queue_id(&raw).unwrap(), "job-raw");

        let legacy = serde_json::to_vec("job-legacy").unwrap();
        assert_eq!(engine.decode_queue_id(&legacy).unwrap(), "job-legacy");
    }

    #[test]
    fn thingdb_durable_large_queue_batch_claims_every_ready_job() {
        let (mut engine, _dir) = setup_thingdb();
        let queue = "large-batch";
        let count = 10_000;
        let jobs = (0..count)
            .map(|index| QueueJob::new(queue, format!("job-{index:05}"), "payload", 3))
            .collect();
        engine.push_jobs_batch(jobs).unwrap();

        let queue_prefix = engine.make_queue_prefix(queue);
        let ready_prefix = engine.make_ready_prefix(queue);
        assert_eq!(
            engine.queue_jobs.count_prefix(&queue_prefix).unwrap(),
            count
        );
        assert_eq!(
            engine.ready_jobs.count_prefix(&ready_prefix).unwrap(),
            count
        );
        engine.compact_storage().unwrap();
        assert_eq!(
            engine.queue_jobs.count_prefix(&queue_prefix).unwrap(),
            count
        );
        assert_eq!(
            engine.ready_jobs.count_prefix(&ready_prefix).unwrap(),
            count
        );

        let mut claimed_ids = std::collections::BTreeSet::new();
        while claimed_ids.len() < count {
            let remaining = count - claimed_ids.len();
            let claimed = engine
                .claim_jobs_with_options(
                    queue,
                    QueueClaimOptions::new(86_400_000),
                    remaining.min(MAX_QUEUE_BATCH_ITEMS),
                )
                .unwrap();
            if claimed.is_empty() {
                let jobs = engine.list_jobs(queue).unwrap();
                let ready_jobs = jobs
                    .iter()
                    .filter(|job| job.status == QueueJobStatus::Ready)
                    .count();
                panic!(
                    "ready queue ended early: claimed={}, job records={}, ready jobs={}, ready indexes={}",
                    claimed_ids.len(),
                    jobs.len(),
                    ready_jobs,
                    engine.ready_jobs.count_prefix(&ready_prefix).unwrap(),
                );
            }
            for job in claimed {
                assert!(claimed_ids.insert(job.id), "a queue job was claimed twice");
            }
        }

        assert_eq!(engine.ready_jobs.count_prefix(&ready_prefix).unwrap(), 0);
    }

    #[test]
    fn thingdb_claim_and_ack_uses_one_durable_transition() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3))
            .unwrap();
        let before = engine
            .db
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;

        let completed = engine
            .claim_and_ack("embed", QueueClaimOptions::default())
            .unwrap()
            .unwrap();

        let after = engine
            .db
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        assert_eq!(completed.status, QueueJobStatus::Completed);
        assert_eq!(completed.attempts, 1);
        assert_eq!(after.saturating_sub(before), 1);
        assert!(!engine.queue_lease_counts.contains_key("embed"));
        assert_eq!(
            engine
                .lease_jobs
                .prefix(engine.make_lease_prefix("embed"))
                .count(),
            0
        );
        let diagnostics = engine.queue_diagnostics();
        assert!(diagnostics.ready_entries_examined >= 1);
        assert!(diagnostics.lookup_duration_ns > 0);
        assert!(diagnostics.deserialization_duration_ns > 0);
        assert!(diagnostics.serialization_duration_ns > 0);
    }

    #[test]
    fn thingdb_queue_lease_counts_track_batches_reopen_ack_and_nack() {
        let (mut engine, dir) = setup_thingdb();
        engine
            .push_jobs_batch(
                (0..3)
                    .map(|index| QueueJob::new("lease-counts", format!("job-{index}"), "doc", 3))
                    .collect(),
            )
            .unwrap();

        let claimed = engine
            .claim_jobs_with_options("lease-counts", QueueClaimOptions::default(), 3)
            .unwrap();
        assert_eq!(claimed.len(), 3);
        assert_eq!(engine.queue_lease_counts.get("lease-counts"), Some(&3));
        assert_eq!(
            engine.queue_lease_expirations["lease-counts"]
                .values()
                .sum::<usize>(),
            3
        );

        drop(engine);
        let mut reopened = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert_eq!(reopened.queue_lease_counts.get("lease-counts"), Some(&3));
        assert_eq!(
            reopened.queue_lease_expirations["lease-counts"]
                .values()
                .sum::<usize>(),
            3
        );
        assert!(reopened.queue_has_active_leases("lease-counts"));

        reopened.ack_job("lease-counts", "job-0").unwrap();
        assert_eq!(reopened.queue_lease_counts.get("lease-counts"), Some(&2));
        assert_eq!(
            reopened.queue_lease_expirations["lease-counts"]
                .values()
                .sum::<usize>(),
            2
        );
        reopened.nack_job("lease-counts", "job-1").unwrap();
        assert_eq!(reopened.queue_lease_counts.get("lease-counts"), Some(&1));
        reopened.ack_job("lease-counts", "job-2").unwrap();
        assert!(!reopened.queue_lease_counts.contains_key("lease-counts"));
        assert!(
            !reopened
                .queue_lease_expirations
                .contains_key("lease-counts")
        );
        assert_eq!(
            reopened
                .lease_jobs
                .prefix(reopened.make_lease_prefix("lease-counts"))
                .count(),
            0
        );
    }

    #[test]
    fn thingdb_ready_cursor_advances_and_preserves_delayed_jobs() {
        let (mut engine, _dir) = setup_thingdb();
        let created_at = "2026-01-01T00:00:00.000Z";
        let mut delayed = QueueJob::new("ready-cursor", "delayed", "doc", 2);
        delayed.priority = 2;
        delayed.created_at = created_at.to_string();
        delayed.available_at_ms = unix_timestamp_millis().saturating_add(60_000);
        let mut first = QueueJob::new("ready-cursor", "first", "doc", 1);
        first.priority = 1;
        first.created_at = created_at.to_string();
        let mut second = QueueJob::new("ready-cursor", "second", "doc", 0);
        second.created_at = created_at.to_string();
        engine
            .push_jobs_batch(vec![delayed, first, second])
            .unwrap();

        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "first"
        );
        assert_eq!(
            engine.queue_ready_cursors["ready-cursor"],
            Some((
                engine.make_ready_key("ready-cursor", 2, created_at, "delayed"),
                engine.encode_queue_id("delayed").unwrap(),
            ))
        );

        let mut urgent = QueueJob::new("ready-cursor", "urgent", "doc", 3);
        urgent.priority = 3;
        urgent.created_at = created_at.to_string();
        engine.push_job(urgent).unwrap();
        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "urgent"
        );
        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "second"
        );
    }

    #[test]
    fn thingdb_lease_count_fast_path_skips_empty_queues_and_reclaims_expired_lease() {
        let (mut engine, _dir) = setup_thingdb();
        let examined_before = engine.queue_diagnostics.lease_entries_examined;
        assert!(engine.claim_job("lease-deadlines").unwrap().is_none());
        assert_eq!(
            engine.queue_diagnostics.lease_entries_examined,
            examined_before
        );

        engine
            .push_jobs_batch(
                (0..2)
                    .map(|index| QueueJob::new("lease-deadlines", format!("job-{index}"), "doc", 3))
                    .collect(),
            )
            .unwrap();

        engine
            .claim_job_with_options("lease-deadlines", QueueClaimOptions::new(60_000))
            .unwrap()
            .unwrap();
        let examined_before = engine.queue_diagnostics.lease_entries_examined;
        let second = engine.claim_job("lease-deadlines").unwrap().unwrap();
        assert_eq!(second.id, "job-1");
        assert_eq!(
            engine.queue_diagnostics.lease_entries_examined,
            examined_before
        );
        assert_eq!(engine.queue_lease_counts.get("lease-deadlines"), Some(&2));

        let (mut expired_engine, _dir) = setup_thingdb();
        expired_engine
            .push_job(QueueJob::new("expired-deadline", "job-1", "doc", 3))
            .unwrap();
        let first = expired_engine
            .claim_job_with_options("expired-deadline", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        let examined_before = expired_engine.queue_diagnostics.lease_entries_examined;
        let second = expired_engine
            .claim_job("expired-deadline")
            .unwrap()
            .unwrap();
        assert_eq!(first.attempts, 1);
        assert_eq!(second.attempts, 2);
        assert!(expired_engine.queue_diagnostics.lease_entries_examined > examined_before);
        assert_eq!(
            expired_engine.queue_lease_counts.get("expired-deadline"),
            Some(&1)
        );
        expired_engine.ack_job("expired-deadline", "job-1").unwrap();
        assert!(!expired_engine.queue_has_active_leases("expired-deadline"));
        assert!(
            !expired_engine
                .queue_lease_counts
                .contains_key("expired-deadline")
        );
        assert!(
            !expired_engine
                .queue_lease_expirations
                .contains_key("expired-deadline")
        );
    }

    #[test]
    fn thingdb_claim_and_ack_batch_is_atomic_and_ordered() {
        let (mut engine, dir) = setup_thingdb();
        engine
            .push_jobs_batch(
                (0..4)
                    .map(|index| QueueJob::new("embed", format!("job-{index}"), "doc", 3))
                    .collect(),
            )
            .unwrap();
        let before = engine
            .db
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;

        let completed = engine
            .claim_and_ack_batch("embed", QueueClaimOptions::default(), 3)
            .unwrap();

        let after = engine
            .db
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        assert_eq!(completed.len(), 3);
        assert_eq!(completed[0].id, "job-0");
        assert!(
            completed
                .iter()
                .all(|job| { job.status == QueueJobStatus::Completed && job.attempts == 1 })
        );
        assert_eq!(after.saturating_sub(before), 1);
        assert_eq!(engine.list_jobs("embed").unwrap().len(), 4);
        assert_eq!(
            engine
                .claim_and_ack_batch("embed", QueueClaimOptions::default(), 3)
                .unwrap()
                .len(),
            1
        );
        drop(engine);
        let reopened = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        assert!(
            reopened
                .list_jobs("embed")
                .unwrap()
                .iter()
                .all(|job| job.status == QueueJobStatus::Completed)
        );
    }

    #[test]
    fn thingdb_claim_jobs_and_ack_jobs_each_use_one_atomic_sync() {
        let (mut engine, dir) = setup_thingdb();
        engine
            .push_jobs_batch(
                (0..4)
                    .map(|index| QueueJob::new("batch", format!("job-{index}"), "doc", 3))
                    .collect(),
            )
            .unwrap();

        let before_claim = engine
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        let claimed = engine
            .claim_jobs_with_options("batch", QueueClaimOptions::default(), 3)
            .unwrap();
        let after_claim = engine
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        assert_eq!(claimed.len(), 3);
        assert!(
            claimed
                .iter()
                .all(|job| job.status == QueueJobStatus::Leased)
        );
        assert_eq!(after_claim.saturating_sub(before_claim), 1);
        assert_eq!(
            engine
                .lease_jobs
                .prefix(engine.make_lease_prefix("batch"))
                .count(),
            3
        );

        let mut ids = claimed.iter().map(|job| job.id.clone()).collect::<Vec<_>>();
        ids.push("job-3".to_string());
        assert!(engine.ack_jobs("batch", &ids).is_err());
        assert_eq!(
            engine
                .list_jobs("batch")
                .unwrap()
                .iter()
                .filter(|job| job.status == QueueJobStatus::Leased)
                .count(),
            3,
            "a rejected batch must leave every valid lease untouched"
        );

        ids.pop();
        let before_ack = engine
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        let completed = engine.ack_jobs("batch", &ids).unwrap();
        let after_ack = engine
            .wal_diagnostics()
            .unwrap()
            .unwrap()
            .physical_sync_count;
        assert_eq!(completed.len(), 3);
        assert!(
            completed
                .iter()
                .all(|job| job.status == QueueJobStatus::Completed)
        );
        assert_eq!(after_ack.saturating_sub(before_ack), 1);
        assert_eq!(
            engine
                .lease_jobs
                .prefix(engine.make_lease_prefix("batch"))
                .count(),
            0
        );

        drop(engine);
        let reopened = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        let jobs = reopened.list_jobs("batch").unwrap();
        assert_eq!(
            jobs.iter()
                .filter(|job| job.status == QueueJobStatus::Completed)
                .count(),
            3
        );
        assert_eq!(
            jobs.iter()
                .filter(|job| job.status == QueueJobStatus::Ready)
                .count(),
            1
        );
    }

    #[test]
    fn thingdb_batch_claim_pages_ready_index_and_preserves_delayed_jobs() {
        let (mut engine, _dir) = setup_thingdb();
        let created_at = "2026-01-01T00:00:00.000Z";
        let mut delayed = QueueJob::new("paged-claims", "job-delayed", "doc", 3);
        delayed.priority = 10;
        delayed.created_at = created_at.to_string();
        delayed.available_at_ms = unix_timestamp_millis().saturating_add(60_000);

        let mut jobs = vec![delayed];
        jobs.extend((0..130).map(|index| {
            let mut job = QueueJob::new("paged-claims", format!("job-{index:03}"), "doc", 3);
            job.created_at = created_at.to_string();
            job
        }));
        engine.push_jobs_batch(jobs).unwrap();

        let first = engine
            .claim_jobs_with_options("paged-claims", QueueClaimOptions::default(), 64)
            .unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(first.first().unwrap().id, "job-000");
        assert_eq!(first.last().unwrap().id, "job-063");
        assert_eq!(
            engine.queue_ready_cursors["paged-claims"],
            Some((
                engine.make_ready_key("paged-claims", 10, created_at, "job-delayed"),
                engine.encode_queue_id("job-delayed").unwrap(),
            ))
        );

        let second = engine
            .claim_jobs_with_options("paged-claims", QueueClaimOptions::default(), 64)
            .unwrap();
        assert_eq!(second.len(), 64);
        assert_eq!(second.first().unwrap().id, "job-064");
        assert_eq!(second.last().unwrap().id, "job-127");

        let third = engine
            .claim_jobs_with_options("paged-claims", QueueClaimOptions::default(), 64)
            .unwrap();
        assert_eq!(
            third.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
            ["job-128", "job-129"]
        );
        assert_eq!(
            engine
                .claim_jobs_with_options("paged-claims", QueueClaimOptions::default(), 64)
                .unwrap(),
            Vec::<crate::QueueJob>::new()
        );

        let remaining = engine.list_jobs("paged-claims").unwrap();
        assert_eq!(remaining.len(), 131);
        assert_eq!(
            remaining
                .iter()
                .filter(|job| job.id == "job-delayed" && job.status == QueueJobStatus::Ready)
                .count(),
            1
        );
        assert_eq!(
            remaining
                .iter()
                .filter(|job| job.status == QueueJobStatus::Leased)
                .count(),
            130
        );
    }

    #[test]
    fn thingdb_batch_claim_reads_the_next_ready_cursor_in_the_same_page() {
        let (mut engine, _dir) = setup_thingdb();
        let created_at = "2026-01-01T00:00:00.000Z";
        let jobs = (0..130).map(|index| {
            let mut job = QueueJob::new("page-lookahead", format!("job-{index:03}"), "doc", 3);
            job.created_at = created_at.to_string();
            job
        });
        engine.push_jobs_batch(jobs.collect()).unwrap();

        let scans_before = engine.wal_diagnostics().unwrap().unwrap().scan_count;
        let claimed = engine
            .claim_jobs_with_options("page-lookahead", QueueClaimOptions::default(), 64)
            .unwrap();
        let scans_after = engine.wal_diagnostics().unwrap().unwrap().scan_count;

        assert_eq!(claimed.len(), 64);
        assert_eq!(claimed.first().unwrap().id, "job-000");
        assert_eq!(claimed.last().unwrap().id, "job-063");
        assert_eq!(scans_after.saturating_sub(scans_before), 1);
        assert_eq!(
            engine.queue_ready_cursors["page-lookahead"],
            Some((
                engine.make_ready_key("page-lookahead", 0, created_at, "job-064"),
                engine.encode_queue_id("job-064").unwrap(),
            ))
        );
    }

    #[test]
    fn encrypted_thingdb_batch_claim_preserves_order_across_pages() {
        let dir = tempfile::tempdir().unwrap();
        let options = PersistentOpenOptions {
            backend: PersistentBackend::ThingDb,
            encryption: Some(EncryptionConfig::from_key(&[0x2a_u8; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        let mut engine = PersistentEngine::open_with_options(dir.path(), options).unwrap();
        let created_at = "2026-01-01T00:00:00.000Z";
        let mut delayed = QueueJob::new("encrypted-pages", "job-delayed", "doc", 3);
        delayed.priority = 10;
        delayed.created_at = created_at.to_string();
        delayed.available_at_ms = unix_timestamp_millis().saturating_add(60_000);

        let mut jobs = vec![delayed];
        jobs.extend((0..65).map(|index| {
            let mut job = QueueJob::new("encrypted-pages", format!("job-{index:03}"), "doc", 3);
            job.created_at = created_at.to_string();
            job
        }));
        engine.push_jobs_batch(jobs).unwrap();

        let scans_before = engine.wal_diagnostics().unwrap().unwrap().scan_count;
        let first = engine
            .claim_jobs_with_options("encrypted-pages", QueueClaimOptions::default(), 64)
            .unwrap();
        let scans_after = engine.wal_diagnostics().unwrap().unwrap().scan_count;
        assert_eq!(first.len(), 64);
        assert!(scans_after.saturating_sub(scans_before) <= 2);

        let second = engine
            .claim_jobs_with_options("encrypted-pages", QueueClaimOptions::default(), 64)
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(
            engine
                .claim_jobs_with_options("encrypted-pages", QueueClaimOptions::default(), 64)
                .unwrap(),
            Vec::<crate::QueueJob>::new()
        );
        let claimed_ids = first
            .iter()
            .chain(&second)
            .map(|job| job.id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            claimed_ids.len(),
            65,
            "paged claims must not duplicate jobs"
        );
        assert!((0..65).all(|index| claimed_ids.contains(format!("job-{index:03}").as_str())));
        let jobs = engine.list_jobs("encrypted-pages").unwrap();
        assert!(
            jobs.iter()
                .any(|job| { job.id == "job-delayed" && job.status == QueueJobStatus::Ready })
        );
        assert_eq!(
            jobs.iter()
                .filter(|job| job.status == QueueJobStatus::Leased)
                .count(),
            65
        );
    }

    #[test]
    fn persistent_queue_lease_index_rebuilds_after_reopen() {
        let (mut engine, dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3))
            .unwrap();
        engine
            .claim_job_with_options("embed", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        drop(engine);

        let mut reopened = PersistentEngine::open(dir.path()).unwrap();
        let reclaimed = reopened
            .claim_job_with_options("embed", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        assert_eq!(reclaimed.id, "job-1");
        assert!(reopened.queue_diagnostics().lease_entries_examined >= 1);
    }

    #[test]
    fn persistent_queue_expiry_work_scales_with_active_leases() {
        let (mut engine, _dir) = setup();
        let historical_jobs = 256;
        let jobs = (0..historical_jobs)
            .map(|index| QueueJob::new("embed", format!("historical-{index}"), "doc", 3))
            .collect();
        engine.push_jobs_batch(jobs).unwrap();

        for _ in 0..historical_jobs {
            let claimed = engine.claim_job("embed").unwrap().unwrap();
            engine.ack_job("embed", &claimed.id).unwrap().unwrap();
        }

        engine
            .push_job(QueueJob::new("embed", "active", "doc", 3))
            .unwrap();
        engine
            .claim_job_with_options("embed", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        engine
            .claim_job_with_options("embed", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();

        let diagnostics = engine.queue_diagnostics();
        assert_eq!(diagnostics.lease_entries_examined, 1);
        assert!(diagnostics.lease_entries_examined < historical_jobs as u64);
    }

    #[test]
    fn thingdb_ram_claim_does_not_materialize_all_unexpired_lease_entries() {
        let mut engine = setup_thingdb_memory();
        let queue = "lease-scan";
        let lease_options = QueueClaimOptions::new(86_400_000);
        let existing_leases = 128;

        for index in 0..existing_leases {
            engine
                .push_job(QueueJob::new(
                    queue,
                    format!("leased-{index}"),
                    "payload",
                    3,
                ))
                .unwrap();
            engine
                .claim_job_with_options(queue, lease_options)
                .unwrap()
                .expect("each seeded job should be claimable");
        }

        engine
            .push_job(QueueJob::new(queue, "ready", "payload", 3))
            .unwrap();
        let examined_before = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined;

        let claimed = engine
            .claim_job_with_options(queue, lease_options)
            .unwrap()
            .expect("the ready job should be claimable despite unexpired leases");

        let examined = engine
            .db
            .ram_diagnostics()
            .unwrap()
            .iteration_entries_examined
            .saturating_sub(examined_before);
        assert_eq!(claimed.id, "ready");
        assert!(
            examined <= 2,
            "one lease candidate and one ready candidate should be examined, got {examined}"
        );
    }

    #[test]
    fn persistent_nacks_to_dead_letter_after_max_attempts() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 1))
            .unwrap();
        engine.claim_job("embed").unwrap().unwrap();
        let nacked = engine.nack_job("embed", "job-1").unwrap().unwrap();
        assert_eq!(nacked.status, QueueJobStatus::Dead);
        assert_eq!(engine.list_dead_jobs("embed").unwrap().len(), 1);
    }

    #[test]
    fn persistent_does_not_claim_delayed_jobs() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3).delay_by_ms(60_000))
            .unwrap();
        assert!(engine.claim_job("embed").unwrap().is_none());
    }

    #[test]
    fn persistent_nacks_with_retry_delay() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3))
            .unwrap();
        engine.claim_job("embed").unwrap().unwrap();
        let retried = engine
            .nack_job_with_options("embed", "job-1", QueueNackOptions::new(60_000))
            .unwrap()
            .unwrap();
        assert_eq!(retried.status, QueueJobStatus::Ready);
        assert!(engine.claim_job("embed").unwrap().is_none());
    }

    #[test]
    fn persistent_queue_counts() {
        let (mut engine, _dir) = setup();
        assert_eq!(engine.count_active_jobs().unwrap(), 0);
        assert_eq!(engine.count_dead_jobs().unwrap(), 0);
        engine
            .push_job(QueueJob::new("work", "j1", "p1", 3))
            .unwrap();
        engine
            .push_job(QueueJob::new("work", "j2", "p2", 3))
            .unwrap();
        engine
            .push_job(QueueJob::new("other", "j3", "p3", 1))
            .unwrap();
        assert_eq!(engine.count_active_jobs().unwrap(), 3);
        engine.claim_job("other").unwrap();
        engine.nack_job("other", "j3").unwrap();
        assert_eq!(engine.count_dead_jobs().unwrap(), 1);
        assert_eq!(engine.count_active_jobs().unwrap(), 2);
    }

    #[test]
    fn persistent_lists_queues() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("work", "j1", "p1", 3))
            .unwrap();
        engine
            .push_job(QueueJob::new("jobs", "j2", "p2", 3))
            .unwrap();
        let mut queues = engine.list_queues().unwrap();
        queues.sort();
        assert_eq!(queues, vec!["jobs", "work"]);
    }

    #[test]
    fn persistent_claim_reclaims_expired_lease() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("embed", "job-1", "doc-1", 3))
            .unwrap();
        let first = engine
            .claim_job_with_options("embed", QueueClaimOptions::new(0))
            .unwrap()
            .unwrap();
        let second = engine.claim_job("embed").unwrap().unwrap();
        assert_eq!(first.status, QueueJobStatus::Leased);
        assert_eq!(second.status, QueueJobStatus::Leased);
        assert_eq!(second.attempts, 2);
    }

    #[test]
    fn persistent_priority_ordering() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "low", "body", 3).with_priority(0))
            .unwrap();
        engine
            .push_job(QueueJob::new("q", "high", "body", 3).with_priority(10))
            .unwrap();
        engine
            .push_job(QueueJob::new("q", "mid", "body", 3).with_priority(5))
            .unwrap();
        let first = engine.claim_job("q").unwrap().unwrap();
        assert_eq!(first.id, "high", "highest priority claimed first");
        let second = engine.claim_job("q").unwrap().unwrap();
        assert_eq!(second.id, "mid", "medium priority claimed second");
        let third = engine.claim_job("q").unwrap().unwrap();
        assert_eq!(third.id, "low", "lowest priority claimed last");
    }

    // ── LinkStore ─────────────────────────────────────────────────────────

    #[test]
    fn persistent_create_get_delete_link() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("n", "a", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("n", "b", "{}"))
            .unwrap();
        let link = engine
            .create_link(Link::new("n/a", "connects", "n/b"))
            .unwrap();
        assert_ne!(link.id, "");
        let fetched = engine.get_link(&link.id).unwrap().unwrap();
        assert_eq!(fetched.id, link.id);
        assert!(engine.delete_link(&link.id).unwrap());
        assert!(engine.get_link(&link.id).unwrap().is_none());
    }

    #[test]
    fn persistent_neighbor_query() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("n", "a", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("n", "b", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("n", "c", "{}"))
            .unwrap();
        engine
            .create_link(Link::new("n/a", "knows", "n/b"))
            .unwrap();
        engine
            .create_link(Link::new("n/a", "knows", "n/c"))
            .unwrap();
        let outgoing = engine
            .get_neighbors("n/a", LinkDirection::Outgoing, LinkQueryOptions::default())
            .unwrap();
        assert_eq!(outgoing.len(), 2);
        let incoming = engine
            .get_neighbors("n/b", LinkDirection::Incoming, LinkQueryOptions::default())
            .unwrap();
        assert_eq!(incoming.len(), 1);
    }

    #[test]
    fn persistent_link_count() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("n", "a", "{}"))
            .unwrap();
        engine
            .put_object(MemoryObject::new("n", "b", "{}"))
            .unwrap();
        assert_eq!(engine.count_links().unwrap(), 0);
        engine
            .create_link(Link::new("n/a", "knows", "n/b"))
            .unwrap();
        assert_eq!(engine.count_links().unwrap(), 1);
    }

    // ── Searcher (naive — Tantivy is feature-gated) ──────────────────────

    #[test]
    fn persistent_search_objects_and_events() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("docs", "a", r#"{"text":"hello world"}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "b",
                r#"{"text":"goodbye world"}"#,
            ))
            .unwrap();
        engine
            .append_event(MemoryEvent::new("audit", "test", "hello event"))
            .unwrap();
        let results = engine.search("hello", SearchOptions::default()).unwrap();
        assert_eq!(results.len(), 2);
        let kinds: Vec<&str> = results.iter().map(|h| h.kind.as_str()).collect();
        assert!(kinds.contains(&"object"));
        assert!(kinds.contains(&"event"));
    }

    #[test]
    fn persistent_search_with_collections() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("docs", "a", r#"{"text":"hello world"}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("notes", "b", r#"{"text":"hello there"}"#))
            .unwrap();
        let opts = SearchOptions {
            collections: Some(vec!["docs".into()]),
            ..Default::default()
        };
        let results = engine.search("hello", opts).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].collection, "docs");
    }

    #[test]
    fn persistent_search_fallback_filters_before_limit() {
        let (mut engine, _dir) = setup_thingdb();
        engine.search_mode = PersistentSearchMode::PersistentNoRebuild;
        engine
            .put_object(MemoryObject::new(
                "docs",
                "excluded",
                r#"{"text":"needle","tag":"other"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "included");
    }

    // ── Tantivy search (feature-gated) ──────────────────────────────────

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_applies_metadata_filter_before_limit() {
        let (mut engine, _dir) = setup_thingdb();
        for index in 0..4 {
            engine
                .put_object(MemoryObject::new(
                    "docs",
                    format!("excluded-{index}"),
                    r#"{"text":"needle needle needle needle","tag":"other"}"#,
                ))
                .unwrap();
        }
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-a",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-b",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(2),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|hit| hit.id.starts_with("included-")));
        assert!(results.iter().all(|hit| hit.score > 0.0));
        assert!(results[0].score >= results[1].score);
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_finds_eligible_hit_after_many_filtered_matches() {
        let (mut engine, _dir) = setup_thingdb();
        for index in 0..1_005 {
            engine
                .put_object(MemoryObject::new(
                    "docs",
                    format!("excluded-{index:04}"),
                    r#"{"text":"needle needle needle","tag":"other"}"#,
                ))
                .unwrap();
        }
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-late",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "included-late");
        assert!(results[0].score > 0.0);
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_applies_collection_filter_before_limit() {
        let (mut engine, _dir) = setup_thingdb();
        engine
            .put_object(MemoryObject::new(
                "excluded",
                "high-score",
                r#"{"text":"needle needle needle needle"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "included",
                "eligible",
                r#"{"text":"needle"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    collections: Some(vec!["included".to_string()]),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].collection, "included");
        assert_eq!(results[0].id, "eligible");
        assert!(results[0].score > 0.0);
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_search_indexes_on_put() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "a",
                r#"{"text":"unique_search_term_xyz"}"#,
            ))
            .unwrap();
        let results = engine
            .search("unique_search_term_xyz", SearchOptions::default())
            .unwrap();
        assert_eq!(
            results.len(),
            1,
            "search must find indexed content immediately after put"
        );
        assert_eq!(results[0].id, "a");
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_coalesces_mutations_without_timing_assumptions() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                search_commit_interval_ms: 5_000,
                search_commit_batch_size: 32,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();

        for value in 0..4 {
            engine
                .put_object(MemoryObject::new(
                    "docs",
                    "same",
                    format!(r#"{{"text":"version-{value}"}}"#),
                ))
                .unwrap();
        }

        let queued = engine.storage_maintenance_status();
        assert!(queued.search_mutations_queued >= 4);
        assert!(queued.search_mutations_coalesced >= 1);
        assert!(queued.search_queue_depth <= 1);
        assert_eq!(
            engine
                .search("version-3", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_commits_after_debounce_without_blocking_primary_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                search_commit_interval_ms: 10,
                search_commit_batch_size: 32,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();

        for index in 0..1_000 {
            engine
                .put_object(MemoryObject::new(
                    "bulk",
                    format!("object-{index}"),
                    format!(r#"{{"text":"bulk-term-{index}"}}"#),
                ))
                .unwrap();
        }
        assert_eq!(engine.count_objects().unwrap(), 1_000);

        std::thread::sleep(Duration::from_millis(200));
        let status = engine.storage_maintenance_status();
        assert!(status.search_mutations_queued >= 1_000);
        assert!(status.search_mutations_committed > 0);
        assert_eq!(
            engine
                .search("bulk-term-999", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn async_search_queue_overflow_preserves_primary_writes() {
        let queue = SearchMutationQueue::new(1);
        let first = MemoryObject::new("docs", "one", r#"{"text":"one"}"#);
        let second = MemoryObject::new("docs", "two", r#"{"text":"two"}"#);
        assert!(queue.enqueue(
            "object:docs/one".to_string(),
            SearchIndexMutation::UpsertObject {
                collection: first.key.collection,
                id: first.key.id,
                body: first.body,
            }
        ));
        assert!(!queue.enqueue(
            "object:docs/two".to_string(),
            SearchIndexMutation::UpsertObject {
                collection: second.key.collection,
                id: second.key.id,
                body: second.body,
            }
        ));
        let snapshot = queue.snapshot();
        assert!(snapshot.stale);
        assert!(snapshot.pending.keys().next().is_none());
        assert_eq!(snapshot.queued, 2);
        assert!(snapshot.last_error.is_some());
    }

    #[cfg(feature = "search")]
    #[test]
    fn legacy_search_schema_is_rebuilt_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(MemoryObject::new(
                    "legacy",
                    "object",
                    r#"{"text":"legacy_search_term"}"#,
                ))
                .unwrap();
        }

        let search_dir = dir.path().join("search");
        std::fs::remove_dir_all(&search_dir).unwrap();
        std::fs::create_dir_all(&search_dir).unwrap();
        let mut schema_builder = tantivy::schema::Schema::builder();
        schema_builder.add_text_field("body", tantivy::schema::TEXT | tantivy::schema::STORED);
        let legacy_schema = schema_builder.build();
        tantivy::Index::create_in_dir(&search_dir, legacy_schema).unwrap();

        let engine = PersistentEngine::open(dir.path()).unwrap();
        let results = engine
            .search("legacy_search_term", SearchOptions::default())
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "object");
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_search_removes_on_delete() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "to-delete",
                r#"{"text":"deletable_content"}"#,
            ))
            .unwrap();
        // Should be findable after put
        assert_eq!(
            engine
                .search("deletable_content", SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
        // Delete and verify it's gone from search
        engine.delete_object("docs", "to-delete").unwrap();
        let after = engine
            .search("deletable_content", SearchOptions::default())
            .unwrap();
        assert_eq!(
            after.len(),
            0,
            "deleted object must not appear in search results"
        );
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_search_deleted_batch_removes_from_index() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "a",
                r#"{"text":"batch_deleted_a"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "b",
                r#"{"text":"batch_deleted_b"}"#,
            ))
            .unwrap();
        assert_eq!(
            engine
                .search("batch_deleted", SearchOptions::default())
                .unwrap()
                .len(),
            2
        );
        let keys = vec![
            ("docs".to_string(), "a".to_string()),
            ("docs".to_string(), "b".to_string()),
        ];
        engine.delete_objects_batch(&keys).unwrap();
        let after = engine
            .search("batch_deleted", SearchOptions::default())
            .unwrap();
        assert_eq!(
            after.len(),
            0,
            "batch-deleted objects must be removed from search index"
        );
    }

    // ── AggregateStore ────────────────────────────────────────────────────

    #[test]
    fn persistent_aggregate_count_sum_avg() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("stats", "a", r#"{"val":10}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("stats", "b", r#"{"val":20}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("stats", "c", r#"{"val":30}"#))
            .unwrap();
        let count = engine
            .aggregate(
                "stats",
                &AggregateOptions {
                    function: AggregateFunction::Count,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(count.total, 3.0);
        let sum = engine
            .aggregate(
                "stats",
                &AggregateOptions {
                    function: AggregateFunction::Sum,
                    field: Some("val".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(sum.total, 60.0);
        let avg = engine
            .aggregate(
                "stats",
                &AggregateOptions {
                    function: AggregateFunction::Avg,
                    field: Some("val".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(avg.total, 20.0);
    }

    #[test]
    fn persistent_aggregate_group_by() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new(
                "sales",
                "a",
                r#"{"region":"EU","val":100}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "sales",
                "b",
                r#"{"region":"US","val":200}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "sales",
                "c",
                r#"{"region":"EU","val":50}"#,
            ))
            .unwrap();
        let result = engine
            .aggregate(
                "sales",
                &AggregateOptions {
                    function: AggregateFunction::Sum,
                    field: Some("val".into()),
                    group_by: Some("region".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(result.total, 350.0);
        assert_eq!(result.groups.len(), 2);
        for group in &result.groups {
            match group.key.as_str() {
                "EU" => assert_eq!(group.value, 150.0),
                "US" => assert_eq!(group.value, 200.0),
                _ => panic!("unexpected group key"),
            }
        }
    }

    #[test]
    fn persistent_timeseries_bucketing() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("events", "a", r#"{"val":1}"#))
            .unwrap();
        engine
            .put_object(MemoryObject::new("events", "b", r#"{"val":2}"#))
            .unwrap();
        let result = engine
            .timeseries(
                "events",
                &TimeSeriesOptions {
                    function: AggregateFunction::Count,
                    bucket: TimeBucket::Day,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(result.buckets.len(), 1);
        assert_eq!(result.buckets[0].value, 2.0);
    }

    #[test]
    fn timestamp_before_compares_epoch_milliseconds() {
        assert!(timestamp_before("1970-01-01T00:00:00.999Z", 1_000));
        assert!(!timestamp_before("1970-01-01T00:00:01.000Z", 1_000));
        assert!(!timestamp_before("not-a-timestamp", 1_000));
    }

    #[test]
    fn timeseries_buckets_normalize_offsets_to_utc() {
        assert_eq!(
            bucket_label_for_date("2026-01-01T00:30:00+02:00", TimeBucket::Day),
            "2025-12-31"
        );
        assert_eq!(
            bucket_label_for_date("2026-01-01T00:30:00+02:00", TimeBucket::Week),
            "2025-W01"
        );
    }

    // ── ready_jobs index behavior (Persistent-specific) ───────────────────────

    #[test]
    fn persistent_ready_jobs_indexes_on_push() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "j1", "body", 3))
            .unwrap();
        let prefix = b"q\0";
        let count = engine.ready_jobs.prefix(prefix).count();
        assert_eq!(count, 1, "ready_jobs must have one entry after push");
    }

    #[test]
    fn persistent_ready_jobs_removed_on_claim() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "j1", "body", 3))
            .unwrap();
        engine.claim_job("q").unwrap();
        let prefix = b"q\0";
        let count = engine.ready_jobs.prefix(prefix).count();
        assert_eq!(
            count, 0,
            "ready_jobs must be empty after claiming the only job"
        );
    }

    #[test]
    fn persistent_ready_jobs_priority_order() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "low", "body", 3).with_priority(0))
            .unwrap();
        engine
            .push_job(QueueJob::new("q", "high", "body", 3).with_priority(10))
            .unwrap();
        // ready_jobs should iterate in priority order (highest first)
        let prefix = b"q\0";
        let keys: Vec<Vec<u8>> = engine
            .ready_jobs
            .prefix(prefix)
            .map(|kv| {
                let (k, _) = guard_data(kv).unwrap();
                k
            })
            .collect();
        assert_eq!(keys.len(), 2);
        // First key should contain "high" — it has higher priority
        let first_key_str = String::from_utf8_lossy(&keys[0]);
        assert!(
            first_key_str.contains("high"),
            "first ready entry should be high-priority job; got {first_key_str}"
        );
    }

    #[test]
    fn persistent_ready_jobs_fifo_order() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "first", "body", 3))
            .unwrap();
        // Slight delay so created_at differs
        std::thread::sleep(std::time::Duration::from_millis(5));
        engine
            .push_job(QueueJob::new("q", "second", "body", 3))
            .unwrap();
        let prefix = b"q\0";
        let keys: Vec<Vec<u8>> = engine
            .ready_jobs
            .prefix(prefix)
            .map(|kv| {
                let (k, _) = guard_data(kv).unwrap();
                k
            })
            .collect();
        assert_eq!(keys.len(), 2);
        let first_key_str = String::from_utf8_lossy(&keys[0]);
        assert!(
            first_key_str.contains("first"),
            "first ready entry should be FIFO; got {first_key_str}"
        );
    }

    #[test]
    fn persistent_ready_jobs_reindex_on_nack() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "j1", "body", 3))
            .unwrap();
        engine.claim_job("q").unwrap();
        let prefix = b"q\0";
        assert_eq!(engine.ready_jobs.prefix(prefix).count(), 0);
        // Nack with no delay — should re-index into ready_jobs
        engine
            .nack_job_with_options("q", "j1", QueueNackOptions::new(0))
            .unwrap();
        assert_eq!(
            engine.ready_jobs.prefix(prefix).count(),
            1,
            "ready_jobs must have entry after nack with retry"
        );
    }

    #[test]
    fn persistent_ready_jobs_reindex_on_lease_expire() {
        let (mut engine, _dir) = setup();
        engine
            .push_job(QueueJob::new("q", "j1", "body", 3))
            .unwrap();
        // Claim with zero lease so it immediately expires
        engine
            .claim_job_with_options("q", QueueClaimOptions::new(0))
            .unwrap();
        // The claim method should have reaped the expired lease and re-indexed
        let prefix = b"q\0";
        let _count = engine.ready_jobs.prefix(prefix).count();
        // claim_job called next will reap expired lease and return the job
        let claimed = engine.claim_job("q").unwrap();
        assert!(
            claimed.is_some(),
            "job should be claimable after lease expires"
        );
        let job = claimed.unwrap();
        assert_eq!(job.attempts, 2, "second attempt after lease expiry");
        assert_eq!(
            engine.ready_jobs.prefix(prefix).count(),
            0,
            "ready_jobs must be empty after re-claiming"
        );
    }

    // ── VectorStore ───────────────────────────────────────────────────────

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_returns_by_cosine_similarity() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(
                MemoryObject::new("docs", "a", r#"{"text":"alpha"}"#)
                    .with_vector(vec![1.0, 0.0, 0.0]),
            )
            .unwrap();
        engine
            .put_object(
                MemoryObject::new("docs", "b", r#"{"text":"beta"}"#)
                    .with_vector(vec![0.0, 1.0, 0.0]),
            )
            .unwrap();

        let results = engine
            .vector_search("docs", &[0.9, 0.1, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "a");
        assert!(results[0].score > results[1].score);
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_reads_versioned_and_legacy_vector_records() {
        let (mut engine, _dir) = setup();
        for id in ["new", "json", "legacy"] {
            engine
                .put_object(MemoryObject::new("docs", id, "{}"))
                .unwrap();
        }
        engine
            .vectors
            .insert(
                engine.make_vector_key("docs", "json"),
                engine
                    .serialize(&StoredVector {
                        collection: "docs".into(),
                        id: "json".into(),
                        vector: vec![0.8, 0.2],
                    })
                    .unwrap(),
            )
            .unwrap();
        engine
            .vectors
            .insert(
                engine.make_vector_key("docs", "legacy"),
                engine.serialize(&vec![0.6, 0.4]).unwrap(),
            )
            .unwrap();
        engine.add_vector("docs", "new", &[1.0, 0.0]).unwrap();

        let results = engine
            .vector_search("docs", &[1.0, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            ["new", "json", "legacy"]
        );
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_respects_filter() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(
                MemoryObject::new("docs", "a", r#"{"tag":"x"}"#).with_vector(vec![1.0, 0.0]),
            )
            .unwrap();
        engine
            .put_object(
                MemoryObject::new("docs", "b", r#"{"tag":"y"}"#).with_vector(vec![0.0, 1.0]),
            )
            .unwrap();

        let results = engine
            .vector_search(
                "docs",
                &[1.0, 0.0],
                VectorSearchOptions {
                    filter: Some(serde_json::json!({"tag": "x"})),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "a");
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_excludes_deleted_objects() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("docs", "a", "{}").with_vector(vec![1.0, 0.0]))
            .unwrap();
        engine.delete_object("docs", "a").unwrap();
        let results = engine
            .vector_search("docs", &[1.0, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(results, Vec::new());
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_respects_top_k() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(
                MemoryObject::new("docs", "a", r#"{"text":"alpha"}"#).with_vector(vec![1.0, 0.0]),
            )
            .unwrap();
        engine
            .put_object(
                MemoryObject::new("docs", "b", r#"{"text":"beta"}"#).with_vector(vec![0.0, 1.0]),
            )
            .unwrap();

        let results = engine
            .vector_search(
                "docs",
                &[1.0, 0.0],
                VectorSearchOptions {
                    top_k: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "a");
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_top_k_applies_filter_before_limit() {
        let (mut engine, _dir) = setup();
        for (id, tag, vector) in [
            ("a", "skip", vec![1.0, 0.0]),
            ("b", "keep", vec![0.8, 0.2]),
            ("c", "keep", vec![0.0, 1.0]),
            ("d", "keep", vec![1.0, 0.0]),
        ] {
            let body = format!(r#"{{"tag":"{tag}"}}"#);
            engine
                .put_object(MemoryObject::new("docs", id, body).with_vector(vector))
                .unwrap();
        }
        engine
            .put_object(MemoryObject::new("docs-other", "x", "{}").with_vector(vec![1.0, 0.0]))
            .unwrap();
        let results = engine
            .vector_search(
                "docs",
                &[1.0, 0.0],
                VectorSearchOptions {
                    top_k: Some(1),
                    filter: Some(serde_json::json!({"tag": "keep"})),
                },
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "d");
        let tied = engine
            .vector_search(
                "docs",
                &[1.0, 0.0],
                VectorSearchOptions {
                    top_k: Some(1),
                    filter: None,
                },
            )
            .unwrap();
        assert_eq!(tied[0].id, "a");
        engine
            .objects
            .remove(engine.make_object_key("docs", "a"))
            .unwrap();
        let without_orphan = engine
            .vector_search(
                "docs",
                &[1.0, 0.0],
                VectorSearchOptions {
                    top_k: Some(1),
                    filter: None,
                },
            )
            .unwrap();
        assert_eq!(without_orphan[0].id, "d");
        assert_eq!(
            engine
                .vector_search(
                    "docs",
                    &[1.0, 0.0],
                    VectorSearchOptions {
                        top_k: Some(0),
                        filter: None,
                    }
                )
                .unwrap(),
            Vec::new()
        );
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_empty_collection_returns_empty() {
        let (engine, _dir) = setup();
        let results = engine
            .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(results, Vec::new());
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_rejects_dimension_mismatch() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("docs", "a", "{}").with_vector(vec![1.0, 0.0]))
            .unwrap();

        let error = engine
            .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
            .unwrap_err();
        assert!(
            matches!(error, ThingdError::InvalidInput(message) if message.contains("dimension"))
        );
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_rejects_empty_query() {
        let (engine, _dir) = setup();
        let error = engine
            .vector_search("docs", &[], VectorSearchOptions::default())
            .unwrap_err();
        assert!(matches!(error, ThingdError::InvalidInput(message) if message.contains("empty")));
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_put_object_without_vector_does_not_store_vector() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new("docs", "a", "{}"))
            .unwrap();
        let results = engine
            .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(results, Vec::new());
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_search_persists_across_engine_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(
                    MemoryObject::new("docs", "a", r#"{"text":"persist"}"#)
                        .with_vector(vec![1.0, 0.0, 0.0]),
                )
                .unwrap();
        }
        {
            let engine = PersistentEngine::open(dir.path()).unwrap();
            let results = engine
                .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
                .unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].id, "a");
        }
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn encrypted_vector_records_survive_backup_and_keep_json_read_support() {
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source");
        let backup_path = dir.path().join("backup");
        let options = PersistentOpenOptions {
            encryption: Some(EncryptionConfig::from_key(&[0x7a_u8; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        {
            let mut engine =
                PersistentEngine::open_with_options(&source_path, options.clone()).unwrap();
            for id in ["new", "json"] {
                engine
                    .put_object(MemoryObject::new("docs", id, "{}"))
                    .unwrap();
            }
            engine
                .vectors
                .insert(
                    engine.make_vector_key("docs", "json"),
                    engine
                        .serialize(&StoredVector {
                            collection: "docs".into(),
                            id: "json".into(),
                            vector: vec![0.8, 0.2],
                        })
                        .unwrap(),
                )
                .unwrap();
            engine.add_vector("docs", "new", &[1.0, 0.0]).unwrap();
            engine.backup_to(&backup_path).unwrap();
        }

        let backup = PersistentEngine::open_with_options(&backup_path, options).unwrap();
        let results = backup
            .vector_search("docs", &[1.0, 0.0], VectorSearchOptions::default())
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            ["new", "json"]
        );
    }

    // ── Reopen tests ─────────────────────────────────────────────────────────

    #[test]
    fn persistent_event_sequence_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let stream = "test-stream";
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            let e1 = engine
                .append_event(MemoryEvent::new(stream, "t1", "{}"))
                .unwrap();
            assert_eq!(e1.sequence, 1);
            let e2 = engine
                .append_event(MemoryEvent::new(stream, "t2", "{}"))
                .unwrap();
            assert_eq!(e2.sequence, 2);
        }
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            // Next event should continue at sequence 3
            let e3 = engine
                .append_event(MemoryEvent::new(stream, "t3", "{}"))
                .unwrap();
            assert_eq!(
                e3.sequence, 3,
                "sequence must continue from durable max after reopen"
            );
            // Sequence 1 should not be overwritten
            let events = engine
                .list_events(Some(stream), ListEventsOptions::default())
                .unwrap();
            assert_eq!(events.len(), 3);
        }
    }

    #[test]
    fn persistent_event_idempotency_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let stream = "test-stream";
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            let mut e = MemoryEvent::new(stream, "t1", r#"{"x":1}"#);
            e.idempotency_key = "key-1".to_string();
            let e1 = engine.append_event(e).unwrap();
            assert_eq!(e1.sequence, 1);
        }
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            // Same idempotency key — must return existing event, not duplicate
            let mut e = MemoryEvent::new(stream, "t1", r#"{"x":1}"#);
            e.idempotency_key = "key-1".to_string();
            let e2 = engine.append_event(e).unwrap();
            assert_eq!(
                e2.sequence, 1,
                "idempotency must be preserved across reopen"
            );
            // New event should continue
            let e3 = engine
                .append_event(MemoryEvent::new(stream, "t2", "{}"))
                .unwrap();
            assert_eq!(e3.sequence, 2);
        }
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(
                    MemoryObject::new("docs", "a", r#"{"text":"persist"}"#)
                        .with_vector(vec![1.0, 0.0, 0.0]),
                )
                .unwrap();
        }
        {
            let engine = PersistentEngine::open(dir.path()).unwrap();
            let results = engine
                .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
                .unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].id, "a");
        }
    }

    #[cfg(feature = "vectors")]
    #[test]
    fn persistent_vector_removed_on_update_without_vector_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            engine
                .put_object(
                    MemoryObject::new("docs", "a", r#"{"v":1}"#).with_vector(vec![1.0, 0.0, 0.0]),
                )
                .unwrap();
        }
        {
            let mut engine = PersistentEngine::open(dir.path()).unwrap();
            // Update without vector — old vector must be removed
            engine
                .put_object(MemoryObject::new("docs", "a", r#"{"v":2}"#))
                .unwrap();
        }
        {
            let engine = PersistentEngine::open(dir.path()).unwrap();
            let results = engine
                .vector_search("docs", &[1.0, 0.0, 0.0], VectorSearchOptions::default())
                .unwrap();
            assert_eq!(results.len(), 0, "vector must survive reopen and removal");
        }
    }

    // ── Shared contract tests ───────────────────────────────────────────────

    fn setup_persistent() -> (PersistentEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let engine = PersistentEngine::open(dir.path()).unwrap();
        (engine, dir)
    }

    fn setup_thingdb() -> (PersistentEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        (engine, dir)
    }

    fn setup_thingdb_memory() -> PersistentEngine {
        PersistentEngine::open_in_memory_with_backend(PersistentBackend::ThingDb).unwrap()
    }

    #[test]
    fn atomic_write_survives_reopen_on_durable_backends() {
        use crate::ThingStore;
        use serde_json::json;

        for backend in [PersistentBackend::RocksDb, PersistentBackend::ThingDb] {
            let directory = tempfile::tempdir().unwrap();
            let options = PersistentOpenOptions {
                backend,
                ..PersistentOpenOptions::default()
            };
            let request: crate::AtomicWriteRequest = serde_json::from_value(json!({
                "writes": [{"collection":"orders","id":"one","body":{"total":42},"expectedVersion":0}],
                "events": [{"stream":"orders","type":"created","body":{"id":"one"},"idempotencyKey":"one"}]
            })).unwrap();
            {
                let mut engine =
                    PersistentEngine::open_with_options(directory.path(), options.clone()).unwrap();
                engine
                    .execute_atomic_write_with_replication(
                        request.clone(),
                        Some(&crate::ReplicationConfig::source("test")),
                    )
                    .unwrap();
            }
            let mut engine =
                PersistentEngine::open_with_options(directory.path(), options).unwrap();
            assert_eq!(
                engine.get_object("orders", "one").unwrap().unwrap().version,
                1
            );
            assert_eq!(
                engine
                    .list_events(Some("orders"), crate::ListEventsOptions::default())
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                engine
                    .list_events(
                        Some(crate::REPLICATION_STREAM),
                        crate::ListEventsOptions::default()
                    )
                    .unwrap()
                    .len(),
                2
            );
            assert!(matches!(
                engine.execute_atomic_write(request),
                Err(ThingdError::Conflict(_))
            ));
        }
    }

    #[test]
    fn thingdb_backend_runs_shared_contracts() {
        let (mut engine, _dir) = setup_thingdb();
        crate::contract_tests::test_contract_atomic_write(&mut engine);
        crate::contract_tests::test_contract_object_lifecycle(&mut engine);
        crate::contract_tests::test_contract_object_create_only_cas(&mut engine);
        crate::contract_tests::test_contract_object_batches_and_ordering(&mut engine);
        crate::contract_tests::test_contract_link_consistency(&mut engine);
        crate::contract_tests::test_contract_link_import_and_listing(&mut engine);
        crate::contract_tests::test_contract_vector_lifecycle(&mut engine);
        crate::contract_tests::test_contract_schema_store(&mut engine);
        crate::contract_tests::test_contract_indexes(&mut engine);
        crate::contract_tests::test_contract_event_idempotency(&mut engine);
        crate::contract_tests::test_contract_event_pages(&mut engine);
        crate::contract_tests::test_contract_queue_lifecycle(&mut engine);
        crate::contract_tests::test_contract_queue_batch_lifecycle(&mut engine);
        crate::contract_tests::test_contract_delayed_job(&mut engine);
        crate::contract_tests::test_contract_lease_expiration(&mut engine);
        crate::contract_tests::test_contract_nack_dead_letter(&mut engine);
        crate::contract_tests::test_contract_search(&mut engine);
    }

    #[test]
    fn contract_object_lifecycle() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_atomic_write(&mut engine);
        crate::contract_tests::test_contract_object_lifecycle(&mut engine);
        crate::contract_tests::test_contract_object_create_only_cas(&mut engine);
        crate::contract_tests::test_contract_object_batches_and_ordering(&mut engine);
        crate::contract_tests::test_contract_link_consistency(&mut engine);
        crate::contract_tests::test_contract_link_import_and_listing(&mut engine);
    }

    #[test]
    fn contract_vector_lifecycle() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_vector_lifecycle(&mut engine);
    }

    #[test]
    fn contract_schema_store() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_schema_store(&mut engine);
        crate::contract_tests::test_contract_indexes(&mut engine);
    }

    #[test]
    fn contract_event_idempotency() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_event_idempotency(&mut engine);
    }

    #[test]
    fn contract_queue_lifecycle() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_queue_lifecycle(&mut engine);
        crate::contract_tests::test_contract_queue_batch_lifecycle(&mut engine);
    }

    #[test]
    fn contract_delayed_job() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_delayed_job(&mut engine);
    }

    #[test]
    fn contract_lease_expiration() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_lease_expiration(&mut engine);
    }

    #[test]
    fn contract_nack_dead_letter() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_nack_dead_letter(&mut engine);
    }

    #[test]
    fn thingdb_memory_runs_shared_contracts_without_filesystem_state() {
        let mut engine = setup_thingdb_memory();
        crate::contract_tests::test_contract_atomic_write(&mut engine);
        assert!(engine.is_in_memory());
        assert_eq!(engine.journal_bytes(), 0);
        assert_eq!(engine.journal_count(), 0);

        crate::contract_tests::test_contract_object_lifecycle(&mut engine);
        crate::contract_tests::test_contract_object_create_only_cas(&mut engine);
        crate::contract_tests::test_contract_object_batches_and_ordering(&mut engine);
        crate::contract_tests::test_contract_link_consistency(&mut engine);
        crate::contract_tests::test_contract_link_import_and_listing(&mut engine);
        crate::contract_tests::test_contract_vector_lifecycle(&mut engine);
        crate::contract_tests::test_contract_schema_store(&mut engine);
        crate::contract_tests::test_contract_indexes(&mut engine);
        crate::contract_tests::test_contract_event_idempotency(&mut engine);
        crate::contract_tests::test_contract_queue_lifecycle(&mut engine);
        crate::contract_tests::test_contract_queue_batch_lifecycle(&mut engine);
        crate::contract_tests::test_contract_delayed_job(&mut engine);
        crate::contract_tests::test_contract_lease_expiration(&mut engine);
        crate::contract_tests::test_contract_nack_dead_letter(&mut engine);
        crate::contract_tests::test_contract_search(&mut engine);

        assert!(engine.compact_storage().is_err());
        assert_eq!(engine.journal_bytes(), 0);
        assert_eq!(engine.journal_count(), 0);
        drop(engine);
    }

    #[cfg(feature = "search")]
    #[test]
    fn thingdb_memory_search_rebuild_is_filesystem_isolated() {
        static CURRENT_DIR_LOCK: OnceLock<TestMutex<()>> = OnceLock::new();
        let _lock = CURRENT_DIR_LOCK
            .get_or_init(|| TestMutex::new(()))
            .lock()
            .unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let before = std::fs::read_dir(sandbox.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(sandbox.path()).unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut engine = setup_thingdb_memory();
            assert!(engine.is_in_memory());
            assert!(!engine.search_rebuild_required());
            assert_eq!(engine.journal_bytes(), 0);
            assert_eq!(engine.journal_count(), 0);

            engine
                .put_object(MemoryObject::new(
                    "notes",
                    "one",
                    r#"{"text":"alpha only"}"#,
                ))
                .unwrap();
            assert_eq!(
                engine
                    .search("alpha", SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );

            engine
                .put_object(MemoryObject::new("notes", "one", r#"{"text":"beta only"}"#))
                .unwrap();
            assert_eq!(
                engine.search("alpha", SearchOptions::default()).unwrap(),
                Vec::<crate::SearchHit>::new()
            );
            assert_eq!(
                engine
                    .search("beta", SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );

            engine
                .append_event(MemoryEvent::new(
                    "audit",
                    "indexed",
                    r#"{"text":"event-term"}"#,
                ))
                .unwrap();
            assert_eq!(
                engine
                    .search("event-term", SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );
            engine
                .create_link(Link::new("notes/one", "mentions", "notes/two"))
                .unwrap();
            engine.delete_object("notes", "one").unwrap();
            assert_eq!(
                engine.search("beta", SearchOptions::default()).unwrap(),
                Vec::<crate::SearchHit>::new()
            );

            // Exercise the defensive rebuild path. It must create a RAM index
            // and must not write a rebuild generation or marker.
            engine.search_index = None;
            engine.search_rebuild_required = true;
            engine.search_rebuild = None;
            let mut complete = false;
            for _ in 0..64 {
                complete = engine.search_rebuild_step(1).unwrap();
                if complete {
                    break;
                }
            }
            assert!(complete, "in-memory search rebuild did not complete");
            assert!(!engine.search_rebuild_required());
            assert_eq!(
                engine
                    .search("event-term", SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );
            drop(engine);
        }));

        std::env::set_current_dir(original_dir).unwrap();
        result.unwrap();

        let after = std::fs::read_dir(sandbox.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(before, after, "ThingDB RAM search created filesystem state");
    }

    #[test]
    fn differential_matrix_matches_memory_and_durable_backends() {
        let memory =
            crate::contract_tests::run_differential_scenario(&mut crate::MemoryEngine::new())
                .unwrap();
        let thingdb_memory =
            crate::contract_tests::run_differential_scenario(&mut setup_thingdb_memory()).unwrap();

        let rocksdb_dir = tempfile::tempdir().unwrap();
        let mut rocksdb = PersistentEngine::open(rocksdb_dir.path()).unwrap();
        let rocksdb_digest =
            crate::contract_tests::run_differential_scenario(&mut rocksdb).unwrap();

        let thingdb_dir = tempfile::tempdir().unwrap();
        let mut thingdb = PersistentEngine::open_with_options(
            thingdb_dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        let thingdb_digest =
            crate::contract_tests::run_differential_scenario(&mut thingdb).unwrap();

        assert_eq!(
            memory, thingdb_memory,
            "MemoryEngine vs ThingDB RAM mismatch"
        );
        assert_eq!(memory, rocksdb_digest, "MemoryEngine vs RocksDB mismatch");
        assert_eq!(
            memory, thingdb_digest,
            "MemoryEngine vs durable ThingDB mismatch"
        );
    }

    #[test]
    fn contract_search() {
        let (mut engine, _dir) = setup_persistent();
        crate::contract_tests::test_contract_search(&mut engine);
    }
}

#[cfg(all(test, feature = "thingdb-backend", not(feature = "rocksdb-backend")))]
mod thingdb_search_tests {
    use super::*;
    use crate::store::{ObjectStore, Searcher};

    #[test]
    fn filtered_search_global_heap_stays_within_requested_limit() {
        let limit = 7;
        let mut hits = BinaryHeap::with_capacity(limit);
        for segment_ord in 0..32 {
            for doc_id in 0..16 {
                retain_top_search_hit(
                    &mut hits,
                    RankedSearchDoc {
                        score: (segment_ord * 16 + doc_id) as f32,
                        address: tantivy::DocAddress::new(segment_ord, doc_id),
                    },
                    limit,
                );
                assert!(hits.len() <= limit);
            }
        }

        assert_eq!(hits.len(), limit);
        assert_eq!(hits.peek().unwrap().score, 505.0);
    }

    fn setup() -> (PersistentEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        (engine, dir)
    }

    #[test]
    fn persistent_search_fallback_filters_before_limit() {
        let (mut engine, _dir) = setup();
        engine.search_mode = PersistentSearchMode::PersistentNoRebuild;
        engine
            .put_object(MemoryObject::new(
                "docs",
                "excluded",
                r#"{"text":"needle","tag":"other"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "included");
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_applies_metadata_filter_before_limit() {
        let (mut engine, _dir) = setup();
        for index in 0..4 {
            engine
                .put_object(MemoryObject::new(
                    "docs",
                    format!("excluded-{index}"),
                    r#"{"text":"needle needle needle needle","tag":"other"}"#,
                ))
                .unwrap();
        }
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-a",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-b",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(2),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|hit| hit.id.starts_with("included-")));
        assert!(results.iter().all(|hit| hit.score > 0.0));
        assert!(results[0].score >= results[1].score);
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_finds_eligible_hit_after_many_filtered_matches() {
        let (mut engine, _dir) = setup();
        for index in 0..1_005 {
            engine
                .put_object(MemoryObject::new(
                    "docs",
                    format!("excluded-{index:04}"),
                    r#"{"text":"needle needle needle","tag":"other"}"#,
                ))
                .unwrap();
        }
        engine
            .put_object(MemoryObject::new(
                "docs",
                "included-late",
                r#"{"text":"needle","tag":"wanted"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    filter: Some(serde_json::json!({"tag": "wanted"})),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "included-late");
        assert!(results[0].score > 0.0);
    }

    #[cfg(feature = "search")]
    #[test]
    fn persistent_tantivy_search_applies_collection_filter_before_limit() {
        let (mut engine, _dir) = setup();
        engine
            .put_object(MemoryObject::new(
                "excluded",
                "high-score",
                r#"{"text":"needle needle needle needle"}"#,
            ))
            .unwrap();
        engine
            .put_object(MemoryObject::new(
                "included",
                "eligible",
                r#"{"text":"needle"}"#,
            ))
            .unwrap();
        engine.stop_search_worker();

        let results = engine
            .search(
                "needle",
                SearchOptions {
                    limit: Some(1),
                    collections: Some(vec!["included".to_string()]),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].collection, "included");
        assert_eq!(results[0].id, "eligible");
        assert!(results[0].score > 0.0);
    }
}

#[cfg(all(test, feature = "thingdb-backend"))]
mod thingdb_queue_cursor_tests {
    use super::*;

    #[test]
    fn ready_cursor_advances_and_preserves_delayed_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PersistentEngine::open_with_options(
            dir.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )
        .unwrap();
        let created_at = "2026-01-01T00:00:00.000Z";
        let mut delayed = QueueJob::new("ready-cursor", "delayed", "doc", 2);
        delayed.priority = 2;
        delayed.created_at = created_at.to_string();
        delayed.available_at_ms = unix_timestamp_millis().saturating_add(60_000);
        let mut first = QueueJob::new("ready-cursor", "first", "doc", 1);
        first.priority = 1;
        first.created_at = created_at.to_string();
        let mut second = QueueJob::new("ready-cursor", "second", "doc", 0);
        second.created_at = created_at.to_string();
        engine
            .push_jobs_batch(vec![delayed, first, second])
            .unwrap();

        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "first"
        );
        assert_eq!(
            engine.queue_ready_cursors["ready-cursor"],
            Some((
                engine.make_ready_key("ready-cursor", 2, created_at, "delayed"),
                engine.encode_queue_id("delayed").unwrap(),
            ))
        );

        let mut urgent = QueueJob::new("ready-cursor", "urgent", "doc", 3);
        urgent.priority = 3;
        urgent.created_at = created_at.to_string();
        engine.push_job(urgent).unwrap();
        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "urgent"
        );
        assert_eq!(
            engine.claim_job("ready-cursor").unwrap().unwrap().id,
            "second"
        );
    }
}
