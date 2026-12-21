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
#[cfg(feature = "shadow-journal")]
use std::sync::Mutex;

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
    #[cfg(feature = "shadow-journal")]
    shadow: Arc<Mutex<Option<ShadowJournalState>>>,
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
    #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
    name: String,
    thingdb: Option<thingdb::Keyspace>,
    #[cfg(feature = "shadow-journal")]
    shadow: Arc<Mutex<Option<ShadowJournalState>>>,
}

pub(crate) struct Batch {
    db: Arc<Backend>,
    writes: Vec<BatchWrite>,
    error: Option<Error>,
    #[cfg(feature = "shadow-journal")]
    shadow: Arc<Mutex<Option<ShadowJournalState>>>,
}

struct BatchWrite {
    #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
    keyspace: String,
    thingdb: Option<thingdb::Keyspace>,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

const SHADOW_JOURNAL_KEYSPACE: &str = "default";
const SHADOW_ENABLED_KEY: &[u8] = b"__thingd:shadow:enabled";
#[cfg(feature = "shadow-journal")]
const SHADOW_JOURNAL_PREFIX: &[u8] = b"__thingd:shadow:";
#[cfg(feature = "shadow-journal")]
const SHADOW_SEQUENCE_KEY: &[u8] = b"__thingd:shadow:sequence";
#[cfg(feature = "shadow-journal")]
const SHADOW_BACKLOG_BYTES_KEY: &[u8] = b"__thingd:shadow:backlog-bytes";
#[cfg(feature = "shadow-journal")]
const SHADOW_REBUILD_REQUIRED_KEY: &[u8] = b"__thingd:shadow:rebuild-required";
#[cfg(feature = "shadow-journal")]
const SHADOW_GENERATION_REQUIRED_KEY: &[u8] = b"__thingd:shadow:generation-required";
#[cfg(feature = "shadow-journal")]
const SHADOW_ACK_KEY: &[u8] = b"__thingd:shadow:acknowledged";
#[cfg(feature = "shadow-journal")]
const SHADOW_ENTRY_PREFIX: &[u8] = b"__thingd:shadow:entry:";
#[cfg(feature = "shadow-journal")]
const DEFAULT_SHADOW_BACKLOG_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(feature = "shadow-journal")]
struct ShadowJournalState {
    sequence: u64,
    acknowledged: u64,
    backlog_bytes: u64,
    max_backlog_bytes: u64,
    rebuild_required: bool,
    generation_required: bool,
    thingdb: Option<thingdb::Keyspace>,
    faulted: bool,
}

#[cfg(feature = "shadow-journal")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ShadowJournalEntry {
    pub(crate) sequence: u64,
    pub(crate) operations: Vec<ShadowJournalOperation>,
}

#[cfg(feature = "shadow-journal")]
impl ShadowJournalEntry {
    fn encoded_len(&self) -> Result<u64, Error> {
        let mut length = 16u64;
        for operation in &self.operations {
            let keyspace_len = u16::try_from(operation.keyspace.len())
                .map_err(|_| Error("shadow keyspace name is too long".to_string()))?;
            let key_len = u32::try_from(operation.key.len())
                .map_err(|_| Error("shadow key is too long".to_string()))?;
            length = length
                .checked_add(2 + u64::from(keyspace_len) + 4 + u64::from(key_len) + 1)
                .ok_or_else(|| Error("shadow journal size overflow".to_string()))?;
            if let Some(value) = operation.value.as_ref() {
                let value_len = u64::try_from(value.len())
                    .map_err(|_| Error("shadow value is too long".to_string()))?;
                length = length
                    .checked_add(8)
                    .and_then(|length| length.checked_add(value_len))
                    .ok_or_else(|| Error("shadow journal size overflow".to_string()))?;
            }
        }
        Ok(length)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, Error> {
        let count = u32::try_from(self.operations.len())
            .map_err(|_| Error("too many shadow operations in one batch".to_string()))?;
        let mut output = Vec::new();
        output.extend_from_slice(b"TDJ1");
        output.extend_from_slice(&self.sequence.to_be_bytes());
        output.extend_from_slice(&count.to_be_bytes());
        for operation in &self.operations {
            let keyspace = operation.keyspace.as_bytes();
            let keyspace_len = u16::try_from(keyspace.len())
                .map_err(|_| Error("shadow keyspace name is too long".to_string()))?;
            let key_len = u32::try_from(operation.key.len())
                .map_err(|_| Error("shadow key is too long".to_string()))?;
            output.extend_from_slice(&keyspace_len.to_be_bytes());
            output.extend_from_slice(keyspace);
            output.extend_from_slice(&key_len.to_be_bytes());
            output.extend_from_slice(&operation.key);
            match operation.value.as_deref() {
                Some(value) => {
                    let value_len = u64::try_from(value.len())
                        .map_err(|_| Error("shadow value is too long".to_string()))?;
                    output.push(1);
                    output.extend_from_slice(&value_len.to_be_bytes());
                    output.extend_from_slice(value);
                },
                None => output.push(0),
            }
        }
        Ok(output)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, Error> {
        struct Reader<'a> {
            bytes: &'a [u8],
            offset: usize,
        }

        impl Reader<'_> {
            fn take(&mut self, length: usize) -> Result<&[u8], Error> {
                let end = self
                    .offset
                    .checked_add(length)
                    .ok_or_else(|| Error("invalid shadow journal length".to_string()))?;
                let value = self
                    .bytes
                    .get(self.offset..end)
                    .ok_or_else(|| Error("truncated shadow journal entry".to_string()))?;
                self.offset = end;
                Ok(value)
            }

            fn integer<const N: usize>(&mut self) -> Result<[u8; N], Error> {
                self.take(N)?
                    .try_into()
                    .map_err(|_| Error("invalid shadow journal integer".to_string()))
            }
        }

        let mut reader = Reader { bytes, offset: 0 };
        if reader.take(4)? != b"TDJ1" {
            return Err(Error("unsupported shadow journal format".to_string()));
        }
        let sequence = u64::from_be_bytes(reader.integer()?);
        let count = u32::from_be_bytes(reader.integer()?);
        let count = usize::try_from(count)
            .map_err(|_| Error("shadow operation count is too large".to_string()))?;
        if count > 1_000_000 || count > (bytes.len().saturating_sub(reader.offset) / 7) {
            return Err(Error("invalid shadow operation count".to_string()));
        }
        let mut operations = Vec::with_capacity(count);
        for _ in 0..count {
            let name_len = usize::from(u16::from_be_bytes(reader.integer()?));
            let keyspace = std::str::from_utf8(reader.take(name_len)?)
                .map_err(|error| Error(format!("invalid shadow keyspace name: {error}")))?
                .to_string();
            let key_len = usize::try_from(u32::from_be_bytes(reader.integer()?))
                .map_err(|_| Error("shadow key is too long".to_string()))?;
            let key = reader.take(key_len)?.to_vec();
            let value = match reader.take(1)?[0] {
                0 => None,
                1 => {
                    let value_len = usize::try_from(u64::from_be_bytes(reader.integer()?))
                        .map_err(|_| Error("shadow value is too long".to_string()))?;
                    Some(reader.take(value_len)?.to_vec())
                },
                _ => return Err(Error("invalid shadow operation tag".to_string())),
            };
            operations.push(ShadowJournalOperation {
                keyspace,
                key,
                value,
            });
        }
        if reader.offset != bytes.len() {
            return Err(Error("trailing bytes in shadow journal entry".to_string()));
        }
        Ok(Self {
            sequence,
            operations,
        })
    }
}

#[cfg(feature = "shadow-journal")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ShadowJournalOperation {
    pub(crate) keyspace: String,
    pub(crate) key: Vec<u8>,
    pub(crate) value: Option<Vec<u8>>,
}

