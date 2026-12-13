//! Backend-neutral durable keyspace adapter.

#![allow(
    clippy::cast_possible_truncation,
    clippy::doc_markdown,
    clippy::map_unwrap_or,
    clippy::missing_const_for_fn,
    clippy::needless_collect,
    clippy::needless_pass_by_value,
    clippy::redundant_pub_crate,
    clippy::unnecessary_wraps,
    irrefutable_let_patterns,
    unused_variables
)]

use std::fmt::{Display, Formatter};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(feature = "rocksdb-backend")]
use rocksdb::{
    ColumnFamilyDescriptor, DB, FlushOptions, IteratorMode, Options, WriteBatch, WriteOptions,
    checkpoint::Checkpoint,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StorageBackend {
    RocksDb,
    ThingDb,
}

#[derive(Debug)]
pub(crate) struct Error(String);

impl Display for Error {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[cfg(feature = "rocksdb-backend")]
impl From<rocksdb::Error> for Error {
    fn from(error: rocksdb::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<String> for Error {
    fn from(error: String) -> Self {
        Self(error)
    }
}

#[derive(Clone)]
pub(crate) struct Database {
    db: Arc<Backend>,
    path: PathBuf,
}

enum Backend {
    #[cfg(feature = "rocksdb-backend")]
    RocksDb(Arc<DB>),
    ThingDb(thingdb::Database),
}

pub(crate) struct DatabaseBuilder {
    path: PathBuf,
    max_journaling_size: u64,
    backend: StorageBackend,
}

#[derive(Clone, Copy)]
pub(crate) struct KeyspaceCreateOptions;

impl Default for KeyspaceCreateOptions {
    fn default() -> Self {
        Self
    }
}

impl KeyspaceCreateOptions {
    #[allow(non_upper_case_globals)]
    pub(crate) const default: Self = Self;
}

#[derive(Clone, Copy)]
pub(crate) enum PersistMode {
    SyncAll,
}

pub(crate) struct Keyspace {
    db: Arc<Backend>,
    #[cfg(feature = "rocksdb-backend")]
    name: String,
    thingdb: Option<thingdb::Keyspace>,
}

pub(crate) struct Batch {
    db: Arc<Backend>,
    writes: Vec<BatchWrite>,
    error: Option<Error>,
}

struct BatchWrite {
    #[cfg(feature = "rocksdb-backend")]
    keyspace: String,
    thingdb: Option<thingdb::Keyspace>,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

#[derive(Clone)]
pub(crate) struct Slice(Vec<u8>);

pub(crate) struct Guard {
    key: Vec<u8>,
    value: Vec<u8>,
    error: Option<Error>,
}

pub(crate) struct Iter {
    entries: std::vec::IntoIter<Guard>,
}

impl Database {
    pub(crate) fn in_memory_thingdb() -> Result<Self, Error> {
        Ok(Self {
            db: Arc::new(Backend::ThingDb(
                thingdb::Database::in_memory().map_err(|error| Error(error.to_string()))?,
            )),
            path: PathBuf::new(),
        })
    }

    pub(crate) fn is_in_memory(&self) -> bool {
        self.path.as_os_str().is_empty()
    }

    pub(crate) fn builder_with_backend(
        path: impl AsRef<Path>,
        backend: StorageBackend,
    ) -> DatabaseBuilder {
        DatabaseBuilder {
            path: path.as_ref().to_path_buf(),
            max_journaling_size: 32 * 1024 * 1024,
            backend,
        }
    }

    pub(crate) fn keyspace(
        &self,
        name: &str,
        _options: KeyspaceCreateOptions,
    ) -> Result<Keyspace, Error> {
        #[cfg(feature = "rocksdb-backend")]
        if let Backend::RocksDb(db) = self.db.as_ref()
            && db.cf_handle(name).is_none()
        {
            return Err(Error(format!("missing RocksDB column family: {name}")));
        }
        let thingdb = match self.db.as_ref() {
            Backend::ThingDb(db) => Some(
                db.keyspace(name, thingdb::KeyspaceCreateOptions::default)
                    .map_err(|error| Error(error.to_string()))?,
            ),
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(_) => None,
        };
        Ok(Keyspace {
            db: Arc::clone(&self.db),
            #[cfg(feature = "rocksdb-backend")]
            name: name.to_string(),
            thingdb,
        })
    }

    pub(crate) fn batch(&self) -> Batch {
        self.batch_with_capacity(0)
    }

    pub(crate) fn batch_with_capacity(&self, capacity: usize) -> Batch {
        Batch {
            db: Arc::clone(&self.db),
            writes: Vec::with_capacity(capacity),
            error: None,
        }
    }

    pub(crate) fn persist(&self, mode: PersistMode) -> Result<(), Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let _ = mode;
                db.flush_wal(true).map_err(Error::from)?;
                db.flush_opt(&FlushOptions::default()).map_err(Error::from)
            },
            Backend::ThingDb(db) => db
                .persist(thingdb::PersistMode::SyncAll)
                .map_err(|error| Error(error.to_string())),
        }
    }

    /// Create a consistent physical checkpoint of the open RocksDB database.
    /// Derived Thingd metadata is copied by `PersistentEngine` after this call.
    pub(crate) fn checkpoint_to(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => Checkpoint::new(db.as_ref())?
                .create_checkpoint(path)
                .map_err(Error::from),
            Backend::ThingDb(_) => Err(Error(
                "consistent physical checkpoints are not supported by the ThingDB backend"
                    .to_string(),
            )),
        }
    }

    pub(crate) fn journal_disk_space(&self) -> Result<u64, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(_) => Ok(directory_size(&self.path)),
            Backend::ThingDb(db) => db
                .journal_disk_space()
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn journal_count(&self) -> usize {
        if self.is_in_memory() {
            return 0;
        }
        if let Backend::ThingDb(_) = self.db.as_ref() {
            return 1;
        }
        #[cfg(feature = "rocksdb-backend")]
        {
            std::fs::read_dir(&self.path)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry.file_name().to_string_lossy().starts_with("LOG")
                        || entry.file_name().to_string_lossy().ends_with(".log")
                })
                .count()
        }
        #[cfg(not(feature = "rocksdb-backend"))]
        {
            0
        }
    }

    pub(crate) fn wal_diagnostics(&self) -> Result<Option<thingdb::WalDiagnostics>, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(_) => Ok(None),
            Backend::ThingDb(db) => db
                .wal_diagnostics()
                .map(Some)
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn ram_diagnostics(&self) -> Result<thingdb::RamDiagnostics, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(_) => Ok(thingdb::RamDiagnostics::default()),
            Backend::ThingDb(db) => db
                .ram_diagnostics()
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn record_ram_deserialization(&self, duration_ns: u64) {
        if let Backend::ThingDb(db) = self.db.as_ref() {
            db.record_ram_deserialization(duration_ns);
        }
    }

    pub(crate) fn record_ram_search(&self, duration_ns: u64) {
        if let Backend::ThingDb(db) = self.db.as_ref() {
            db.record_ram_search(duration_ns);
        }
    }

    pub(crate) fn record_ram_serialization(&self, duration_ns: u64) {
        if let Backend::ThingDb(db) = self.db.as_ref() {
            db.record_ram_serialization(duration_ns);
        }
    }

    pub(crate) fn record_ram_search_index(&self, duration_ns: u64) {
        if let Backend::ThingDb(db) = self.db.as_ref() {
            db.record_ram_search_index(duration_ns);
        }
    }
}

