//! PostgreSQL storage and background synchronization for Shadow Mode.

use crate::persistent::{ShadowConfig, ShadowState, ShadowStatus};
use crate::storage_backend::ShadowJournalEntry;
use crate::storage_backend::{Database, KeyspaceCreateOptions};
use crate::{PersistentBackend, ThingdError, ThingdResult};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const CHECKPOINT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Internal PostgreSQL primitives for staging a complete shadow generation.
///
/// The caller owns worker scheduling and local journal acknowledgement. A
/// generation is not active until `promote_generation` commits.
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct PgShadowStore {
    pool: PgPool,
    instance_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct PgShadowStatus {
    pub(crate) generation_id: Option<String>,
    pub(crate) cursor: u64,
    pub(crate) status: String,
}

impl PgShadowStore {
    pub(crate) async fn connect(connection_string: &str, instance_id: &str) -> ThingdResult<Self> {
        if instance_id.is_empty() || instance_id.len() > 128 {
            return Err(ThingdError::Storage(
                "shadow instance ID must be 1 to 128 bytes".to_string(),
            ));
        }
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect(connection_string)
            .await
            .map_err(|_| ThingdError::Storage("failed to connect to Shadow PostgreSQL".into()))?;
        Self::from_pool(pool, instance_id).await
    }

    async fn from_pool(pool: PgPool, instance_id: &str) -> ThingdResult<Self> {
        if instance_id.is_empty() || instance_id.len() > 128 {
            return Err(ThingdError::Storage(
                "shadow instance ID must be 1 to 128 bytes".to_string(),
            ));
        }
        let store = Self {
            pool,
            instance_id: instance_id.to_string(),
        };
        store.ensure_schema().await?;
        Ok(store)
    }

    async fn ensure_schema(&self) -> ThingdResult<()> {
        for statement in [
            "CREATE TABLE IF NOT EXISTS thingd_shadow_schema (singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton), version integer NOT NULL)",
            "CREATE TABLE IF NOT EXISTS thingd_shadow_state (instance_id text PRIMARY KEY, active_generation text, cursor bigint NOT NULL DEFAULT 0, status text NOT NULL DEFAULT 'empty')",
            "CREATE TABLE IF NOT EXISTS thingd_shadow_generations (instance_id text NOT NULL, generation_id text NOT NULL, backend text NOT NULL, checkpoint_cursor bigint NOT NULL, cursor bigint NOT NULL, state text NOT NULL, PRIMARY KEY (instance_id, generation_id))",
            "CREATE TABLE IF NOT EXISTS thingd_shadow_files (instance_id text NOT NULL, generation_id text NOT NULL, path text NOT NULL, size_bytes bigint NOT NULL, checksum bytea NOT NULL, chunk_count integer NOT NULL, PRIMARY KEY (instance_id, generation_id, path))",
            "CREATE TABLE IF NOT EXISTS thingd_shadow_chunks (instance_id text NOT NULL, generation_id text NOT NULL, path text NOT NULL, chunk_index integer NOT NULL, data bytea NOT NULL, PRIMARY KEY (instance_id, generation_id, path, chunk_index))",
            "CREATE TABLE IF NOT EXISTS thingd_shadow_journal (instance_id text NOT NULL, generation_id text NOT NULL, sequence bigint NOT NULL, payload bytea NOT NULL, PRIMARY KEY (instance_id, generation_id, sequence))",
        ] {
            sqlx::query(statement)
                .execute(&self.pool)
                .await
                .map_err(storage_error)?;
        }
        sqlx::query("INSERT INTO thingd_shadow_schema (singleton, version) VALUES (true, 1) ON CONFLICT (singleton) DO NOTHING")
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        let schema_version: i32 =
            sqlx::query_scalar("SELECT version FROM thingd_shadow_schema WHERE singleton = true")
                .fetch_one(&self.pool)
                .await
                .map_err(storage_error)?;
        if schema_version != 1 {
            return Err(ThingdError::Storage(format!(
                "unsupported Shadow PostgreSQL schema version {schema_version}"
            )));
        }
        sqlx::query("INSERT INTO thingd_shadow_state (instance_id, status) VALUES ($1, 'empty') ON CONFLICT (instance_id) DO NOTHING")
            .bind(&self.instance_id)
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    /// Stage a disk checkpoint in bounded chunks. The previous generation is
    /// untouched until the caller catches up its journal and promotes this one.
    pub(crate) async fn stage_checkpoint(
        &self,
        checkpoint_path: &Path,
        backend: PersistentBackend,
        checkpoint_cursor: u64,
    ) -> ThingdResult<String> {
        let cursor = i64::try_from(checkpoint_cursor).map_err(|_| {
            ThingdError::Storage("shadow cursor exceeds PostgreSQL bigint range".to_string())
        })?;
        let generation_id = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
        );
        let backend_name = match backend {
            PersistentBackend::RocksDb => "rocksdb",
            PersistentBackend::ThingDb => "thingdb",
        };
        sqlx::query("INSERT INTO thingd_shadow_generations (instance_id, generation_id, backend, checkpoint_cursor, cursor, state) VALUES ($1, $2, $3, $4, $4, 'staging')")
            .bind(&self.instance_id)
            .bind(&generation_id)
            .bind(backend_name)
            .bind(cursor)
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;

        let result = self.upload_directory(&generation_id, checkpoint_path).await;
        if let Err(error) = result {
            let _ = sqlx::query("UPDATE thingd_shadow_generations SET state = 'failed' WHERE instance_id = $1 AND generation_id = $2")
                .bind(&self.instance_id)
                .bind(&generation_id)
                .execute(&self.pool)
                .await;
            return Err(error);
        }
        sqlx::query("UPDATE thingd_shadow_generations SET state = 'ready' WHERE instance_id = $1 AND generation_id = $2 AND state = 'staging'")
            .bind(&self.instance_id)
            .bind(&generation_id)
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(generation_id)
    }

    async fn upload_directory(&self, generation_id: &str, root: &Path) -> ThingdResult<()> {
        if !root.is_dir() {
            return Err(ThingdError::Storage(
                "shadow checkpoint must be a directory".to_string(),
            ));
        }
        let mut paths = Vec::new();
        collect_files(root, root, &mut paths)?;
        for (relative, absolute) in paths {
            let mut file = File::open(&absolute).map_err(storage_error)?;
            let mut hasher = Sha256::new();
            let mut buffer = vec![0_u8; CHECKPOINT_CHUNK_BYTES];
            let mut total = 0_u64;
            let mut chunk_index = 0_i32;
            loop {
                let count = file.read(&mut buffer).map_err(storage_error)?;
                if count == 0 {
                    break;
                }
                let chunk = &buffer[..count];
                hasher.update(chunk);
                total = total
                    .checked_add(u64::try_from(count).unwrap_or(u64::MAX))
                    .ok_or_else(|| ThingdError::Storage("checkpoint size overflow".into()))?;
                sqlx::query("INSERT INTO thingd_shadow_chunks (instance_id, generation_id, path, chunk_index, data) VALUES ($1, $2, $3, $4, $5)")
                    .bind(&self.instance_id)
                    .bind(generation_id)
                    .bind(&relative)
                    .bind(chunk_index)
                    .bind(chunk)
                    .execute(&self.pool)
                    .await
                    .map_err(storage_error)?;
                chunk_index = chunk_index.checked_add(1).ok_or_else(|| {
                    ThingdError::Storage("checkpoint has too many chunks".to_string())
                })?;
            }
            let checksum = hasher.finalize().to_vec();
            sqlx::query("INSERT INTO thingd_shadow_files (instance_id, generation_id, path, size_bytes, checksum, chunk_count) VALUES ($1, $2, $3, $4, $5, $6)")
                .bind(&self.instance_id)
                .bind(generation_id)
                .bind(&relative)
                .bind(i64::try_from(total).map_err(|_| {
                    ThingdError::Storage("checkpoint file exceeds PostgreSQL bigint range".into())
                })?)
                .bind(checksum)
                .bind(chunk_index)
                .execute(&self.pool)
                .await
                .map_err(storage_error)?;
        }
        Ok(())
    }

    /// Apply an ordered batch once and advance its cursor in the same PG commit.
    pub(crate) async fn apply_journal(
        &self,
        generation_id: &str,
        entries: &[ShadowJournalEntry],
    ) -> ThingdResult<u64> {
        let mut tx = self.pool.begin().await.map_err(storage_error)?;
        let row = sqlx::query("SELECT checkpoint_cursor, cursor, state FROM thingd_shadow_generations WHERE instance_id = $1 AND generation_id = $2 FOR UPDATE")
            .bind(&self.instance_id)
            .bind(generation_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(storage_error)?;
        let mut cursor = u64::try_from(row.get::<i64, _>("cursor"))
            .map_err(|_| ThingdError::Storage("negative shadow cursor".to_string()))?;
        let checkpoint_cursor = nonnegative_cursor(row.get("checkpoint_cursor"))?;
        let state: String = row.get("state");
        if state != "ready" {
            return Err(ThingdError::Storage(
                "shadow generation is not ready for journal changes".to_string(),
            ));
        }
        for entry in entries {
            if entry.sequence <= cursor {
                if entry.sequence > checkpoint_cursor {
                    let encoded = entry.encode().map_err(storage_error)?;
                    let stored = sqlx::query_scalar::<_, Vec<u8>>("SELECT payload FROM thingd_shadow_journal WHERE instance_id = $1 AND generation_id = $2 AND sequence = $3")
                        .bind(&self.instance_id)
                        .bind(generation_id)
                        .bind(i64::try_from(entry.sequence).unwrap_or(i64::MAX))
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(storage_error)?;
                    if stored.as_deref() != Some(encoded.as_slice()) {
                        return Err(ThingdError::Storage(
                            "duplicate shadow sequence has different contents".to_string(),
                        ));
                    }
                }
                continue;
            }
            if entry.sequence != cursor.saturating_add(1) {
                return Err(ThingdError::Storage(format!(
                    "shadow journal gap: expected {}, received {}",
                    cursor.saturating_add(1),
                    entry.sequence
                )));
            }
            let sequence = i64::try_from(entry.sequence).map_err(|_| {
                ThingdError::Storage("shadow cursor exceeds PostgreSQL bigint range".to_string())
            })?;
            sqlx::query("INSERT INTO thingd_shadow_journal (instance_id, generation_id, sequence, payload) VALUES ($1, $2, $3, $4)")
                .bind(&self.instance_id)
                .bind(generation_id)
                .bind(sequence)
                .bind(entry.encode().map_err(storage_error)?)
                .execute(&mut *tx)
                .await
                .map_err(storage_error)?;
            cursor = entry.sequence;
        }
        sqlx::query("UPDATE thingd_shadow_generations SET cursor = $3 WHERE instance_id = $1 AND generation_id = $2")
            .bind(&self.instance_id)
            .bind(generation_id)
            .bind(i64::try_from(cursor).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        sqlx::query("UPDATE thingd_shadow_state SET cursor = $3 WHERE instance_id = $1 AND active_generation = $2")
            .bind(&self.instance_id)
            .bind(generation_id)
            .bind(i64::try_from(cursor).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        tx.commit().await.map_err(storage_error)?;
        Ok(cursor)
    }

    /// Make a fully caught up generation active without disturbing its predecessor on failure.
    pub(crate) async fn promote_generation(
        &self,
        generation_id: &str,
        expected_cursor: u64,
    ) -> ThingdResult<()> {
        let expected_cursor = i64::try_from(expected_cursor).map_err(|_| {
            ThingdError::Storage("shadow cursor exceeds PostgreSQL bigint range".to_string())
        })?;
        let mut tx = self.pool.begin().await.map_err(storage_error)?;
        let row = sqlx::query("SELECT cursor, state FROM thingd_shadow_generations WHERE instance_id = $1 AND generation_id = $2 FOR UPDATE")
            .bind(&self.instance_id)
            .bind(generation_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(storage_error)?;
        if row.get::<i64, _>("cursor") != expected_cursor
            || row.get::<String, _>("state") != "ready"
        {
            return Err(ThingdError::Storage(
                "shadow generation is not caught up to the requested cursor".to_string(),
            ));
        }
        sqlx::query("UPDATE thingd_shadow_state SET active_generation = $2, cursor = $3, status = 'ready' WHERE instance_id = $1")
            .bind(&self.instance_id)
            .bind(generation_id)
            .bind(expected_cursor)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        tx.commit().await.map_err(storage_error)
    }

    /// Restore the active generation and replay its committed journal into a
    /// fresh local directory. The caller validates the engine and chooses cutover.
    pub(crate) async fn restore_active(
        &self,
        destination: &Path,
        backend: PersistentBackend,
    ) -> ThingdResult<u64> {
        if destination.exists() {
            return Err(ThingdError::Storage(
                "restore destination already exists".to_string(),
            ));
        }
        let row = sqlx::query("SELECT g.backend, g.checkpoint_cursor, g.cursor, g.state, s.active_generation, s.cursor AS active_cursor, s.status AS shadow_status FROM thingd_shadow_generations g JOIN thingd_shadow_state s USING (instance_id) WHERE g.instance_id = $1 AND g.generation_id = s.active_generation")
            .bind(&self.instance_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| ThingdError::Storage("no active shadow generation".to_string()))?;
        let expected_backend: &str = match backend {
            PersistentBackend::RocksDb => "rocksdb",
            PersistentBackend::ThingDb => "thingdb",
        };
        let found_backend: String = row.get("backend");
        let generation_state: String = row.get("state");
        let shadow_status: String = row.get("shadow_status");
        let checkpoint_cursor = nonnegative_cursor(row.get("checkpoint_cursor"))?;
        let generation_cursor = nonnegative_cursor(row.get("cursor"))?;
        let active_cursor = nonnegative_cursor(row.get("active_cursor"))?;
        if found_backend != expected_backend
            || generation_state != "ready"
            || shadow_status != "ready"
            || generation_cursor != active_cursor
        {
            return Err(ThingdError::Storage(
                "active shadow generation metadata is inconsistent".to_string(),
            ));
        }
        let generation_id: String = row.get("active_generation");
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(storage_error)?;
        }
        std::fs::create_dir(destination).map_err(storage_error)?;
        if let Err(error) = self.restore_files(&generation_id, destination).await {
            let _ = std::fs::remove_dir_all(destination);
            return Err(error);
        }
        let replay_result = self
            .replay_journal(
                &generation_id,
                destination,
                backend,
                checkpoint_cursor,
                active_cursor,
            )
            .await;
        if let Err(error) = replay_result {
            let _ = std::fs::remove_dir_all(destination);
            return Err(error);
        }
        Ok(active_cursor)
    }

    async fn restore_files(&self, generation_id: &str, destination: &Path) -> ThingdResult<()> {
        let mut files = sqlx::query("SELECT path, size_bytes, checksum, chunk_count FROM thingd_shadow_files WHERE instance_id = $1 AND generation_id = $2 ORDER BY path")
            .bind(&self.instance_id)
            .bind(generation_id)
            .fetch(&self.pool);
        while let Some(row) = files.try_next().await.map_err(storage_error)? {
            let relative: String = row.get("path");
            validate_relative_path(&relative)?;
            let expected_size = nonnegative_cursor(row.get("size_bytes"))?;
            let expected_checksum: Vec<u8> = row.get("checksum");
            let expected_chunks: i32 = row.get("chunk_count");
            if expected_chunks < 0 {
                return Err(ThingdError::Storage(
                    "invalid chunk count in shadow manifest".to_string(),
                ));
            }
            let path = destination.join(&relative);
            let parent = path.parent().ok_or_else(|| {
                ThingdError::Storage("invalid path in shadow manifest".to_string())
            })?;
            std::fs::create_dir_all(parent).map_err(storage_error)?;
            let mut output = File::create(&path).map_err(storage_error)?;
            let mut hasher = Sha256::new();
            let mut total = 0_u64;
            let mut expected_index = 0_i32;
            let mut chunks = sqlx::query("SELECT chunk_index, data FROM thingd_shadow_chunks WHERE instance_id = $1 AND generation_id = $2 AND path = $3 ORDER BY chunk_index")
                .bind(&self.instance_id)
                .bind(generation_id)
                .bind(&relative)
                .fetch(&self.pool);
            while let Some(chunk) = chunks.try_next().await.map_err(storage_error)? {
                let chunk_index: i32 = chunk.get("chunk_index");
                let data: Vec<u8> = chunk.get("data");
                if chunk_index != expected_index {
                    return Err(ThingdError::Storage(
                        "checkpoint chunks are missing or out of order".to_string(),
                    ));
                }
                output.write_all(&data).map_err(storage_error)?;
                hasher.update(&data);
                total = total
                    .checked_add(u64::try_from(data.len()).unwrap_or(u64::MAX))
                    .ok_or_else(|| ThingdError::Storage("checkpoint size overflow".into()))?;
                expected_index = expected_index.checked_add(1).ok_or_else(|| {
                    ThingdError::Storage("checkpoint has too many chunks".to_string())
                })?;
            }
            output.sync_all().map_err(storage_error)?;
            if expected_index != expected_chunks
                || total != expected_size
                || hasher.finalize().as_slice() != expected_checksum.as_slice()
            {
                return Err(ThingdError::Storage(
                    "checkpoint file failed size or checksum validation".to_string(),
                ));
            }
        }
        Ok(())
    }

    async fn replay_journal(
        &self,
        generation_id: &str,
        destination: &Path,
        backend: PersistentBackend,
        checkpoint_cursor: u64,
        target_cursor: u64,
    ) -> ThingdResult<()> {
        let database = Database::builder_with_backend(destination, backend.into())
            .open()
            .map_err(storage_error)?;
        let mut next_sequence = checkpoint_cursor.saturating_add(1);
        let mut entries = sqlx::query("SELECT sequence, payload FROM thingd_shadow_journal WHERE instance_id = $1 AND generation_id = $2 AND sequence > $3 AND sequence <= $4 ORDER BY sequence")
            .bind(&self.instance_id)
            .bind(generation_id)
            .bind(i64::try_from(checkpoint_cursor).unwrap_or(i64::MAX))
            .bind(i64::try_from(target_cursor).unwrap_or(i64::MAX))
            .fetch(&self.pool);
        while let Some(row) = entries.try_next().await.map_err(storage_error)? {
            let sequence = nonnegative_cursor(row.get("sequence"))?;
            if sequence != next_sequence {
                return Err(ThingdError::Storage(format!(
                    "shadow restore journal gap: expected {next_sequence}, received {sequence}"
                )));
            }
            let data: Vec<u8> = row.get("payload");
            let entry = ShadowJournalEntry::decode(&data).map_err(storage_error)?;
            if entry.sequence != sequence {
                return Err(ThingdError::Storage(
                    "shadow journal sequence does not match its row".to_string(),
                ));
            }
            let mut batch = database.batch();
            for operation in entry.operations {
                let keyspace = database
                    .keyspace(&operation.keyspace, KeyspaceCreateOptions::default)
                    .map_err(storage_error)?;
                match operation.value {
                    Some(value) => batch.insert_owned(&keyspace, operation.key, value),
                    None => batch.remove_owned(&keyspace, operation.key),
                }
            }
            batch.commit().map_err(storage_error)?;
            next_sequence = next_sequence.saturating_add(1);
        }
        if next_sequence != target_cursor.saturating_add(1) {
            return Err(ThingdError::Storage(format!(
                "shadow restore ended at cursor {}, expected {target_cursor}",
                next_sequence.saturating_sub(1)
            )));
        }
        database
            .acknowledge_shadow_journal(target_cursor)
            .map_err(storage_error)?;
        drop(database);
        Ok(())
    }

    pub(crate) async fn status(&self) -> ThingdResult<PgShadowStatus> {
        let row = sqlx::query("SELECT active_generation, cursor, status FROM thingd_shadow_state WHERE instance_id = $1")
            .bind(&self.instance_id)
            .fetch_one(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(PgShadowStatus {
            generation_id: row.try_get("active_generation").map_err(storage_error)?,
            cursor: u64::try_from(row.get::<i64, _>("cursor"))
                .map_err(|_| ThingdError::Storage("negative shadow cursor".to_string()))?,
            status: row.get("status"),
        })
    }
}

const JOURNAL_PAGE_ENTRIES: usize = 256;
const JOURNAL_PAGE_BYTES: usize = 4 * 1024 * 1024;

#[allow(clippy::redundant_pub_crate)]
pub(crate) fn spawn_background_worker(
    database: Database,
    source_path: PathBuf,
    backend: PersistentBackend,
    config: ShadowConfig,
    status: Arc<Mutex<ShadowStatus>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            set_worker_status(
                &status,
                ShadowState::Failed,
                None,
                Some("failed to start shadow worker"),
            );
            return;
        };
        let mut store = None;
        let poll_interval_ms = config.poll_interval_ms.max(10);
        let mut retry_delay_ms = poll_interval_ms;
        while !stop.load(Ordering::Acquire) {
            let result = match store.as_ref() {
                Some(store) => runtime.block_on(sync_once_with_store(
                    &database,
                    &source_path,
                    backend,
                    store,
                )),
                None => match runtime.block_on(PgShadowStore::connect(
                    &config.connection_string,
                    &config.instance_id,
                )) {
                    Ok(connected) => {
                        set_worker_status(&status, ShadowState::Syncing, None, None);
                        let result = runtime.block_on(sync_once_with_store(
                            &database,
                            &source_path,
                            backend,
                            &connected,
                        ));
                        store = Some(connected);
                        result
                    },
                    Err(_) => Err(WorkerError::Retryable),
                },
            };
            let retrying = match result {
                Ok(cursor) => {
                    retry_delay_ms = poll_interval_ms;
                    set_worker_status(&status, ShadowState::Ready, Some(cursor), None);
                    false
                },
                Err(WorkerError::RebuildRequired) => {
                    set_worker_status(
                        &status,
                        ShadowState::RebuildRequired,
                        None,
                        Some("shadow journal requires a fresh checkpoint; local writes continue"),
                    );
                    false
                },
                Err(WorkerError::Retryable) => {
                    set_worker_status(
                        &status,
                        ShadowState::Degraded,
                        None,
                        Some("shadow provider is unavailable; local writes continue"),
                    );
                    true
                },
                Err(WorkerError::Fatal) => {
                    set_worker_status(
                        &status,
                        ShadowState::Failed,
                        None,
                        Some("shadow synchronization stopped due to inconsistent state"),
                    );
                    return;
                },
            };
            let wait_ms = if retrying {
                retry_delay_ms
            } else {
                poll_interval_ms
            };
            let mut slept = 0;
            while slept < wait_ms && !stop.load(Ordering::Acquire) {
                let sleep_ms = (wait_ms - slept).min(25);
                thread::sleep(Duration::from_millis(sleep_ms));
                slept += sleep_ms;
            }
            if retrying {
                retry_delay_ms = retry_delay_ms.saturating_mul(2).min(30_000);
            }
        }
    })
}

#[derive(Debug)]
enum WorkerError {
    Retryable,
    RebuildRequired,
    Fatal,
}

async fn sync_once_with_store(
    database: &Database,
    source_path: &Path,
    backend: PersistentBackend,
    store: &PgShadowStore,
) -> Result<u64, WorkerError> {
    let remote = store.status().await.map_err(|_| WorkerError::Retryable)?;
    let mut generation_id = remote.generation_id;
    let mut cursor = remote.cursor;
    let is_bootstrap = generation_id.is_none()
        || database
            .shadow_generation_required()
            .map_err(|_| WorkerError::Fatal)?;
    if is_bootstrap {
        let checkpoint_path = checkpoint_path(source_path);
        if checkpoint_path.exists() {
            std::fs::remove_dir_all(&checkpoint_path).map_err(|_| WorkerError::Fatal)?;
        }
        let checkpoint_cursor = create_shadow_checkpoint(database, source_path, &checkpoint_path)
            .map_err(|_| WorkerError::Fatal)?;
        let staged = store
            .stage_checkpoint(&checkpoint_path, backend, checkpoint_cursor)
            .await;
        let _ = std::fs::remove_dir_all(&checkpoint_path);
        let staged = staged.map_err(|_| WorkerError::Retryable)?;
        generation_id = Some(staged);
        cursor = checkpoint_cursor;
    }
    let generation_id = generation_id.ok_or(WorkerError::Fatal)?;
    loop {
        let page = database
            .read_shadow_journal(cursor, JOURNAL_PAGE_ENTRIES, JOURNAL_PAGE_BYTES)
            .map_err(|error| {
                if error.to_string().contains("fresh snapshot") {
                    WorkerError::RebuildRequired
                } else {
                    WorkerError::Fatal
                }
            })?;
        if page.entries.is_empty() {
            break;
        }
        cursor = store
            .apply_journal(&generation_id, &page.entries)
            .await
            .map_err(|_| WorkerError::Retryable)?;
        if !is_bootstrap {
            database
                .acknowledge_shadow_journal(cursor)
                .map_err(|_| WorkerError::Fatal)?;
        }
    }
    if is_bootstrap {
        store
            .promote_generation(&generation_id, cursor)
            .await
            .map_err(|_| WorkerError::Retryable)?;
        acknowledge_through(database, cursor).map_err(|_| WorkerError::Fatal)?;
        database
            .clear_shadow_generation_required()
            .map_err(|_| WorkerError::Fatal)?;
    }
    Ok(cursor)
}

fn create_shadow_checkpoint(
    database: &Database,
    source_path: &Path,
    checkpoint_path: &Path,
) -> Result<u64, crate::ThingdError> {
    let cursor = database
        .checkpoint_to(checkpoint_path)
        .map_err(|error| crate::ThingdError::Storage(error.to_string()))?
        .ok_or_else(|| crate::ThingdError::Storage("shadow journal is not enabled".into()))?;
    for marker in [
        ".thingd-storage.json",
        ".thingd-encryption",
        ".thingd-encryption-check",
    ] {
        let source = source_path.join(marker);
        if source.is_file() {
            std::fs::copy(&source, checkpoint_path.join(marker))
                .map_err(|error| crate::ThingdError::Storage(error.to_string()))?;
        }
    }
    Ok(cursor)
}

fn checkpoint_path(source_path: &Path) -> PathBuf {
    source_path.with_file_name(format!(
        ".thingd-shadow-checkpoint-{}-{}",
        std::process::id(),
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    ))
}

fn acknowledge_through(
    database: &Database,
    target: u64,
) -> Result<(), crate::storage_backend::Error> {
    let mut acknowledged = database.shadow_journal_acknowledged()?;
    while acknowledged < target {
        acknowledged = target.min(acknowledged.saturating_add(1_024));
        database.acknowledge_shadow_journal(acknowledged)?;
    }
    Ok(())
}

fn set_worker_status(
    status: &Mutex<ShadowStatus>,
    state: ShadowState,
    cursor: Option<u64>,
    error: Option<&str>,
) {
    if let Ok(mut status) = status.lock() {
        status.state = state;
        if cursor.is_some() {
            status.committed_cursor = cursor;
        }
        status.last_error = error.map(str::to_string);
    }
}

fn collect_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> ThingdResult<()> {
    for entry in std::fs::read_dir(directory).map_err(storage_error)? {
        let entry = entry.map_err(storage_error)?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(storage_error)?;
        if file_type.is_dir() {
            collect_files(root, &path, files)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(storage_error)?
                .to_str()
                .ok_or_else(|| ThingdError::Storage("checkpoint path is not UTF-8".into()))?
                .replace(std::path::MAIN_SEPARATOR, "/");
            validate_relative_path(&relative)?;
            files.push((relative, path));
        } else {
            return Err(ThingdError::Storage(
                "unsupported entry in shadow checkpoint".to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_relative_path(relative: &str) -> ThingdResult<()> {
    let path = Path::new(relative);
    if relative.contains('\\')
        || path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ThingdError::Storage(
            "unsafe path in shadow checkpoint".to_string(),
        ));
    }
    Ok(())
}

fn storage_error<E>(_: E) -> ThingdError {
    ThingdError::Storage("Shadow PostgreSQL operation failed".to_string())
}

fn nonnegative_cursor(value: i64) -> ThingdResult<u64> {
    u64::try_from(value).map_err(|_| ThingdError::Storage("negative shadow cursor".to_string()))
}

#[cfg(test)]
mod tests {
    use super::{PgShadowStore, sync_once_with_store};
    use crate::PersistentBackend;
    use crate::storage_backend::{
        Database, KeyspaceCreateOptions, ShadowJournalEntry, ShadowJournalOperation, StorageBackend,
    };
    use sqlx::postgres::PgConnectOptions;

    fn disposable_options() -> PgConnectOptions {
        let socket = std::env::var("THINGD_SHADOW_PG_SOCKET").expect("set socket directory");
        let user = std::env::var("THINGD_SHADOW_PG_USER").expect("set database user");
        let port = std::env::var("THINGD_SHADOW_PG_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let db_name = std::env::var("THINGD_SHADOW_PG_DATABASE").expect("set database name");
        PgConnectOptions::new()
            .socket(socket)
            .port(port)
            .username(&user)
            .database(&db_name)
    }

    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn postgres_generation_chunks_checkpoint_and_advances_cursor_transactionally() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("source");
        let checkpoint_path = temp.path().join("checkpoint");
        let restored_path = temp.path().join("restored");
        let source = Database::builder_with_backend(&source_path, StorageBackend::ThingDb)
            .open()
            .unwrap();
        source.enable_shadow_journal().unwrap();
        let objects = source
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        objects.insert(b"before", b"checkpoint").unwrap();
        source.acknowledge_shadow_journal(1).unwrap();
        let checkpoint_cursor = source.checkpoint_to(&checkpoint_path).unwrap().unwrap();
        assert_eq!(checkpoint_cursor, 1);
        drop(source);
        let content = vec![0xA5; super::CHECKPOINT_CHUNK_BYTES + 17];
        std::fs::write(checkpoint_path.join("large-checkpoint-file"), &content).unwrap();
        let instance_id = format!("test-{}", std::process::id());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_with(disposable_options())
                .await
                .unwrap();
            let store = PgShadowStore::from_pool(pool.clone(), &instance_id)
                .await
                .unwrap();
            let generation = store
                .stage_checkpoint(&checkpoint_path, PersistentBackend::ThingDb, checkpoint_cursor)
                .await
                .unwrap();
            let chunk_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM thingd_shadow_chunks WHERE instance_id = $1 AND generation_id = $2 AND path = 'large-checkpoint-file'",
            )
            .bind(&instance_id)
            .bind(&generation)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(chunk_count, 2);

            let entry = ShadowJournalEntry {
                sequence: checkpoint_cursor + 1,
                operations: vec![ShadowJournalOperation {
                    keyspace: "objects".to_string(),
                    key: b"collection\0id".to_vec(),
                    value: Some(b"value".to_vec()),
                }],
            };
            assert_eq!(
                store
                    .apply_journal(&generation, std::slice::from_ref(&entry))
                    .await
                    .unwrap(),
                checkpoint_cursor + 1
            );
            assert_eq!(
                store
                    .apply_journal(&generation, std::slice::from_ref(&entry))
                    .await
                    .unwrap(),
                checkpoint_cursor + 1
            );
            let conflicting_duplicate = ShadowJournalEntry {
                sequence: checkpoint_cursor + 1,
                operations: Vec::new(),
            };
            assert!(store
                .apply_journal(&generation, &[conflicting_duplicate])
                .await
                .is_err());
            let gap = ShadowJournalEntry {
                sequence: checkpoint_cursor + 3,
                operations: Vec::new(),
            };
            assert!(store.apply_journal(&generation, &[gap]).await.is_err());
            store
                .promote_generation(&generation, checkpoint_cursor + 1)
                .await
                .unwrap();
            let status = store.status().await.unwrap();
            assert_eq!(status.generation_id.as_deref(), Some(generation.as_str()));
            assert_eq!(status.cursor, checkpoint_cursor + 1);
            assert_eq!(status.status, "ready");
            let live_entry = ShadowJournalEntry {
                sequence: checkpoint_cursor + 2,
                operations: vec![ShadowJournalOperation {
                    keyspace: "objects".to_string(),
                    key: b"collection\0live".to_vec(),
                    value: Some(b"later".to_vec()),
                }],
            };
            assert_eq!(
                store
                    .apply_journal(&generation, std::slice::from_ref(&live_entry))
                    .await
                    .unwrap(),
                checkpoint_cursor + 2
            );
            assert_eq!(store.status().await.unwrap().cursor, checkpoint_cursor + 2);
            assert_eq!(
                store
                    .restore_active(&restored_path, PersistentBackend::ThingDb)
                    .await
                    .unwrap(),
                checkpoint_cursor + 2
            );
            assert_eq!(
                std::fs::read(restored_path.join("large-checkpoint-file")).unwrap(),
                content
            );
            let restored = Database::builder_with_backend(&restored_path, StorageBackend::ThingDb)
                .open()
                .unwrap();
            let restored_objects = restored
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            assert_eq!(
                restored_objects
                    .get(b"collection\0id")
                    .unwrap()
                    .unwrap()
                    .to_vec(),
                b"value"
            );
            assert_eq!(
                restored_objects
                    .get(b"collection\0live")
                    .unwrap()
                    .unwrap()
                    .to_vec(),
                b"later"
            );
            assert_eq!(
                restored
                    .read_shadow_journal(checkpoint_cursor + 2, 1, 1_000_000)
                    .unwrap()
                    .head,
                checkpoint_cursor + 2
            );
            drop(restored);

            for statement in [
                "DELETE FROM thingd_shadow_journal WHERE instance_id = $1",
                "DELETE FROM thingd_shadow_chunks WHERE instance_id = $1",
                "DELETE FROM thingd_shadow_files WHERE instance_id = $1",
                "DELETE FROM thingd_shadow_generations WHERE instance_id = $1",
                "DELETE FROM thingd_shadow_state WHERE instance_id = $1",
            ] {
                sqlx::query(statement)
                    .bind(&instance_id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            pool.close().await;
        });
        runtime.shutdown_background();
    }

    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn background_sync_catches_up_and_restores_current_state() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("source");
        let restored_path = temp.path().join("restored");
        let source = Database::builder_with_backend(&source_path, StorageBackend::ThingDb)
            .open()
            .unwrap();
        source.enable_shadow_journal().unwrap();
        let objects = source
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        objects.insert(b"existing", b"checkpoint-value").unwrap();
        let instance_id = format!(
            "worker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_with(disposable_options())
                .await
                .unwrap();
            let store = PgShadowStore::from_pool(pool, &instance_id).await.unwrap();
            assert_eq!(
                sync_once_with_store(&source, &source_path, PersistentBackend::ThingDb, &store,)
                    .await
                    .unwrap(),
                1
            );
            objects
                .insert(b"after-bootstrap", b"journal-value")
                .unwrap();
            assert_eq!(
                sync_once_with_store(&source, &source_path, PersistentBackend::ThingDb, &store,)
                    .await
                    .unwrap(),
                2
            );
            assert_eq!(
                store
                    .restore_active(&restored_path, PersistentBackend::ThingDb)
                    .await
                    .unwrap(),
                2
            );
        });
        let restored = Database::builder_with_backend(&restored_path, StorageBackend::ThingDb)
            .open()
            .unwrap();
        let objects = restored
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        assert_eq!(
            objects.get(b"existing").unwrap().unwrap().to_vec(),
            b"checkpoint-value"
        );
        assert_eq!(
            objects.get(b"after-bootstrap").unwrap().unwrap().to_vec(),
            b"journal-value"
        );
    }
}
