//! Retained, transaction-grouped changes for subscriptions.

use crate::{MemoryEvent, MemoryObject, ObjectKey, ThingdError, ThingdResult};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A wakeup handle for embedded subscribers. Read the revision before reading
/// the journal, then wait on that revision to avoid missing a commit.
#[derive(Clone, Default)]
pub struct ChangeNotifier(Arc<ChangeNotification>);

#[derive(Default)]
struct ChangeNotification {
    revision: Mutex<u64>,
    changed: Condvar,
}

impl ChangeNotifier {
    /// Return the current wakeup revision.
    pub fn revision(&self) -> u64 {
        *self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait for a change or timeout. Re-read the journal after returning.
    pub fn wait(&self, revision: u64, timeout: Duration) -> u64 {
        let guard = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (guard, _) = self
            .0
            .changed
            .wait_timeout_while(guard, timeout, |current| *current == revision)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard
    }

    pub(crate) fn notify(&self) {
        let mut revision = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *revision = revision.wrapping_add(1);
        drop(revision);
        self.0.changed.notify_all();
    }
}

/// Exclusive position in one generation of a database change feed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeCursor {
    /// Changes whenever capture is restarted after being disabled.
    pub generation: String,
    /// Last consumed transaction position.
    pub position: u64,
}

/// A committed change captured in the database transaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum StoreChange {
    /// An object was created or replaced. Contains the committed version.
    ObjectUpsert {
        /// Committed object.
        object: MemoryObject,
    },
    /// An existing object was removed.
    ObjectDelete {
        /// Key of the removed object.
        key: ObjectKey,
    },
    /// An event was appended to a stream.
    EventAppend {
        /// Stored event with its assigned sequence.
        event: MemoryEvent,
    },
}

/// Changes committed together. Consumers should apply the group together.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeGroup {
    /// Position after this transaction.
    pub cursor: ChangeCursor,
    /// Changes in commit order.
    pub changes: Vec<StoreChange>,
}

/// Result of reading the retained feed, including the current high watermark.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangePage {
    /// Complete transaction groups after the requested cursor.
    pub groups: Vec<ChangeGroup>,
    /// Latest committed position at the time of the read.
    pub head: ChangeCursor,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(clippy::redundant_pub_crate)] // Shared with sibling engine modules.
pub(crate) struct ChangeState {
    pub(crate) generation: String,
    pub(crate) floor: u64,
    pub(crate) head: u64,
    pub(crate) retention: u64,
}

impl ChangeState {
    pub(crate) fn new(retention: u64) -> ThingdResult<Self> {
        if !(1..=100_000).contains(&retention) {
            return Err(ThingdError::InvalidInput(
                "change retention must be between 1 and 100000 groups".into(),
            ));
        }
        Ok(Self {
            generation: uuid::Uuid::new_v4().to_string(),
            floor: 0,
            head: 0,
            retention,
        })
    }

    pub(crate) fn cursor(&self) -> ChangeCursor {
        ChangeCursor {
            generation: self.generation.clone(),
            position: self.head,
        }
    }