#[cfg(feature = "shadow-journal")]
#[allow(dead_code)]
pub(crate) struct ShadowJournalPage {
    pub(crate) head: u64,
    pub(crate) entries: Vec<ShadowJournalEntry>,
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
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::new(Mutex::new(None)),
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
            #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
            name: name.to_string(),
            thingdb,
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::clone(&self.shadow),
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
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::clone(&self.shadow),
        }
    }

    /// Start recording subsequent storage batches in the same atomic commit.
    /// Bootstrap and provider delivery are not implemented by this primitive.
    #[cfg(feature = "shadow-journal")]
    #[allow(dead_code)]
    #[allow(clippy::significant_drop_tightening)]
    pub(crate) fn enable_shadow_journal(&self) -> Result<(), Error> {
        self.enable_shadow_journal_with_limit(DEFAULT_SHADOW_BACKLOG_LIMIT_BYTES)
    }

    #[cfg(feature = "shadow-journal")]
    #[allow(clippy::significant_drop_tightening)]
    pub(crate) fn enable_shadow_journal_with_limit(
        &self,
        max_backlog_bytes: u64,
    ) -> Result<(), Error> {
        if self.is_in_memory() {
            return Err(Error(
                "shadow journaling requires durable storage".to_string(),
            ));
        }
        let max_backlog_bytes = max_backlog_bytes.max(1);
        let mut state = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        if let Some(existing) = state.as_mut() {
            if existing.faulted {
                return Err(Error(
                    "shadow journal requires recovery after a failed commit".to_string(),
                ));
            }
            existing.max_backlog_bytes = max_backlog_bytes;
            return Ok(());
        }
        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        // Persist activation under the same lock that serializes source
        // commits. Reopen can resume capture before the next mutation.
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db
                    .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                    .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                let mut writes = WriteBatch::default();
                writes.put_cf(cf, SHADOW_ENABLED_KEY, b"1");
                let mut options = WriteOptions::default();
                options.set_sync(true);
                db.write_opt(writes, &options).map_err(Error::from)?;
            },
            Backend::ThingDb(db) => {
                let thingdb = journal
                    .thingdb
                    .as_ref()
                    .ok_or_else(|| Error("missing ThingDB shadow keyspace".to_string()))?;
                db.batch_with_capacity(1)
                    .put_owned(thingdb, SHADOW_ENABLED_KEY.to_vec(), b"1".to_vec())
                    .commit()
                    .map_err(|error| Error(error.to_string()))?;
            },
        }
        let sequence = match journal.get(SHADOW_SEQUENCE_KEY)? {
            Some(value) => {
                let bytes: [u8; 8] = value
                    .to_vec()
                    .try_into()
                    .map_err(|_| Error("invalid shadow sequence".to_string()))?;
                u64::from_be_bytes(bytes)
            },
            None => 0,
        };
        let acknowledged = match journal.get(SHADOW_ACK_KEY)? {
            Some(value) => {
                let bytes: [u8; 8] = value
                    .to_vec()
                    .try_into()
                    .map_err(|_| Error("invalid shadow acknowledgement".to_string()))?;
                u64::from_be_bytes(bytes)
            },
            None => 0,
        };
        if acknowledged > sequence {
            return Err(Error(
                "shadow acknowledgement is ahead of the journal".to_string(),
            ));
        }
        let backlog_bytes = match journal.get(SHADOW_BACKLOG_BYTES_KEY)? {
            Some(value) => {
                let bytes: [u8; 8] = value
                    .to_vec()
                    .try_into()
                    .map_err(|_| Error("invalid shadow backlog size".to_string()))?;
                u64::from_be_bytes(bytes)
            },
            None => 0,
        };
        let rebuild_required = journal.get(SHADOW_REBUILD_REQUIRED_KEY)?.is_some();
        let generation_required = journal.get(SHADOW_GENERATION_REQUIRED_KEY)?.is_some();
        *state = Some(ShadowJournalState {
            sequence,
            acknowledged,
            backlog_bytes,
            max_backlog_bytes,
            rebuild_required,
            generation_required,
            thingdb: journal.thingdb,
            faulted: false,
        });
        Ok(())
    }

    /// Read an immutable, bounded page from the current journal head. This is
    /// internal groundwork; retention, bootstrap, and provider delivery are
    /// required before the journal can be used as a recovery contract.
    #[cfg(feature = "shadow-journal")]
    #[allow(dead_code)]
    pub(crate) fn read_shadow_journal(
        &self,
        after: u64,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<ShadowJournalPage, Error> {
        if max_entries == 0 || max_entries > 1_024 || max_bytes == 0 {
            return Err(Error("invalid shadow journal page bounds".to_string()));
        }
        let guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        let (head, acknowledged) = {
            let state = guard
                .as_ref()
                .ok_or_else(|| Error("shadow journal is not enabled".to_string()))?;
            if state.faulted {
                return Err(Error("shadow journal requires recovery".to_string()));
            }
            if state.rebuild_required {
                return Err(Error(
                    "shadow journal requires a fresh snapshot".to_string(),
                ));
            }
            (state.sequence, state.acknowledged)
        };
        if after < acknowledged {
            return Err(Error(
                "shadow cursor is older than the acknowledged position".to_string(),
            ));
        }
        if after > head {
            return Err(Error("shadow cursor is ahead of the journal".to_string()));
        }
        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        let mut entries = Vec::new();
        let mut consumed = 0usize;
        let mut previous = after;
        let mut key = SHADOW_ENTRY_PREFIX.to_vec();
        key.extend_from_slice(&after.to_be_bytes());
        while previous < head && entries.len() < max_entries {
            let guard = journal
                .first_prefix_after(SHADOW_ENTRY_PREFIX, Some(&key))?
                .ok_or_else(|| Error("shadow journal has a missing entry".to_string()))?;
            let (next_key, value) = guard.into_inner()?;
            let next_key = next_key.into_vec();
            let value = value.into_vec();
            let next_size = consumed
                .checked_add(value.len())
                .ok_or_else(|| Error("shadow journal page size overflow".to_string()))?;
            if next_size > max_bytes {
                if entries.is_empty() {
                    return Err(Error(
                        "shadow journal entry exceeds page byte limit".to_string(),
                    ));
                }
                break;
            }
            let entry = ShadowJournalEntry::decode(&value)?;
            let expected = previous
                .checked_add(1)
                .ok_or_else(|| Error("shadow sequence exhausted".to_string()))?;
            let mut expected_key = SHADOW_ENTRY_PREFIX.to_vec();
            expected_key.extend_from_slice(&expected.to_be_bytes());
            if entry.sequence != expected || next_key != expected_key {
                return Err(Error(
                    "shadow journal has a sequence gap or mismatch".to_string(),
                ));
            }
            previous = entry.sequence;
            key = next_key;
            consumed = next_size;
            entries.push(entry);
        }
        drop(guard);
        Ok(ShadowJournalPage { head, entries })
    }

    /// Advance the durable delivery cursor and remove acknowledged journal
    /// entries in the same storage transaction. The bounded range prevents a
    /// single acknowledgement from monopolizing the store lock.
    #[cfg(feature = "shadow-journal")]
    #[allow(dead_code)]
    #[allow(clippy::significant_drop_tightening)]
    pub(crate) fn acknowledge_shadow_journal(&self, through: u64) -> Result<(), Error> {
        let mut state = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        let current = state
            .as_ref()
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))?;
        if current.faulted {
            return Err(Error("shadow journal requires recovery".to_string()));
        }
        if current.rebuild_required {
            return Err(Error(
                "shadow journal requires a fresh snapshot".to_string(),
            ));
        }
        if through <= current.acknowledged {
            return Ok(());
        }
        if through > current.sequence || through.saturating_sub(current.acknowledged) > 1_024 {
            return Err(Error("invalid shadow acknowledgement range".to_string()));
        }

        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        let mut entries = Vec::with_capacity((through - current.acknowledged) as usize);
        let mut acknowledged_bytes = 0u64;
        for sequence in (current.acknowledged + 1)..=through {
            let mut key = SHADOW_ENTRY_PREFIX.to_vec();
            key.extend_from_slice(&sequence.to_be_bytes());
            let value = journal
                .get(&key)?
                .ok_or_else(|| Error("cannot acknowledge a missing shadow entry".to_string()))?;
            let entry = ShadowJournalEntry::decode(&value.to_vec())?;
            if entry.sequence != sequence {
                return Err(Error("shadow journal sequence mismatch".to_string()));
            }
            acknowledged_bytes = acknowledged_bytes
                .checked_add(value.to_vec().len() as u64)
                .ok_or_else(|| Error("shadow backlog size overflow".to_string()))?;
            entries.push(key);
        }
        let new_backlog_bytes = current
            .backlog_bytes
            .checked_sub(acknowledged_bytes)
            .ok_or_else(|| Error("shadow backlog size mismatch".to_string()))?;

        let result = match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db
                    .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                    .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                let mut writes = WriteBatch::default();
                for key in &entries {
                    writes.delete_cf(cf, key);
                }
                writes.put_cf(cf, SHADOW_ACK_KEY, through.to_be_bytes());
                writes.put_cf(
                    cf,
                    SHADOW_BACKLOG_BYTES_KEY,
                    new_backlog_bytes.to_be_bytes(),
                );
                let mut options = WriteOptions::default();
                options.set_sync(true);
                db.write_opt(writes, &options).map_err(Error::from)
            },
            Backend::ThingDb(db) => {
                let thingdb = journal
                    .thingdb
                    .as_ref()
                    .ok_or_else(|| Error("missing ThingDB shadow journal keyspace".to_string()))?;
                let mut writes = db.batch_with_capacity(entries.len() + 2);
                for key in entries {
                    writes = writes.delete_owned(thingdb, key);
                }
                writes
                    .put_owned(
                        thingdb,
                        SHADOW_ACK_KEY.to_vec(),
                        through.to_be_bytes().to_vec(),
                    )
                    .put_owned(
                        thingdb,
                        SHADOW_BACKLOG_BYTES_KEY.to_vec(),
                        new_backlog_bytes.to_be_bytes().to_vec(),
                    )
                    .commit()
                    .map_err(|error| Error(error.to_string()))
            },
        };
        if result.is_ok() {
            if let Some(state) = state.as_mut() {
                state.acknowledged = through;
                state.backlog_bytes = new_backlog_bytes;
            }
        } else if let Some(state) = state.as_mut() {
            // A failed commit has an unknown outcome until the database is
            // reopened and its durable acknowledgement is reloaded.
            state.faulted = true;
        }
        result
    }

    #[cfg(feature = "shadow-journal")]
    pub(crate) fn shadow_journal_acknowledged(&self) -> Result<u64, Error> {
        let guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        guard
            .as_ref()
            .map(|state| state.acknowledged)
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))
    }

    #[cfg(feature = "shadow-journal")]
    pub(crate) fn shadow_journal_sequence(&self) -> Result<u64, Error> {
        let guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        guard
            .as_ref()
            .map(|state| state.sequence)
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))
    }

    #[cfg(feature = "shadow-journal")]
    pub(crate) fn shadow_generation_required(&self) -> Result<bool, Error> {
        let guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        guard
            .as_ref()
            .map(|state| state.generation_required)
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))
    }

    #[cfg(feature = "shadow-journal")]
    #[allow(clippy::significant_drop_tightening)]
    pub(crate) fn clear_shadow_generation_required(&self) -> Result<(), Error> {
        let mut guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        let state = guard
            .as_mut()
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))?;
        if state.rebuild_required || state.faulted {
            return Err(Error("shadow journal is not ready".to_string()));
        }
        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db
                    .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                    .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                let mut writes = WriteBatch::default();
                writes.delete_cf(cf, SHADOW_GENERATION_REQUIRED_KEY);
                let mut options = WriteOptions::default();
                options.set_sync(true);
                if let Err(error) = db.write_opt(writes, &options) {
                    state.faulted = true;
                    return Err(Error::from(error));
                }
            },
            Backend::ThingDb(db) => {
                let thingdb = journal
                    .thingdb
                    .as_ref()
                    .ok_or_else(|| Error("missing ThingDB shadow keyspace".to_string()))?;
                db.batch_with_capacity(1)
                    .delete_owned(thingdb, SHADOW_GENERATION_REQUIRED_KEY.to_vec())
                    .commit()
                    .map_err(|error| Error(error.to_string()))?;
            },
        }
        state.generation_required = false;
        Ok(())
    }

    #[cfg(all(test, feature = "shadow-journal"))]
    fn set_shadow_backlog_limit_for_test(&self, bytes: u64) -> Result<(), Error> {
        let mut guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        let state = guard
            .as_mut()
            .ok_or_else(|| Error("shadow journal is not enabled".to_string()))?;
        state.max_backlog_bytes = bytes;
        drop(guard);
        Ok(())
    }

    #[cfg(all(test, feature = "shadow-journal"))]
    pub(crate) fn shadow_entries_for_test(
        &self,
        after: u64,
    ) -> Result<Vec<ShadowJournalEntry>, Error> {
        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        let mut entries = Vec::new();
        for item in journal.prefix(b"__thingd:shadow:entry:") {
            let (_, value) = item.into_inner()?;
            let entry = ShadowJournalEntry::decode(&value.to_vec())?;
            if entry.sequence > after {
                entries.push(entry);
            }
        }
        Ok(entries)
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

    #[cfg(feature = "shadow-journal")]
    fn reset_shadow_journal_for_checkpoint(
        &self,
        state: &mut ShadowJournalState,
    ) -> Result<(), Error> {
        let journal = self.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        let keys = journal
            .prefix(SHADOW_ENTRY_PREFIX)
            .map(|entry| entry.into_inner().map(|(key, _)| key.into_vec()))
            .collect::<Result<Vec<_>, _>>()?;
        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                let cf = db
                    .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                    .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                let mut writes = WriteBatch::default();
                for key in keys {
                    writes.delete_cf(cf, key);
                }
                writes.put_cf(cf, SHADOW_ACK_KEY, state.sequence.to_be_bytes());
                writes.put_cf(cf, SHADOW_BACKLOG_BYTES_KEY, 0_u64.to_be_bytes());
                writes.delete_cf(cf, SHADOW_REBUILD_REQUIRED_KEY);
                writes.put_cf(cf, SHADOW_GENERATION_REQUIRED_KEY, b"1");
                let mut options = WriteOptions::default();
                options.set_sync(true);
                if let Err(error) = db.write_opt(writes, &options) {
                    state.faulted = true;
                    return Err(Error::from(error));
                }
            },
            Backend::ThingDb(db) => {
                let thingdb = journal
                    .thingdb
                    .as_ref()
                    .ok_or_else(|| Error("missing ThingDB shadow journal keyspace".to_string()))?;
                let mut writes = db.batch_with_capacity(keys.len() + 4);
                for key in keys {
                    writes = writes.delete_owned(thingdb, key);
                }
                writes
                    .put_owned(
                        thingdb,
                        SHADOW_ACK_KEY.to_vec(),
                        state.sequence.to_be_bytes().to_vec(),
                    )
                    .put_owned(
                        thingdb,
                        SHADOW_BACKLOG_BYTES_KEY.to_vec(),
                        0_u64.to_be_bytes().to_vec(),
                    )
                    .delete_owned(thingdb, SHADOW_REBUILD_REQUIRED_KEY.to_vec())
                    .put_owned(
                        thingdb,
                        SHADOW_GENERATION_REQUIRED_KEY.to_vec(),
                        b"1".to_vec(),
                    )
                    .commit()
                    .map_err(|error| {
                        state.faulted = true;
                        Error(error.to_string())
                    })?;
            },
        }
        state.acknowledged = state.sequence;
        state.backlog_bytes = 0;
        state.rebuild_required = false;
        state.generation_required = true;
        Ok(())
    }

    /// Create a consistent physical checkpoint of the open storage database.
    /// Derived Thingd metadata is copied by `PersistentEngine` after this call.
    pub(crate) fn checkpoint_to(&self, path: impl AsRef<Path>) -> Result<Option<u64>, Error> {
        #[cfg(feature = "shadow-journal")]
        let mut capture_guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        #[cfg(feature = "shadow-journal")]
        {
            if capture_guard.as_ref().is_some_and(|state| state.faulted) {
                return Err(Error("shadow journal requires recovery".to_string()));
            }
        }

        match self.db.as_ref() {
            #[cfg(feature = "rocksdb-backend")]
            Backend::RocksDb(db) => {
                Checkpoint::new(db.as_ref())?
                    .create_checkpoint(path)
                    .map_err(Error::from)?;
            },
            Backend::ThingDb(db) => {
                #[cfg(feature = "shadow-journal")]
                {
                    let _ = &capture_guard;
                    db.persist(thingdb::PersistMode::SyncAll)
                        .map_err(|error| Error(error.to_string()))?;
                    copy_checkpoint_directory(&self.path, path.as_ref())?;
                }
                #[cfg(not(feature = "shadow-journal"))]
                {
                    let _ = (db, path);
                    return Err(Error(
                        "ThingDB checkpoints require the atomic shadow capture feature".to_string(),
                    ));
                }
            },
        }

        #[cfg(feature = "shadow-journal")]
        if capture_guard
            .as_ref()
            .is_some_and(|state| state.rebuild_required)
        {
            let state = capture_guard
                .as_mut()
                .ok_or_else(|| Error("shadow journal is not enabled".to_string()))?;
            self.reset_shadow_journal_for_checkpoint(state)?;
        }

        #[cfg(feature = "shadow-journal")]
        return Ok(capture_guard.as_ref().map(|state| state.sequence));
        #[cfg(not(feature = "shadow-journal"))]
        Ok(None)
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
        let database = Database {
            db: Arc::new(backend),
            path: self.path,
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::new(Mutex::new(None)),
        };
        let journal = database.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)?;
        let enabled = journal.get(SHADOW_ENABLED_KEY)?.is_some();
        #[cfg(feature = "shadow-journal")]
        if enabled {
            database.enable_shadow_journal()?;
        }
        #[cfg(not(feature = "shadow-journal"))]
        if enabled {
            return Err(Error(
                "this Thingd store has shadow capture enabled; reopen with the `shadow-journal` feature or restore from its shadow".to_string(),
            ));
        }
        Ok(database)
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
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::clone(&self.shadow),
        };
        batch.insert(self, key, value);
        batch.commit()
    }

    pub(crate) fn remove(&self, key: impl AsRef<[u8]>) -> Result<(), Error> {
        let mut batch = Batch {
            db: Arc::clone(&self.db),
            writes: Vec::new(),
            error: None,
            #[cfg(feature = "shadow-journal")]
            shadow: Arc::clone(&self.shadow),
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
            #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key: key.as_ref().to_vec(),
            value: Some(value.as_ref().to_vec()),
        });
    }

    pub(crate) fn insert_owned(&mut self, keyspace: &Keyspace, key: Vec<u8>, value: Vec<u8>) {
        self.writes.push(BatchWrite {
            #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key,
            value: Some(value),
        });
    }

    pub(crate) fn remove(&mut self, keyspace: &Keyspace, key: impl AsRef<[u8]>) {
        self.writes.push(BatchWrite {
            #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key: key.as_ref().to_vec(),
            value: None,
        });
    }

    pub(crate) fn remove_owned(&mut self, keyspace: &Keyspace, key: Vec<u8>) {
        self.writes.push(BatchWrite {
            #[cfg(any(feature = "rocksdb-backend", feature = "shadow-journal"))]
            keyspace: keyspace.name.clone(),
            thingdb: keyspace.thingdb.clone(),
            key,
            value: None,
        });
    }

    #[allow(clippy::significant_drop_tightening)]
    pub(crate) fn commit(self) -> Result<(), Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        #[cfg(feature = "shadow-journal")]
        #[allow(clippy::significant_drop_tightening)]
        let mut shadow_guard = self
            .shadow
            .lock()
            .map_err(|_| Error("shadow journal lock poisoned".to_string()))?;
        #[cfg(feature = "shadow-journal")]
        let shadow_record = if let Some(state) = shadow_guard.as_ref() {
            if state.faulted {
                return Err(Error(
                    "shadow journal requires recovery after a failed commit".to_string(),
                ));
            }
            if state.rebuild_required {
                None
            } else {
                let operations = self
                    .writes
                    .iter()
                    .filter(|operation| {
                        operation.keyspace != SHADOW_JOURNAL_KEYSPACE
                            || !operation.key.starts_with(SHADOW_JOURNAL_PREFIX)
                    })
                    .map(|operation| ShadowJournalOperation {
                        keyspace: operation.keyspace.clone(),
                        key: operation.key.clone(),
                        value: operation.value.clone(),
                    })
                    .collect::<Vec<_>>();
                if operations.is_empty() {
                    None
                } else {
                    let sequence = state
                        .sequence
                        .checked_add(1)
                        .ok_or_else(|| Error("shadow sequence exhausted".to_string()))?;
                    let entry = ShadowJournalEntry {
                        sequence,
                        operations,
                    };
                    let encoded_len = entry.encoded_len()?;
                    let projected_bytes = state
                        .backlog_bytes
                        .checked_add(encoded_len)
                        .ok_or_else(|| Error("shadow backlog size overflow".to_string()))?;
                    if projected_bytes > state.max_backlog_bytes {
                        None
                    } else {
                        let encoded = entry.encode()?;
                        let mut key = b"__thingd:shadow:entry:".to_vec();
                        key.extend_from_slice(&sequence.to_be_bytes());
                        Some((sequence, key, encoded))
                    }
                }
            }
        } else {
            None
        };
        #[cfg(feature = "shadow-journal")]
        let (shadow_backlog_bytes, shadow_mark_rebuild) = shadow_guard
            .as_ref()
            .map(|state| {
                if state.rebuild_required {
                    (None, false)
                } else if let Some((_, _, encoded)) = &shadow_record {
                    (Some(state.backlog_bytes + encoded.len() as u64), false)
                } else if !self.writes.is_empty() {
                    let operations = self
                        .writes
                        .iter()
                        .filter(|operation| {
                            operation.keyspace != SHADOW_JOURNAL_KEYSPACE
                                || !operation.key.starts_with(SHADOW_JOURNAL_PREFIX)
                        })
                        .count();
                    let candidate = operations > 0;
                    (None, candidate)
                } else {
                    (None, false)
                }
            })
            .unwrap_or((None, false));

        let result = match self.db.as_ref() {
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
                #[cfg(feature = "shadow-journal")]
                if let Some((sequence, key, encoded)) = &shadow_record {
                    let cf = db
                        .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                        .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                    writes.put_cf(cf, key, encoded);
                    writes.put_cf(cf, SHADOW_SEQUENCE_KEY, sequence.to_be_bytes());
                }
                #[cfg(feature = "shadow-journal")]
                if let Some(backlog_bytes) = shadow_backlog_bytes {
                    let cf = db
                        .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                        .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                    writes.put_cf(cf, SHADOW_BACKLOG_BYTES_KEY, backlog_bytes.to_be_bytes());
                }
                #[cfg(feature = "shadow-journal")]
                if shadow_mark_rebuild {
                    let cf = db
                        .cf_handle(SHADOW_JOURNAL_KEYSPACE)
                        .ok_or_else(|| Error("missing shadow journal keyspace".to_string()))?;
                    writes.put_cf(cf, SHADOW_REBUILD_REQUIRED_KEY, b"1");
                    writes.put_cf(cf, SHADOW_GENERATION_REQUIRED_KEY, b"1");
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
                #[cfg(feature = "shadow-journal")]
                if let Some((sequence, key, encoded)) = &shadow_record {
                    let journal = shadow_guard
                        .as_ref()
                        .and_then(|state| state.thingdb.as_ref())
                        .ok_or_else(|| {
                            Error("missing ThingDB shadow journal keyspace".to_string())
                        })?;
                    writes = writes.put_owned(journal, key.clone(), encoded.clone());
                    writes = writes.put_owned(
                        journal,
                        SHADOW_SEQUENCE_KEY.to_vec(),
                        sequence.to_be_bytes().to_vec(),
                    );
                }
                #[cfg(feature = "shadow-journal")]
                if let Some(backlog_bytes) = shadow_backlog_bytes {
                    let journal = shadow_guard
                        .as_ref()
                        .and_then(|state| state.thingdb.as_ref())
                        .ok_or_else(|| {
                            Error("missing ThingDB shadow journal keyspace".to_string())
                        })?;
                    writes = writes.put_owned(
                        journal,
                        SHADOW_BACKLOG_BYTES_KEY.to_vec(),
                        backlog_bytes.to_be_bytes().to_vec(),
                    );
                }
                #[cfg(feature = "shadow-journal")]
                if shadow_mark_rebuild {
                    let journal = shadow_guard
                        .as_ref()
                        .and_then(|state| state.thingdb.as_ref())
                        .ok_or_else(|| {
                            Error("missing ThingDB shadow journal keyspace".to_string())
                        })?;
                    writes = writes.put_owned(
                        journal,
                        SHADOW_REBUILD_REQUIRED_KEY.to_vec(),
                        b"1".to_vec(),
                    );
                    writes = writes.put_owned(
                        journal,
                        SHADOW_GENERATION_REQUIRED_KEY.to_vec(),
                        b"1".to_vec(),
                    );
                }
                writes.commit().map_err(|error| Error(error.to_string()))
            },
        };
        #[cfg(feature = "shadow-journal")]
        if result.is_ok()
            && let Some((sequence, _, _)) = shadow_record
            && let Some(state) = shadow_guard.as_mut()
        {
            state.sequence = sequence;
        }
        #[cfg(feature = "shadow-journal")]
        if result.is_ok()
            && let Some(backlog_bytes) = shadow_backlog_bytes
            && let Some(state) = shadow_guard.as_mut()
        {
            state.backlog_bytes = backlog_bytes;
        }
        #[cfg(feature = "shadow-journal")]
        if result.is_ok()
            && shadow_mark_rebuild
            && let Some(state) = shadow_guard.as_mut()
        {
            state.rebuild_required = true;
            state.generation_required = true;
        }
        #[cfg(feature = "shadow-journal")]
        if result.is_err()
            && let Some(state) = shadow_guard.as_mut()
        {
            // A storage error may have an unknown commit outcome. Reopening
            // reloads the durable sequence before capture can resume.
            state.faulted = true;
        }
        result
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