impl DatabaseBuilder {
    pub(crate) fn max_journaling_size(mut self, bytes: u64) -> Self {
        self.max_journaling_size = bytes;
        self
    }

    pub(crate) fn open(self) -> Result<Database, Error> {
        std::fs::create_dir_all(&self.path).map_err(|error| Error(error.to_string()))?;
        let backend = match self.backend {
            #[cfg(feature = "rocksdb-backend")]
            StorageBackend::RocksDb => {
                let mut options = Options::default();
                options.create_if_missing(true);
                options.create_missing_column_families(true);
                options.set_write_buffer_size(self.max_journaling_size as usize);
                #[cfg(feature = "benchmark")]
                if std::env::var("THINGD_BENCH_DURABILITY_PROFILE").as_deref() == Ok("common-fsync")
                {
                    options.set_use_fsync(true);
                }
                let names = [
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
                let descriptors = names
                    .iter()
                    .map(|name| ColumnFamilyDescriptor::new(*name, Options::default()))
                    .collect::<Vec<_>>();
                Backend::RocksDb(Arc::new(DB::open_cf_descriptors(
                    &options,
                    &self.path,
                    descriptors,
                )?))
            },
            #[cfg(not(feature = "rocksdb-backend"))]
            StorageBackend::RocksDb => {
                return Err(Error(
                    "RocksDB backend is unavailable; enable the `rocksdb-backend` feature"
                        .to_string(),
                ));
            },
            StorageBackend::ThingDb => {
                let builder = thingdb::Database::builder(&self.path)
                    .max_journaling_size(self.max_journaling_size);
                #[cfg(feature = "benchmark")]
                let builder = if std::env::var("THINGD_BENCH_DURABILITY_PROFILE").as_deref()
                    == Ok("common-fsync")
                {
                    builder.benchmark_common_fsync()
                } else {
                    builder
                };
                Backend::ThingDb(builder.open().map_err(|error| Error(error.to_string()))?)
            },
        };
        Ok(Database {
            db: Arc::new(backend),
            path: self.path,
        })
    }
}

impl Keyspace {
    pub(crate) fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Slice>, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                Ok(db.get_cf(cf, key.as_ref())?.map(Slice))
            },
            Backend::ThingDb(_) => Ok(self
                .thingdb
                .as_ref()
                .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?
                .get(key.as_ref())
                .map_err(|error| Error(error.to_string()))?
                .map(Slice)),
        }
    }

    pub(crate) fn get_shared(&self, key: impl AsRef<[u8]>) -> Result<Option<Arc<Vec<u8>>>, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                Ok(db.get_cf(cf, key.as_ref())?.map(Arc::new))
            },
            Backend::ThingDb(_) => Ok(self
                .thingdb
                .as_ref()
                .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?
                .get_shared(key.as_ref())
                .map_err(|error| Error(error.to_string()))?),
        }
    }

    pub(crate) fn get_many_shared(
        &self,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Arc<Vec<u8>>>>, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                keys.iter()
                    .map(|key| {
                        db.get_cf(cf, key)
                            .map(|value| value.map(Arc::new))
                            .map_err(Error::from)
                    })
                    .collect()
            },
            Backend::ThingDb(_) => self
                .thingdb
                .as_ref()
                .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?
                .get_many_shared(keys)
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn insert(
        &self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
    ) -> Result<(), Error> {
        let mut batch = Batch {
            db: Arc::clone(&self.db),
            writes: Vec::new(),
            error: None,
        };
        batch.insert(self, key, value);
        batch.commit()
    }

    pub(crate) fn remove(&self, key: impl AsRef<[u8]>) -> Result<(), Error> {
        let mut batch = Batch {
            db: Arc::clone(&self.db),
            writes: Vec::new(),
            error: None,
        };
        batch.remove(self, key);
        batch.commit()
    }

    pub(crate) fn iter(&self) -> Iter {
        self.collect(None)
    }

    pub(crate) fn prefix(&self, prefix: impl AsRef<[u8]>) -> Iter {
        self.collect(Some(prefix.as_ref().to_vec()))
    }

    pub(crate) fn prefix_page(
        &self,
        prefix: impl AsRef<[u8]>,
        offset: usize,
        limit: usize,
    ) -> Iter {
        let prefix = prefix.as_ref();
        if limit == 0 {
            return Iter {
                entries: Vec::new().into_iter(),
            };
        }
        let entries = match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => match db.cf_handle(&self.name) {
                Some(cf) => {
                    let iterator =
                        db.iterator_cf(cf, IteratorMode::From(prefix, rocksdb::Direction::Forward));
                    let mut skipped = 0usize;
                    let mut entries = Vec::with_capacity(limit.min(256));
                    for entry in iterator {
                        match entry {
                            Ok((key, _)) if !key.starts_with(prefix) => break,
                            Ok((_, _)) if skipped < offset => skipped += 1,
                            Ok((key, value)) => {
                                entries.push(Guard {
                                    key: key.to_vec(),
                                    value: value.to_vec(),
                                    error: None,
                                });
                                if entries.len() == limit {
                                    break;
                                }
                            },
                            Err(error) => {
                                entries.push(Guard {
                                    key: Vec::new(),
                                    value: Vec::new(),
                                    error: Some(Error::from(error)),
                                });
                                break;
                            },
                        }
                    }
                    entries
                },
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error(format!(
                        "missing RocksDB column family: {}",
                        self.name
                    ))),
                }],
            },
            Backend::ThingDb(_) => match self.thingdb.as_ref() {
                Some(keyspace) => keyspace
                    .prefix_page(prefix, offset, limit)
                    .into_result()
                    .map(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| Guard {
                                key: entry.key,
                                value: entry.value,
                                error: None,
                            })
                            .collect()
                    })
                    .unwrap_or_else(|error| {
                        vec![Guard {
                            key: Vec::new(),
                            value: Vec::new(),
                            error: Some(Error(error.to_string())),
                        }]
                    }),
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error("missing ThingDB keyspace handle".to_string())),
                }],
            },
        };
        Iter {
            entries: entries.into_iter(),
        }
    }

    pub(crate) fn prefix_page_after(
        &self,
        prefix: impl AsRef<[u8]>,
        after_key: Option<&[u8]>,
        limit: usize,
    ) -> Iter {
        let prefix = prefix.as_ref();
        if limit == 0 {
            return Iter {
                entries: Vec::new().into_iter(),
            };
        }
        let entries = match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => match db.cf_handle(&self.name) {
                Some(cf) => {
                    let start = after_key.unwrap_or(prefix);
                    let iterator =
                        db.iterator_cf(cf, IteratorMode::From(start, rocksdb::Direction::Forward));
                    let mut entries = Vec::with_capacity(limit.min(256));
                    for entry in iterator {
                        match entry {
                            Ok((key, _)) if !key.starts_with(prefix) => break,
                            Ok((key, _))
                                if after_key.is_some_and(|after| key.as_ref() == after) => {},
                            Ok((key, value)) => {
                                entries.push(Guard {
                                    key: key.to_vec(),
                                    value: value.to_vec(),
                                    error: None,
                                });
                                if entries.len() == limit {
                                    break;
                                }
                            },
                            Err(error) => {
                                entries.push(Guard {
                                    key: Vec::new(),
                                    value: Vec::new(),
                                    error: Some(Error::from(error)),
                                });
                                break;
                            },
                        }
                    }
                    entries
                },
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error(format!(
                        "missing RocksDB column family: {}",
                        self.name
                    ))),
                }],
            },
            Backend::ThingDb(_) => match self.thingdb.as_ref() {
                Some(keyspace) => keyspace
                    .prefix_page_after(prefix, after_key, limit)
                    .into_result()
                    .map(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| Guard {
                                key: entry.key,
                                value: entry.value,
                                error: None,
                            })
                            .collect()
                    })
                    .unwrap_or_else(|error| {
                        vec![Guard {
                            key: Vec::new(),
                            value: Vec::new(),
                            error: Some(Error(error.to_string())),
                        }]
                    }),
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error("ThingDB keyspace is unavailable".to_string())),
                }],
            },
        };
        Iter {
            entries: entries.into_iter(),
        }
    }

    pub(crate) fn count(&self) -> Result<usize, Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                let mut count = 0usize;
                for entry in db.iterator_cf(cf, IteratorMode::Start) {
                    entry.map_err(Error::from)?;
                    count = count
                        .checked_add(1)
                        .ok_or_else(|| Error("keyspace entry count overflow".to_string()))?;
                }
                Ok(count)
            },
            Backend::ThingDb(_) => self
                .thingdb
                .as_ref()
                .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?
                .count()
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn count_prefix(&self, prefix: impl AsRef<[u8]>) -> Result<usize, Error> {
        let prefix = prefix.as_ref();
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                let iterator =
                    db.iterator_cf(cf, IteratorMode::From(prefix, rocksdb::Direction::Forward));
                let mut count = 0usize;
                for entry in iterator {
                    match entry {
                        Ok((key, _)) if !key.starts_with(prefix) => break,
                        Ok(_) => {
                            count = count.checked_add(1).ok_or_else(|| {
                                Error("keyspace entry count overflow".to_string())
                            })?;
                        },
                        Err(error) => return Err(Error::from(error)),
                    }
                }
                Ok(count)
            },
            Backend::ThingDb(_) => self
                .thingdb
                .as_ref()
                .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?
                .count_prefix(prefix)
                .map_err(|error| Error(error.to_string())),
        }
    }

    pub(crate) fn first_prefix_after(
        &self,
        prefix: impl AsRef<[u8]>,
        after: Option<&[u8]>,
    ) -> Result<Option<Guard>, Error> {
        let prefix = prefix.as_ref();
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                let start = after.unwrap_or(prefix);
                let iterator =
                    db.iterator_cf(cf, IteratorMode::From(start, rocksdb::Direction::Forward));
                for entry in iterator {
                    match entry {
                        Ok((key, value))
                            if key.starts_with(prefix) && after != Some(key.as_ref()) =>
                        {
                            return Ok(Some(Guard {
                                key: key.to_vec(),
                                value: value.to_vec(),
                                error: None,
                            }));
                        },
                        Ok((key, _)) if !key.starts_with(prefix) => return Ok(None),
                        Ok(_) => {},
                        Err(error) => return Err(Error::from(error)),
                    }
                }
                Ok(None)
            },
            Backend::ThingDb(_) => {
                let keyspace = self
                    .thingdb
                    .as_ref()
                    .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?;
                let entry = keyspace
                    .first_prefix_after(prefix, after)
                    .map_err(|error| Error(error.to_string()))?
                    .map(|entry| Guard {
                        key: entry.key,
                        value: entry.value,
                        error: None,
                    });
                Ok(entry)
            },
        }
    }

    pub(crate) fn range<K, R>(&self, range: R) -> Iter
    where
        K: AsRef<[u8]>,
        R: RangeBounds<K>,
    {
        let start = match range.start_bound() {
            Bound::Included(value) => (value.as_ref().to_vec(), true),
            Bound::Excluded(value) => (value.as_ref().to_vec(), false),
            Bound::Unbounded => (Vec::new(), true),
        };
        let end = match range.end_bound() {
            Bound::Included(value) => Some((value.as_ref().to_vec(), true)),
            Bound::Excluded(value) => Some((value.as_ref().to_vec(), false)),
            Bound::Unbounded => None,
        };
        if let Backend::ThingDb(_) = self.db.as_ref()
            && let Some(keyspace) = self.thingdb.as_ref()
        {
            let entries: Vec<_> = keyspace
                .range_bounds(
                    Some((start.0.as_slice(), start.1)),
                    end.as_ref()
                        .map(|(value, inclusive)| (value.as_slice(), *inclusive)),
                )
                .map(|entry| Guard {
                    key: entry.key,
                    value: entry.value,
                    error: None,
                })
                .collect();
            return Iter {
                entries: entries.into_iter(),
            };
        }
        let entries: Vec<_> = self
            .collect(None)
            .filter(|entry| {
                if entry.error.is_some() {
                    return false;
                }
                let after_start = if start.1 {
                    entry.key.as_slice() >= start.0.as_slice()
                } else {
                    entry.key.as_slice() > start.0.as_slice()
                };
                let before_end = end.as_ref().is_none_or(|(value, inclusive)| {
                    if *inclusive {
                        entry.key.as_slice() <= value.as_slice()
                    } else {
                        entry.key.as_slice() < value.as_slice()
                    }
                });
                after_start && before_end
            })
            .collect();
        Iter {
            entries: entries.into_iter(),
        }
    }

    fn collect(&self, prefix: Option<Vec<u8>>) -> Iter {
        let entries = match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => match db.cf_handle(&self.name) {
                Some(cf) => {
                    let mode = match prefix.as_deref() {
                        Some(p) => rocksdb::IteratorMode::From(p, rocksdb::Direction::Forward),
                        None => rocksdb::IteratorMode::Start,
                    };
                    let mut entries = Vec::new();
                    for entry in db.iterator_cf(cf, mode) {
                        match entry {
                            Ok((key, _))
                                if prefix.as_deref().is_some_and(|p| !key.starts_with(p)) =>
                            {
                                break;
                            },
                            Ok((key, value)) => entries.push(Guard {
                                key: key.to_vec(),
                                value: value.to_vec(),
                                error: None,
                            }),
                            Err(error) => {
                                entries.push(Guard {
                                    key: Vec::new(),
                                    value: Vec::new(),
                                    error: Some(Error::from(error)),
                                });
                                break;
                            },
                        }
                    }
                    entries
                },
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error(format!(
                        "missing RocksDB column family: {}",
                        self.name
                    ))),
                }],
            },
            Backend::ThingDb(_) => match self.thingdb.as_ref() {
                Some(keyspace) => {
                    let iterator = match prefix {
                        Some(prefix) => keyspace.prefix(prefix),
                        None => keyspace.iter(),
                    };
                    iterator
                        .map(|entry| Guard {
                            key: entry.key,
                            value: entry.value,
                            error: None,
                        })
                        .collect()
                },
                None => vec![Guard {
                    key: Vec::new(),
                    value: Vec::new(),
                    error: Some(Error("missing ThingDB keyspace handle".to_string())),
                }],
            },
        };
        Iter {
            entries: entries.into_iter(),
        }
    }

    pub(crate) fn major_compact(&self) -> Result<(), Error> {
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db.cf_handle(&self.name).ok_or_else(|| {
                    Error(format!("missing RocksDB column family: {}", self.name))
                })?;
                db.compact_range_cf(cf, None::<&[u8]>, None::<&[u8]>);
                db.flush().map_err(Error::from)
            },
            Backend::ThingDb(db) => db.compact().map_err(|error| Error(error.to_string())),
        }
    }
}