    pub(crate) fn validate(&self, cursor: &ChangeCursor) -> ThingdResult<()> {
        if self.generation.is_empty() || self.floor > self.head || self.retention == 0 {
            return Err(ThingdError::Storage("invalid change-feed interval".into()));
        }
        if cursor.generation != self.generation {
            return Err(ThingdError::Conflict(
                "change-feed cursor expired; reload required".into(),
            ));
        }
        if cursor.position < self.floor {
            return Err(ThingdError::Conflict(
                "change-feed cursor expired; reload required".into(),
            ));
        }
        if cursor.position > self.head {
            return Err(ThingdError::InvalidInput(
                "change-feed cursor exceeds the committed position".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn advance(&self) -> ThingdResult<Self> {
        let mut next = self.clone();
        next.head = next
            .head
            .checked_add(1)
            .ok_or_else(|| ThingdError::Storage("change-feed position exhausted".into()))?;
        next.floor = next.floor.max(next.head.saturating_sub(next.retention));
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ConditionalObjectWrite, MemoryEngine, MemoryEvent, MemoryObject, ObjectStore, StoreChange,
        ThingStore,
    };

    fn exercise(store: &mut impl ThingStore) {
        assert!(store.read_changes(None, 1).is_err());
        store.configure_changes(Some(2)).unwrap();
        let notifier = store.change_notifier().unwrap();
        let revision = notifier.revision();
        let start = store.read_changes(None, 0).unwrap().head;
        let object = MemoryObject::new("items", "a", r#"{"value":1}"#);
        store
            .atomic_write(
                vec![ConditionalObjectWrite {
                    object,
                    expected_version: 0,
                }],
                vec![],
                vec![MemoryEvent::new("audit", "created", "{}")],
                None,
            )
            .unwrap();
        assert_ne!(notifier.wait(revision, std::time::Duration::ZERO), revision);
        let page = store.read_changes(Some(&start), 10).unwrap();
        assert_eq!(page.groups.len(), 1);
        assert_eq!(page.groups[0].changes.len(), 2);
        assert!(matches!(
            page.groups[0].changes[0],
            StoreChange::ObjectUpsert { .. }
        ));
        let (snapshot_cursor, snapshot) = store.change_snapshot(Some(&["items".into()])).unwrap();
        assert_eq!(snapshot.len(), 1);
        store
            .put_object(MemoryObject::new("items", "a", r#"{"value":2}"#))
            .unwrap();
        store.delete_object("items", "a").unwrap();
        assert!(store.read_changes(Some(&start), 10).is_err());
        let page = store.read_changes(Some(&snapshot_cursor), 10).unwrap();
        assert_eq!(page.groups.len(), 2);
        assert!(matches!(
            page.groups[1].changes[0],
            StoreChange::ObjectDelete { .. }
        ));
        let head = page.head;
        assert!(
            store
                .atomic_write(
                    vec![ConditionalObjectWrite {
                        object: MemoryObject::new("items", "b", "{}"),
                        expected_version: 2
                    }],
                    vec![],
                    vec![],
                    None
                )
                .is_err()
        );
        assert_eq!(store.read_changes(Some(&head), 10).unwrap().groups.len(), 0);
        store
            .append_event(MemoryEvent::new("audit", "updated", "{}"))
            .unwrap();
        assert!(matches!(
            store.read_changes(Some(&head), 1).unwrap().groups[0].changes[0],
            StoreChange::EventAppend { .. }
        ));
        store.configure_changes(None).unwrap();
        store.configure_changes(Some(2)).unwrap();
        assert!(store.read_changes(Some(&head), 1).is_err());
    }

    #[test]
    fn memory_change_contract() {
        exercise(&mut MemoryEngine::new());
    }

    #[cfg(feature = "persistent-engine")]
    #[test]
    fn persistent_change_contract() {
        let mut store =
            crate::PersistentEngine::open_in_memory_with_backend(crate::PersistentBackend::ThingDb)
                .unwrap();
        exercise(&mut store);
    }

    #[cfg(feature = "persistent-engine")]
    #[test]
    fn retained_changes_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let options = crate::PersistentOpenOptions {
            backend: crate::PersistentBackend::ThingDb,
            search_mode: crate::PersistentSearchMode::Disabled,
            ..Default::default()
        };
        let cursor = {
            let mut store =
                crate::PersistentEngine::open_with_options(dir.path(), options.clone()).unwrap();
            store.configure_changes(Some(10)).unwrap();
            let cursor = store.read_changes(None, 0).unwrap().head;
            store
                .put_object(MemoryObject::new("items", "a", "{}"))
                .unwrap();
            cursor
        };
        let store = crate::PersistentEngine::open_with_options(dir.path(), options).unwrap();
        assert_eq!(
            store.read_changes(Some(&cursor), 10).unwrap().groups.len(),
            1
        );
    }

    #[cfg(feature = "persistent-engine")]
    #[test]
    fn logical_repack_preserves_retained_changes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        let options = crate::PersistentOpenOptions {
            backend: crate::PersistentBackend::ThingDb,
            search_mode: crate::PersistentSearchMode::Disabled,
            ..Default::default()
        };
        let cursor = {
            let mut store =
                crate::PersistentEngine::open_with_options(&source, options.clone()).unwrap();
            store.configure_changes(Some(10)).unwrap();
            let cursor = store.read_changes(None, 0).unwrap().head;
            store
                .put_object(MemoryObject::new("items", "a", "{}"))
                .unwrap();
            cursor
        };
        crate::PersistentEngine::reencrypt_to(
            &source,
            &destination,
            options.clone(),
            options.clone(),
        )
        .unwrap();
        let store = crate::PersistentEngine::open_with_options(destination, options).unwrap();
        assert_eq!(
            store.read_changes(Some(&cursor), 10).unwrap().groups.len(),
            1
        );
    }
}