#[cfg(feature = "shadow-journal")]
fn copy_checkpoint_directory(source: &Path, destination: &Path) -> Result<(), Error> {
    if !source.is_dir() {
        return Err(Error(format!(
            "ThingDB checkpoint source is not a directory: {}",
            source.display()
        )));
    }
    if destination.exists() {
        return Err(Error(format!(
            "checkpoint destination already exists: {}",
            destination.display()
        )));
    }
    std::fs::create_dir_all(destination).map_err(|error| Error(error.to_string()))?;
    for entry in std::fs::read_dir(source).map_err(|error| Error(error.to_string()))? {
        let entry = entry.map_err(|error| Error(error.to_string()))?;
        let name = entry.file_name();
        if name == "LOCK" || name == "lock" || name == "search" {
            continue;
        }
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|error| Error(error.to_string()))?;
        if file_type.is_dir() {
            copy_checkpoint_directory(&source_path, &destination_path)?;
        } else if file_type.is_file() {
            std::fs::copy(&source_path, &destination_path)
                .map_err(|error| Error(error.to_string()))?;
        } else {
            return Err(Error(format!(
                "unsupported file in ThingDB checkpoint: {}",
                source_path.display()
            )));
        }
    }
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::{Database, KeyspaceCreateOptions, StorageBackend};

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn shadow_journal_binary_encoding_round_trips_without_json_byte_expansion() {
        let entry = super::ShadowJournalEntry {
            sequence: 42,
            operations: vec![super::ShadowJournalOperation {
                keyspace: "objects".to_string(),
                key: b"notes\0entry-1".to_vec(),
                value: Some(vec![0xA5; 2_048]),
            }],
        };
        let encoded = entry.encode().unwrap();
        let decoded = super::ShadowJournalEntry::decode(&encoded).unwrap();
        assert_eq!(decoded.sequence, 42);
        assert_eq!(decoded.operations.len(), 1);
        assert_eq!(decoded.operations[0].keyspace, "objects");
        assert_eq!(decoded.operations[0].key, b"notes\0entry-1");
        assert_eq!(
            decoded.operations[0].value.as_deref(),
            Some(&vec![0xA5; 2_048][..])
        );
        assert!(encoded.len() < serde_json::to_vec(&entry).unwrap().len());
        assert!(super::ShadowJournalEntry::decode(&encoded[..encoded.len() - 1]).is_err());
    }

    #[cfg(not(feature = "rocksdb-backend"))]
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

    fn cross_keyspace_batch_survives_reopen(backend: StorageBackend) {
        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::builder_with_backend(directory.path(), backend)
                .open()
                .unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            let events = db
                .keyspace("events", KeyspaceCreateOptions::default)
                .unwrap();

            // Dropping a proposed mutation must not publish either half.
            let mut abandoned = db.batch();
            abandoned.insert(&objects, b"abandoned", b"object");
            abandoned.insert(&events, b"abandoned", b"change");
            drop(abandoned);

            let mut committed = db.batch();
            committed.insert(&objects, b"committed", b"object");
            committed.insert(&events, b"committed", b"change");
            committed.commit().unwrap();
        }

        let db = Database::builder_with_backend(directory.path(), backend)
            .open()
            .unwrap();
        let objects = db
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        let events = db
            .keyspace("events", KeyspaceCreateOptions::default)
            .unwrap();
        assert!(objects.get(b"abandoned").unwrap().is_none());
        assert!(events.get(b"abandoned").unwrap().is_none());
        assert_eq!(
            objects.get(b"committed").unwrap().unwrap().to_vec(),
            b"object"
        );
        assert_eq!(
            events.get(b"committed").unwrap().unwrap().to_vec(),
            b"change"
        );
    }

    #[test]
    fn thingdb_cross_keyspace_batch_survives_reopen() {
        cross_keyspace_batch_survives_reopen(StorageBackend::ThingDb);
    }

    #[cfg(feature = "rocksdb-backend")]
    #[test]
    fn rocksdb_cross_keyspace_batch_survives_reopen() {
        cross_keyspace_batch_survives_reopen(StorageBackend::RocksDb);
    }

    #[cfg(feature = "shadow-journal")]
    fn shadow_journal_records_atomic_batches(backend: StorageBackend) {
        use super::{SHADOW_JOURNAL_KEYSPACE, SHADOW_SEQUENCE_KEY, ShadowJournalEntry};

        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::builder_with_backend(directory.path(), backend)
                .open()
                .unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            let events = db
                .keyspace("events", KeyspaceCreateOptions::default)
                .unwrap();
            let journal = db
                .keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)
                .unwrap();
            objects.insert(b"before", b"not recorded").unwrap();
            assert!(journal.get(SHADOW_SEQUENCE_KEY).unwrap().is_none());
            db.enable_shadow_journal().unwrap();

            let mut abandoned = db.batch();
            abandoned.insert(&objects, b"abandoned", b"object");
            drop(abandoned);
            assert!(journal.get(SHADOW_SEQUENCE_KEY).unwrap().is_none());

            let mut batch = db.batch();
            batch.insert(&objects, b"item", b"object");
            batch.insert(&events, b"event", b"data");
            batch.commit().unwrap();
            assert_eq!(
                journal.get(SHADOW_SEQUENCE_KEY).unwrap().unwrap().to_vec(),
                1_u64.to_be_bytes()
            );
            let mut key = b"__thingd:shadow:entry:".to_vec();
            key.extend_from_slice(&1_u64.to_be_bytes());
            let entry =
                ShadowJournalEntry::decode(&journal.get(key).unwrap().unwrap().to_vec()).unwrap();
            assert_eq!(entry.sequence, 1);
            assert_eq!(entry.operations.len(), 2);
            assert_eq!(entry.operations[0].keyspace, "objects");
            assert_eq!(entry.operations[0].key, b"item");
            assert_eq!(
                entry.operations[0].value.as_deref(),
                Some(b"object".as_slice())
            );
            assert_eq!(entry.operations[1].keyspace, "events");
            assert_eq!(objects.get(b"item").unwrap().unwrap().to_vec(), b"object");
        }
        {
            let db = Database::builder_with_backend(directory.path(), backend)
                .open()
                .unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            let journal = db
                .keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)
                .unwrap();
            // Reopen resumes capture automatically before application writes.
            objects.insert(b"after-reopen", b"recorded").unwrap();
            assert_eq!(
                journal.get(SHADOW_SEQUENCE_KEY).unwrap().unwrap().to_vec(),
                2_u64.to_be_bytes()
            );
            objects.remove(b"item").unwrap();
            assert_eq!(
                journal.get(SHADOW_SEQUENCE_KEY).unwrap().unwrap().to_vec(),
                3_u64.to_be_bytes()
            );
            let mut key = b"__thingd:shadow:entry:".to_vec();
            key.extend_from_slice(&3_u64.to_be_bytes());
            let entry =
                ShadowJournalEntry::decode(&journal.get(key).unwrap().unwrap().to_vec()).unwrap();
            assert_eq!(entry.sequence, 3);
            assert_eq!(entry.operations.len(), 1);
            assert_eq!(entry.operations[0].key, b"item");
            assert!(entry.operations[0].value.is_none());
            assert!(objects.get(b"item").unwrap().is_none());

            let first = db.read_shadow_journal(0, 1, 1_000_000).unwrap();
            assert_eq!(first.head, 3);
            assert_eq!(first.entries.len(), 1);
            assert_eq!(first.entries[0].sequence, 1);
            let second = db.read_shadow_journal(1, 1, 1_000_000).unwrap();
            assert_eq!(second.head, 3);
            assert_eq!(second.entries[0].sequence, 2);
            let third = db.read_shadow_journal(2, 1, 1_000_000).unwrap();
            assert_eq!(third.head, 3);
            assert_eq!(third.entries[0].sequence, 3);
            assert!(
                db.read_shadow_journal(3, 1, 1_000_000)
                    .unwrap()
                    .entries
                    .is_empty()
            );
            assert!(db.read_shadow_journal(4, 1, 1_000_000).is_err());
            assert!(db.read_shadow_journal(0, 0, 1_000_000).is_err());
            assert!(db.read_shadow_journal(0, 1, 1).is_err());
            db.acknowledge_shadow_journal(1).unwrap();
            db.acknowledge_shadow_journal(1).unwrap();
            assert!(db.read_shadow_journal(0, 1, 1_000_000).is_err());
            assert!(db.acknowledge_shadow_journal(4).is_err());
            let mut missing = b"__thingd:shadow:entry:".to_vec();
            missing.extend_from_slice(&2_u64.to_be_bytes());
            journal.remove(missing).unwrap();
            assert!(db.read_shadow_journal(1, 1, 1_000_000).is_err());
        }
    }

    #[cfg(not(feature = "shadow-journal"))]
    fn refuses_shadow_store_without_capture_support(backend: StorageBackend) {
        use super::{SHADOW_ENABLED_KEY, SHADOW_JOURNAL_KEYSPACE};

        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::builder_with_backend(directory.path(), backend)
                .open()
                .unwrap();
            let journal = db
                .keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)
                .unwrap();
            journal.insert(SHADOW_ENABLED_KEY, b"1").unwrap();
        }
        let error = match Database::builder_with_backend(directory.path(), backend).open() {
            Ok(_) => panic!("shadow-enabled store opened without journal support"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("shadow capture enabled"));
    }

    #[cfg(not(feature = "shadow-journal"))]
    #[test]
    fn thingdb_refuses_shadow_store_without_capture_support() {
        refuses_shadow_store_without_capture_support(StorageBackend::ThingDb);
    }

    #[cfg(all(not(feature = "shadow-journal"), feature = "rocksdb-backend"))]
    #[test]
    fn rocksdb_refuses_shadow_store_without_capture_support() {
        refuses_shadow_store_without_capture_support(StorageBackend::RocksDb);
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn rocksdb_shadow_journal_records_atomic_batches() {
        shadow_journal_records_atomic_batches(StorageBackend::RocksDb);
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn thingdb_shadow_journal_records_atomic_batches() {
        shadow_journal_records_atomic_batches(StorageBackend::ThingDb);
    }

    #[cfg(feature = "shadow-journal")]
    fn shadow_backlog_limit_keeps_source_writes_available(backend: StorageBackend) {
        use super::{SHADOW_JOURNAL_KEYSPACE, SHADOW_REBUILD_REQUIRED_KEY};

        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::builder_with_backend(directory.path(), backend)
                .open()
                .unwrap();
            db.enable_shadow_journal().unwrap();
            db.set_shadow_backlog_limit_for_test(1).unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            objects.insert(b"first", vec![b'x'; 256]).unwrap();
            objects
                .insert(b"second", b"source remains writable")
                .unwrap();
            assert_eq!(
                objects.get(b"second").unwrap().unwrap().to_vec(),
                b"source remains writable"
            );
            assert_eq!(
                db.keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)
                    .unwrap()
                    .get(SHADOW_REBUILD_REQUIRED_KEY)
                    .unwrap()
                    .unwrap()
                    .to_vec(),
                b"1"
            );
            assert!(db.read_shadow_journal(0, 1, 1_000).is_err());
        }
        let db = Database::builder_with_backend(directory.path(), backend)
            .open()
            .unwrap();
        let objects = db
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        objects.insert(b"after-reopen", b"still writable").unwrap();
        assert_eq!(
            objects.get(b"after-reopen").unwrap().unwrap().to_vec(),
            b"still writable"
        );
        assert!(db.read_shadow_journal(0, 1, 1_000).is_err());
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn thingdb_shadow_backlog_limit_preserves_local_writes() {
        shadow_backlog_limit_keeps_source_writes_available(StorageBackend::ThingDb);
    }

    #[cfg(feature = "shadow-journal")]
    fn shadow_checkpoint_restarts_capture_after_backlog_overflow(backend: StorageBackend) {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = directory.path().join("fresh-generation");
        let db = Database::builder_with_backend(directory.path().join("source"), backend)
            .open()
            .unwrap();
        db.enable_shadow_journal().unwrap();
        db.set_shadow_backlog_limit_for_test(1).unwrap();
        let objects = db
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        objects.insert(b"oversized", vec![b'x'; 256]).unwrap();
        assert!(db.read_shadow_journal(0, 1, 1_000).is_err());

        let cursor = db.checkpoint_to(&checkpoint).unwrap().unwrap();
        assert!(db.shadow_generation_required().unwrap());
        assert!(!db.shadow.lock().unwrap().as_ref().unwrap().rebuild_required);
        let snapshot = Database::builder_with_backend(&checkpoint, backend)
            .open()
            .unwrap();
        let snapshot_objects = snapshot
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        assert_eq!(
            snapshot_objects
                .get(b"oversized")
                .unwrap()
                .unwrap()
                .to_vec(),
            vec![b'x'; 256]
        );
        drop(snapshot);

        db.set_shadow_backlog_limit_for_test(u64::MAX).unwrap();
        objects.insert(b"after-checkpoint", b"captured").unwrap();
        let page = db.read_shadow_journal(cursor, 10, 1_000).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].sequence, cursor + 1);
        db.clear_shadow_generation_required().unwrap();
        assert!(!db.shadow_generation_required().unwrap());
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn thingdb_shadow_checkpoint_restarts_after_backlog_overflow() {
        shadow_checkpoint_restarts_capture_after_backlog_overflow(StorageBackend::ThingDb);
    }

    #[cfg(all(feature = "shadow-journal", feature = "rocksdb-backend"))]
    #[test]
    fn rocksdb_shadow_checkpoint_restarts_after_backlog_overflow() {
        shadow_checkpoint_restarts_capture_after_backlog_overflow(StorageBackend::RocksDb);
    }

    #[cfg(all(feature = "shadow-journal", feature = "rocksdb-backend"))]
    #[test]
    fn rocksdb_shadow_backlog_limit_preserves_local_writes() {
        shadow_backlog_limit_keeps_source_writes_available(StorageBackend::RocksDb);
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn shadow_journal_captures_engine_state_changes() {
        use super::{SHADOW_JOURNAL_KEYSPACE, ShadowJournalEntry};
        use crate::{
            EventLog, IndexDefinition, Link, LinkStore, MemoryEvent, MemoryObject, MigrationRecord,
            ObjectStore, PersistentEngine, PersistentOpenOptions, PersistentSearchMode, QueueJob,
            QueueStore, SchemaStore, StoredSchema,
        };

        let directory = tempfile::tempdir().unwrap();
        {
            let options = PersistentOpenOptions {
                search_mode: PersistentSearchMode::Disabled,
                ..PersistentOpenOptions::default()
            };
            let mut engine =
                PersistentEngine::open_with_options(directory.path(), options).unwrap();
            engine.enable_shadow_journal_for_test().unwrap();
            engine
                .put_object(MemoryObject::new("notes", "one", "value"))
                .unwrap();
            engine
                .append_event(MemoryEvent::new("audit", "created", "value"))
                .unwrap();
            engine
                .push_job(QueueJob::new("jobs", "one", "work", 3))
                .unwrap();
            engine.claim_job("jobs").unwrap();
            engine
                .create_link(Link::new("notes/one", "links", "audit/1"))
                .unwrap();
            engine
                .put_schema_document(StoredSchema {
                    schema_json: r#"{"version":1}"#.to_string(),
                    hash: "schema-hash".to_string(),
                    updated_at: "2026-12-19T00:00:00Z".to_string(),
                })
                .unwrap();
            engine
                .record_migration(MigrationRecord {
                    id: "001_initial".to_string(),
                    hash: "migration-hash".to_string(),
                    applied_at: "2026-12-19T00:00:00Z".to_string(),
                })
                .unwrap();
            engine
                .create_index_definition(IndexDefinition {
                    collection: "notes".to_string(),
                    field: "title".to_string(),
                    unique: false,
                })
                .unwrap();
            engine.delete_object("notes", "one").unwrap();
        }
        let db = Database::builder_with_backend(directory.path(), StorageBackend::RocksDb)
            .open()
            .unwrap();
        let journal = db
            .keyspace(SHADOW_JOURNAL_KEYSPACE, KeyspaceCreateOptions::default)
            .unwrap();
        let mut keyspaces = std::collections::HashSet::new();
        let mut saw_object_delete = false;
        let mut last_sequence = 0;
        for item in journal.prefix(b"__thingd:shadow:entry:") {
            let (_, value) = item.into_inner().unwrap();
            let entry = ShadowJournalEntry::decode(&value.to_vec()).unwrap();
            assert_eq!(entry.sequence, last_sequence + 1);
            last_sequence = entry.sequence;
            for operation in entry.operations {
                if operation.keyspace == "objects" && operation.value.is_none() {
                    saw_object_delete = true;
                }
                keyspaces.insert(operation.keyspace);
            }
        }
        for expected in [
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
        ] {
            assert!(
                keyspaces.contains(expected),
                "missing {expected} journal operations"
            );
        }
        assert!(saw_object_delete);
    }

    #[cfg(feature = "shadow-journal")]
    #[test]
    fn shadow_checkpoint_and_journal_recover_engine_state() {
        use crate::{
            EventLog, Link, LinkStore, ListEventsOptions, MemoryEvent, MemoryObject, ObjectStore,
            PersistentEngine, PersistentOpenOptions, PersistentSearchMode, QueueJob, QueueStore,
        };

        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source");
        let checkpoint_path = root.path().join("checkpoint");
        let options = || PersistentOpenOptions {
            search_mode: PersistentSearchMode::Disabled,
            ..PersistentOpenOptions::default()
        };
        let mut source = PersistentEngine::open_with_options(&source_path, options()).unwrap();
        source
            .put_object(MemoryObject::new("notes", "one", "before"))
            .unwrap();
        source
            .put_object(MemoryObject::new("notes", "deleted", "before"))
            .unwrap();
        let boundary = source.shadow_checkpoint_for_test(&checkpoint_path).unwrap();

        let object = source
            .put_object(MemoryObject::new("notes", "one", "after"))
            .unwrap();
        assert!(source.delete_object("notes", "deleted").unwrap());
        let mut initial_event = MemoryEvent::new("audit", "created", "after");
        initial_event.idempotency_key = "once".to_string();
        let event = source.append_event(initial_event.clone()).unwrap();
        let job = source
            .push_job(QueueJob::new("jobs", "one", "work", 3))
            .unwrap();
        let link = source
            .create_link(Link::new("notes/one", "references", "audit/1"))
            .unwrap();
        let entries = source.shadow_entries_for_test(boundary).unwrap();
        assert!(!entries.is_empty());
        drop(source);

        {
            let restored_db =
                Database::builder_with_backend(&checkpoint_path, StorageBackend::RocksDb)
                    .open()
                    .unwrap();
            let mut expected_sequence = boundary;
            for entry in entries {
                expected_sequence += 1;
                assert_eq!(entry.sequence, expected_sequence);
                let mut batch = restored_db.batch();
                for operation in entry.operations {
                    let keyspace = restored_db
                        .keyspace(&operation.keyspace, KeyspaceCreateOptions::default)
                        .unwrap();
                    match operation.value {
                        Some(value) => batch.insert_owned(&keyspace, operation.key, value),
                        None => batch.remove_owned(&keyspace, operation.key),
                    }
                }
                batch.commit().unwrap();
            }
        }
        let mut restored =
            PersistentEngine::open_with_options(&checkpoint_path, options()).unwrap();
        assert_eq!(restored.get_object("notes", "one").unwrap(), Some(object));
        assert!(restored.get_object("notes", "deleted").unwrap().is_none());
        assert_eq!(
            restored
                .list_events(Some("audit"), ListEventsOptions::default())
                .unwrap(),
            vec![event.clone()]
        );
        assert_eq!(restored.list_jobs("jobs").unwrap(), vec![job]);
        assert_eq!(restored.get_link(&link.id).unwrap(), Some(link));
        assert_eq!(restored.append_event(initial_event).unwrap(), event);
    }

    #[cfg(all(feature = "rocksdb-backend", unix))]
    #[test]
    fn rocksdb_cross_keyspace_batch_survives_process_exit() {
        use std::os::unix::process::ExitStatusExt;

        const PROBE_PATH: &str = "THINGD_SHADOW_BATCH_PROBE_PATH";
        const PROBE_ACTION: &str = "THINGD_SHADOW_BATCH_PROBE_ACTION";

        if let Some(path) = std::env::var_os(PROBE_PATH) {
            let db = Database::builder_with_backend(path, StorageBackend::RocksDb)
                .open()
                .unwrap();
            #[cfg(feature = "shadow-journal")]
            db.enable_shadow_journal().unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            let events = db
                .keyspace("events", KeyspaceCreateOptions::default)
                .unwrap();
            let action = std::env::var(PROBE_ACTION).unwrap();
            let mut batch = db.batch();
            batch.insert(&objects, action.as_bytes(), b"object");
            batch.insert(&events, action.as_bytes(), b"change");
            if action == "committed" {
                batch.commit().unwrap();
            }
            // Terminate without dropping the database or an uncommitted batch.
            std::process::abort();
        }

        let directory = tempfile::tempdir().unwrap();
        for action in ["committed", "abandoned"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "storage_backend::tests::rocksdb_cross_keyspace_batch_survives_process_exit",
                ])
                .env(PROBE_PATH, directory.path())
                .env(PROBE_ACTION, action)
                .status()
                .unwrap();
            assert_eq!(
                status.signal(),
                Some(6),
                "unexpected child exit for {action}"
            );
        }

        let db = Database::builder_with_backend(directory.path(), StorageBackend::RocksDb)
            .open()
            .unwrap();
        for name in ["objects", "events"] {
            let keyspace = db.keyspace(name, KeyspaceCreateOptions::default).unwrap();
            assert!(keyspace.get(b"committed").unwrap().is_some());
            assert!(keyspace.get(b"abandoned").unwrap().is_none());
        }
        #[cfg(feature = "shadow-journal")]
        {
            let journal = db
                .keyspace(
                    super::SHADOW_JOURNAL_KEYSPACE,
                    KeyspaceCreateOptions::default,
                )
                .unwrap();
            assert_eq!(
                journal
                    .get(super::SHADOW_SEQUENCE_KEY)
                    .unwrap()
                    .unwrap()
                    .to_vec(),
                1_u64.to_be_bytes()
            );
            let mut key = b"__thingd:shadow:entry:".to_vec();
            key.extend_from_slice(&1_u64.to_be_bytes());
            let entry =
                super::ShadowJournalEntry::decode(&journal.get(key).unwrap().unwrap().to_vec())
                    .unwrap();
            assert_eq!(entry.operations.len(), 2);
        }
    }

    /// Local-only feasibility probe. This is not the Shadow Mode implementation:
    /// it models one object and its journal entry in a disposable database.
    #[cfg(all(feature = "connectors", feature = "rocksdb-backend"))]
    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn shadow_postgres_prototype_replays_durable_changes() {
        use sqlx::{Connection, Row, postgres::PgConnectOptions};

        async fn apply_change(
            connection: &mut sqlx::PgConnection,
            sequence: i64,
            value: &str,
        ) -> Result<bool, sqlx::Error> {
            let mut tx = connection.begin().await?;
            let current: i64 = sqlx::query_scalar(
                "SELECT last_sequence FROM thingd_shadow_probe_checkpoint WHERE singleton = true FOR UPDATE",
            )
            .fetch_one(&mut *tx)
            .await?;
            if sequence <= current {
                let previous: Option<String> = sqlx::query_scalar(
                    "SELECT body FROM thingd_shadow_probe_changes WHERE sequence = $1",
                )
                .bind(sequence)
                .fetch_optional(&mut *tx)
                .await?;
                if previous.as_deref() != Some(value) {
                    return Err(sqlx::Error::Protocol("shadow replay mismatch".into()));
                }
                tx.rollback().await?;
                return Ok(false);
            }
            if sequence != current + 1 {
                return Err(sqlx::Error::Protocol("shadow sequence gap".into()));
            }
            sqlx::query(
                "INSERT INTO thingd_shadow_probe_objects (id, body) VALUES ('object-1', $1) \
                 ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body",
            )
            .bind(value)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO thingd_shadow_probe_changes (sequence, body) VALUES ($1, $2)")
                .bind(sequence)
                .bind(value)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE thingd_shadow_probe_checkpoint SET last_sequence = $1 WHERE singleton = true",
            )
            .bind(sequence)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(true)
        }

        let socket = std::env::var("THINGD_SHADOW_PG_SOCKET").expect("set socket directory");
        let user = std::env::var("THINGD_SHADOW_PG_USER").expect("set database user");
        let port = std::env::var("THINGD_SHADOW_PG_PORT")
            .expect("set database port")
            .parse()
            .expect("valid port");
        let db_name = std::env::var("THINGD_SHADOW_PG_DATABASE").expect("set database name");
        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::builder_with_backend(directory.path(), StorageBackend::RocksDb)
                .open()
                .unwrap();
            let objects = db
                .keyspace("objects", KeyspaceCreateOptions::default)
                .unwrap();
            let journal = db
                .keyspace("events", KeyspaceCreateOptions::default)
                .unwrap();
            let mut batch = db.batch();
            batch.insert(&objects, b"object-1", b"first");
            batch.insert(&journal, b"0001", b"first");
            batch.commit().unwrap();
        }

        let db = Database::builder_with_backend(directory.path(), StorageBackend::RocksDb)
            .open()
            .unwrap();
        let journal = db
            .keyspace("events", KeyspaceCreateOptions::default)
            .unwrap();
        let value = String::from_utf8(journal.get(b"0001").unwrap().unwrap().to_vec()).unwrap();
        let objects = db
            .keyspace("objects", KeyspaceCreateOptions::default)
            .unwrap();
        let mut batch = db.batch();
        batch.insert(&objects, b"object-1", b"second");
        batch.insert(&journal, b"0002", b"second");
        batch.commit().unwrap();
        let second = String::from_utf8(journal.get(b"0002").unwrap().unwrap().to_vec()).unwrap();
        let schema = format!(
            "thingd_shadow_probe_{}_{}",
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
            let options = PgConnectOptions::new()
                .socket(socket)
                .port(port)
                .username(&user)
                .database(&db_name);
            let mut connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
            // Schema consists only of the fixed prefix, process ID and epoch nanoseconds.
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&mut connection).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                .execute(&mut connection).await.unwrap();
            sqlx::query("CREATE TABLE thingd_shadow_probe_objects (id text PRIMARY KEY, body text NOT NULL)")
                .execute(&mut connection).await.unwrap();
            sqlx::query("CREATE TABLE thingd_shadow_probe_checkpoint (singleton boolean PRIMARY KEY CHECK (singleton), last_sequence bigint NOT NULL)")
                .execute(&mut connection).await.unwrap();
            sqlx::query("CREATE TABLE thingd_shadow_probe_changes (sequence bigint PRIMARY KEY, body text NOT NULL)")
                .execute(&mut connection).await.unwrap();
            sqlx::query("INSERT INTO thingd_shadow_probe_checkpoint VALUES (true, 0)")
                .execute(&mut connection).await.unwrap();
            assert!(apply_change(&mut connection, 1, &value).await.unwrap());
            assert!(!apply_change(&mut connection, 1, &value).await.unwrap());
            assert!(apply_change(&mut connection, 1, "different payload").await.is_err());
            assert!(apply_change(&mut connection, 3, "gap").await.is_err());
            let mut interrupted = connection.begin().await.unwrap();
            sqlx::query("UPDATE thingd_shadow_probe_objects SET body = 'uncommitted'")
                .execute(&mut *interrupted)
                .await
                .unwrap();
            interrupted.rollback().await.unwrap();
            let row = sqlx::query("SELECT o.body, c.last_sequence FROM thingd_shadow_probe_objects o CROSS JOIN thingd_shadow_probe_checkpoint c WHERE o.id = 'object-1'")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(row.get::<String, _>("body"), "first");
            assert_eq!(row.get::<i64, _>("last_sequence"), 1);
            assert!(apply_change(&mut connection, 2, &second).await.unwrap());
            connection.close().await.unwrap();

            let mut connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                .execute(&mut connection).await.unwrap();
            assert!(!apply_change(&mut connection, 2, &second).await.unwrap());
            let row = sqlx::query("SELECT o.body, c.last_sequence FROM thingd_shadow_probe_objects o CROSS JOIN thingd_shadow_probe_checkpoint c WHERE o.id = 'object-1'")
                .fetch_one(&mut connection).await.unwrap();
            let restored_value = row.get::<String, _>("body");
            assert_eq!(restored_value, "second");
            assert_eq!(row.get::<i64, _>("last_sequence"), 2);

            let restored_directory = tempfile::tempdir().unwrap();
            let restored = Database::builder_with_backend(restored_directory.path(), StorageBackend::RocksDb)
                .open().unwrap();
            let restored_objects = restored.keyspace("objects", KeyspaceCreateOptions::default).unwrap();
            let mut restore = restored.batch();
            restore.insert(&restored_objects, b"object-1", restored_value.as_bytes());
            restore.commit().unwrap();
            assert_eq!(objects.get(b"object-1").unwrap().unwrap().to_vec(), restored_objects.get(b"object-1").unwrap().unwrap().to_vec());

            sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&mut connection).await.unwrap();
        });
    }

    /// Local feasibility probe for a single physical checkpoint, not continuous sync.
    #[cfg(all(feature = "connectors", feature = "rocksdb-backend"))]
    fn restore_physical_checkpoint_through_postgres(
        encrypted: bool,
        backend: crate::PersistentBackend,
    ) {
        use crate::{
            EncryptionConfig, EventLog, Link, LinkStore, ListEventsOptions, MemoryEvent,
            MemoryObject, MigrationRecord, ObjectStore, PersistentEngine, PersistentOpenOptions,
            PersistentSearchMode, QueueClaimOptions, QueueJob, QueueStore, SchemaStore,
            StoredSchema,
        };
        use sqlx::{Connection, Row, postgres::PgConnectOptions};
        use std::path::{Component, Path};

        fn read_files(root: &Path, directory: &Path, files: &mut Vec<(String, Vec<u8>)>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                let path = entry.path();
                if kind.is_dir() {
                    read_files(root, &path, files);
                } else {
                    assert!(kind.is_file(), "unexpected checkpoint entry");
                    let relative = path.strip_prefix(root).unwrap();
                    assert!(
                        relative
                            .components()
                            .all(|part| matches!(part, Component::Normal(_)))
                    );
                    files.push((
                        relative.to_str().unwrap().to_string(),
                        std::fs::read(path).unwrap(),
                    ));
                }
            }
        }

        let socket = std::env::var("THINGD_SHADOW_PG_SOCKET").expect("set socket directory");
        let user = std::env::var("THINGD_SHADOW_PG_USER").expect("set database user");
        let port = std::env::var("THINGD_SHADOW_PG_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let db_name = std::env::var("THINGD_SHADOW_PG_DATABASE").expect("set database name");
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("source");
        let checkpoint_path = temp.path().join("checkpoint");
        let restored_path = temp.path().join("restored");
        let options = || PersistentOpenOptions {
            backend,
            search_mode: PersistentSearchMode::Disabled,
            encryption: encrypted.then(|| EncryptionConfig::from_key(&[42; 32]).unwrap()),
            ..PersistentOpenOptions::default()
        };
        let mut source = PersistentEngine::open_with_options(&source_path, options()).unwrap();
        let object = source
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"hello"}"#))
            .unwrap();
        source.create_index("notes", "text").unwrap();
        source
            .put_schema_document(StoredSchema {
                schema_json: r#"{"version":1}"#.to_string(),
                hash: "schema-v1".to_string(),
                updated_at: "2026-12-19T00:00:00Z".to_string(),
            })
            .unwrap();
        source
            .record_migration(MigrationRecord {
                id: "001_initial".to_string(),
                hash: "migration-v1".to_string(),
                applied_at: "2026-12-19T00:00:00Z".to_string(),
            })
            .unwrap();
        let mut original_event = MemoryEvent::new("audit", "created", "hello");
        original_event.idempotency_key = "once".to_string();
        let event = source.append_event(original_event.clone()).unwrap();
        let job = source
            .push_job(QueueJob::new("jobs", "one", "work", 3))
            .unwrap();
        source
            .push_job(QueueJob::new("leased", "two", "work", 3))
            .unwrap();
        let leased = source
            .claim_job_with_options("leased", QueueClaimOptions::new(3_600_000))
            .unwrap()
            .unwrap();
        let link = source
            .create_link(Link::new("notes/one", "references", "audit/1"))
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        let boundary = source.shadow_checkpoint_for_test(&checkpoint_path).unwrap();
        #[cfg(not(feature = "shadow-journal"))]
        source.backup_to(&checkpoint_path).unwrap();
        let later_object = source
            .put_object(MemoryObject::new("notes", "one", r#"{"text":"later"}"#))
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        source.create_index("notes", "title").unwrap();
        #[cfg(feature = "shadow-journal")]
        source
            .put_schema_document(StoredSchema {
                schema_json: r#"{"version":2}"#.to_string(),
                hash: "schema-v2".to_string(),
                updated_at: "2026-12-19T00:01:00Z".to_string(),
            })
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        source
            .record_migration(MigrationRecord {
                id: "002_add_title".to_string(),
                hash: "migration-v2".to_string(),
                applied_at: "2026-12-19T00:01:00Z".to_string(),
            })
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        let later_event = source
            .append_event(MemoryEvent::new("audit", "updated", "later"))
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        let later_job = source
            .push_job(QueueJob::new("jobs", "two", "later", 3))
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        let later_link = source
            .create_link(Link::new("notes/one", "references", "audit/2"))
            .unwrap();
        #[cfg(feature = "shadow-journal")]
        let entries = source.shadow_entries_for_test(boundary).unwrap();
        let mut files = Vec::new();
        read_files(&checkpoint_path, &checkpoint_path, &mut files);
        assert_ne!(files.len(), 0);
        let schema = format!(
            "thingd_shadow_probe_{}_{}",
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
            let options = PgConnectOptions::new()
                .socket(socket)
                .port(port)
                .username(&user)
                .database(&db_name);
            let mut connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
            // The generated schema contains only the fixed prefix and decimal numbers.
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&mut connection)
                .await
                .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                .execute(&mut connection)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TABLE checkpoint_files (path text PRIMARY KEY, data bytea NOT NULL)",
            )
            .execute(&mut connection)
            .await
            .unwrap();
            #[cfg(feature = "shadow-journal")]
            sqlx::query("CREATE TABLE checkpoint_journal (sequence bigint PRIMARY KEY, data bytea NOT NULL)")
                .execute(&mut connection).await.unwrap();
            let mut tx = connection.begin().await.unwrap();
            for (path, data) in &files {
                sqlx::query("INSERT INTO checkpoint_files (path, data) VALUES ($1, $2)")
                    .bind(path)
                    .bind(data)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            #[cfg(feature = "shadow-journal")]
            for entry in &entries {
                sqlx::query("INSERT INTO checkpoint_journal (sequence, data) VALUES ($1, $2)")
                    .bind(i64::try_from(entry.sequence).unwrap())
                    .bind(serde_json::to_vec(entry).unwrap())
                    .execute(&mut *tx).await.unwrap();
            }
            tx.commit().await.unwrap();
            // An interrupted replacement must not destroy the previous checkpoint.
            let mut interrupted = connection.begin().await.unwrap();
            sqlx::query("DELETE FROM checkpoint_files")
                .execute(&mut *interrupted)
                .await
                .unwrap();
            interrupted.rollback().await.unwrap();
            connection.close().await.unwrap();
            let mut connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                .execute(&mut connection)
                .await
                .unwrap();
            let rows = sqlx::query("SELECT path, data FROM checkpoint_files ORDER BY path")
                .fetch_all(&mut connection)
                .await
                .unwrap();
            assert_eq!(rows.len(), files.len());
            std::fs::create_dir(&restored_path).unwrap();
            for row in rows {
                let path: String = row.get("path");
                let relative = Path::new(&path);
                assert!(
                    relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                );
                let destination = restored_path.join(relative);
                std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
                std::fs::write(destination, row.get::<Vec<u8>, _>("data")).unwrap();
            }
            #[cfg(feature = "shadow-journal")]
            {
                let rows = sqlx::query("SELECT sequence, data FROM checkpoint_journal ORDER BY sequence")
                    .fetch_all(&mut connection).await.unwrap();
                assert_eq!(rows.len(), entries.len());
                let restored_db = Database::builder_with_backend(&restored_path, backend.into())
                    .open().unwrap();
                let mut expected = boundary;
                for row in rows {
                    expected += 1;
                    let sequence: i64 = row.get("sequence");
                    let data: Vec<u8> = row.get("data");
                    let entry: super::ShadowJournalEntry = serde_json::from_slice(&data).unwrap();
                    assert_eq!(entry.sequence, expected);
                    assert_eq!(i64::try_from(entry.sequence).unwrap(), sequence);
                    let mut batch = restored_db.batch();
                    for operation in entry.operations {
                        let keyspace = restored_db.keyspace(&operation.keyspace, KeyspaceCreateOptions::default).unwrap();
                        match operation.value {
                            Some(value) => batch.insert_owned(&keyspace, operation.key, value),
                            None => batch.remove_owned(&keyspace, operation.key),
                        }
                    }
                    batch.commit().unwrap();
                }
            }
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&mut connection)
                .await
                .unwrap();
        });
        if encrypted {
            assert!(
                PersistentEngine::open_with_options(
                    &restored_path,
                    PersistentOpenOptions::default()
                )
                .is_err()
            );
        }
        let mut restored = PersistentEngine::open_with_options(&restored_path, options()).unwrap();
        let expected_object = if cfg!(feature = "shadow-journal") {
            later_object
        } else {
            object
        };
        assert_eq!(
            restored.get_object("notes", "one").unwrap(),
            Some(expected_object)
        );
        #[cfg(feature = "shadow-journal")]
        let expected_events = vec![event.clone(), later_event];
        #[cfg(not(feature = "shadow-journal"))]
        let expected_events = vec![event.clone()];
        assert_eq!(
            restored
                .list_events(Some("audit"), ListEventsOptions::default())
                .unwrap(),
            expected_events
        );
        #[cfg(feature = "shadow-journal")]
        let expected_jobs = vec![job, later_job];
        #[cfg(not(feature = "shadow-journal"))]
        let expected_jobs = vec![job];
        assert_eq!(restored.list_jobs("jobs").unwrap(), expected_jobs);
        assert_eq!(restored.list_jobs("leased").unwrap(), vec![leased]);
        assert_eq!(restored.get_link(&link.id).unwrap(), Some(link));
        #[cfg(feature = "shadow-journal")]
        assert_eq!(restored.get_link(&later_link.id).unwrap(), Some(later_link));
        #[cfg(feature = "shadow-journal")]
        assert_eq!(
            restored.list_indexes().unwrap(),
            vec![
                ("notes".to_string(), "text".to_string()),
                ("notes".to_string(), "title".to_string()),
            ]
        );
        #[cfg(not(feature = "shadow-journal"))]
        assert_eq!(
            restored.list_indexes().unwrap(),
            vec![("notes".to_string(), "text".to_string())]
        );
        #[cfg(feature = "shadow-journal")]
        {
            let schema = restored.get_schema_document().unwrap().unwrap();
            assert_eq!(schema.hash, "schema-v2");
            assert_eq!(schema.schema_json, r#"{"version":2}"#);
            assert_eq!(
                restored
                    .list_migrations()
                    .unwrap()
                    .iter()
                    .map(|migration| migration.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["001_initial", "002_add_title"]
            );
        }
        assert_eq!(restored.append_event(original_event).unwrap(), event);
    }

    #[cfg(all(feature = "connectors", feature = "rocksdb-backend"))]
    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn shadow_postgres_prototype_restores_physical_checkpoint() {
        restore_physical_checkpoint_through_postgres(false, crate::PersistentBackend::RocksDb);
    }

    #[cfg(all(feature = "connectors", feature = "rocksdb-backend"))]
    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn shadow_postgres_prototype_restores_encrypted_checkpoint() {
        restore_physical_checkpoint_through_postgres(true, crate::PersistentBackend::RocksDb);
    }

    #[cfg(all(
        feature = "connectors",
        feature = "thingdb-backend",
        feature = "shadow-journal"
    ))]
    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn shadow_postgres_prototype_restores_thingdb_checkpoint() {
        restore_physical_checkpoint_through_postgres(false, crate::PersistentBackend::ThingDb);
    }

    #[cfg(all(
        feature = "connectors",
        feature = "thingdb-backend",
        feature = "shadow-journal"
    ))]
    #[test]
    #[ignore = "requires a disposable PostgreSQL instance; see the private shadow handoff"]
    fn shadow_postgres_prototype_restores_encrypted_thingdb_checkpoint() {
        restore_physical_checkpoint_through_postgres(true, crate::PersistentBackend::ThingDb);
    }
}