impl Batch {
    pub(crate) fn insert(
        &mut self,
        keyspace: &Keyspace,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
    ) {
        self.writes.push(BatchWrite {
            #[cfg(feature = "rocksdb-backend")]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key: key.as_ref().to_vec(),
            value: Some(value.as_ref().to_vec()),
        });
    }

    pub(crate) fn insert_owned(&mut self, keyspace: &Keyspace, key: Vec<u8>, value: Vec<u8>) {
        self.writes.push(BatchWrite {
            #[cfg(feature = "rocksdb-backend")]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key,
            value: Some(value),
        });
    }

    pub(crate) fn remove(&mut self, keyspace: &Keyspace, key: impl AsRef<[u8]>) {
        self.writes.push(BatchWrite {
            #[cfg(feature = "rocksdb-backend")]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key: key.as_ref().to_vec(),
            value: None,
        });
    }

    pub(crate) fn remove_owned(&mut self, keyspace: &Keyspace, key: Vec<u8>) {
        self.writes.push(BatchWrite {
            #[cfg(feature = "rocksdb-backend")]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key,
            value: None,
        });
    }

    pub(crate) fn commit(self) -> Result<(), Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let mut writes = WriteBatch::default();
                for operation in self.writes {
                    let cf = db.cf_handle(&operation.keyspace).ok_or_else(|| {
                        Error(format!(
                            "missing RocksDB column family: {}",
                            operation.keyspace
                        ))
                    })?;
                    if let Some(value) = operation.value {
                        writes.put_cf(cf, &operation.key, value);
                    } else {
                        writes.delete_cf(cf, &operation.key);
                    }
                }
                let mut options = WriteOptions::default();
                options.set_sync(true);
                db.write_opt(writes, &options).map_err(Error::from)
            },
            Backend::ThingDb(db) => {
                let mut writes = db.batch_with_capacity(self.writes.len());
                for operation in self.writes {
                    let keyspace = operation
                        .thingdb
                        .ok_or_else(|| Error("missing ThingDB keyspace handle".to_string()))?;
                    writes = match operation.value {
                        Some(value) => writes.put_owned(&keyspace, operation.key, value),
                        None => writes.delete_owned(&keyspace, operation.key),
                    };
                }
                writes.commit().map_err(|error| Error(error.to_string()))
            },
        }
    }
}

impl Slice {
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        self.0.clone()
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl Guard {
    pub(crate) fn into_inner(self) -> Result<(Slice, Slice), Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok((Slice(self.key), Slice(self.value)))
    }
}

impl Iterator for Iter {
    type Item = Guard;

    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next()
    }
}

#[cfg(feature = "rocksdb-backend")]
fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            entry
                .metadata()
                .map(|metadata| {
                    if metadata.is_dir() {
                        directory_size(&path)
                    } else if path.extension().is_some_and(|extension| extension == "log")
                        || path.file_name().is_some_and(|name| {
                            name == "LOG" || name.to_string_lossy().starts_with("LOG.old")
                        })
                    {
                        metadata.len()
                    } else {
                        0
                    }
                })
                .unwrap_or(0)
        })
        .sum()
}

#[cfg(all(test, not(feature = "rocksdb-backend")))]
mod tests {
    use super::{Database, StorageBackend};

    #[test]
    fn selecting_rocksdb_without_its_feature_returns_an_actionable_error() {
        let directory = tempfile::tempdir().unwrap();
        let result =
            Database::builder_with_backend(directory.path(), StorageBackend::RocksDb).open();
        let error = match result {
            Ok(_) => panic!("RocksDB unexpectedly opened without its feature"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("RocksDB backend is unavailable"));
        assert!(error.to_string().contains("rocksdb-backend"));
    }
}
