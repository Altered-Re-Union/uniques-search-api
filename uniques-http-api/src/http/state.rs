use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::collections::CollectionStore;
use crate::config::{CollectionsSettings, Settings};
use crate::formats::FormatIndex;
use crate::index::{NonUniqueQueryIndex, UniquesIndex};

pub use crate::index::QuerySnapshot;

#[derive(Clone)]
pub struct ServerState {
    pub app: Arc<AppState>,
    pub settings: Arc<Settings>,
}

/// Axum shared state; holds the loaded index, format filters, and collections.
pub struct AppState {
    query: RwLock<Arc<QuerySnapshot>>,
}

impl AppState {
    pub(crate) fn new(snapshot: QuerySnapshot) -> Self {
        Self {
            query: RwLock::new(Arc::new(snapshot)),
        }
    }

    /// Build state with an index and empty format catalog (tests / formats disabled).
    pub(crate) fn new_with_index(index: UniquesIndex) -> Self {
        Self::new_with_index_and_settings(index, &CollectionsSettings::default())
    }

    pub(crate) fn new_with_index_and_settings(
        index: UniquesIndex,
        collections_settings: &CollectionsSettings,
    ) -> Self {
        Self::new(QuerySnapshot::from_parts(
            Arc::new(index),
            None,
            Arc::new(BTreeMap::new()),
            Arc::new(FormatIndex::empty()),
            CollectionStore::new(collections_settings),
        ))
    }

    pub fn snapshot(&self) -> Arc<QuerySnapshot> {
        self.query
            .read()
            .expect("query lock poisoned")
            .clone()
    }

    pub fn index(&self) -> Arc<UniquesIndex> {
        Arc::clone(&self.snapshot().index)
    }

    pub fn formats(&self) -> Arc<FormatIndex> {
        Arc::clone(&self.snapshot().formats)
    }

    pub fn current_built_at_secs(&self) -> u64 {
        self.snapshot().effective_built_at_secs()
    }

    /// Atomically commit an assembled snapshot under the write lock iff its effective
    /// `built_at_secs` (`max(unique, nonunique)`) is strictly newer than the currently active
    /// snapshot.
    pub(crate) fn commit_assembled_if_newer(&self, snapshot: QuerySnapshot) -> Option<(u64, u64)> {
        let mut guard = self.query.write().expect("query lock poisoned");
        let old_secs = guard.effective_built_at_secs();
        let new_secs = snapshot.effective_built_at_secs();
        if new_secs > old_secs {
            *guard = Arc::new(snapshot);
            Some((old_secs, new_secs))
        } else {
            None
        }
    }

    /// Atomically swap `formats` under the write lock iff the active `index` and `nonunique`
    /// `Arc` identities still match the snapshot the formats were built against, preventing a
    /// formats hot-reload from clobbering a concurrent unique or non-unique index hot-reload
    /// (even within the same second).
    pub(crate) fn swap_formats_if_same_index(
        &self,
        expected_index: &Arc<UniquesIndex>,
        expected_nonunique: Option<&Arc<NonUniqueQueryIndex>>,
        new_formats: Arc<FormatIndex>,
    ) -> bool {
        let mut guard = self.query.write().expect("query lock poisoned");
        let same_unique = Arc::ptr_eq(&guard.index, expected_index);
        let same_nonunique = match (guard.nonunique.as_ref(), expected_nonunique) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_unique || !same_nonunique {
            return false;
        }
        let mut next = (**guard).clone();
        next.formats = new_formats;
        *guard = Arc::new(next);
        true
    }
}

impl ServerState {
    /// Wrap loaded app state with minimal settings for integration tests (formats disabled).
    pub fn for_test(app: AppState) -> Self {
        use crate::config::{
            ArtistsSettings, CardsSettings, CollectionsSettings, HttpIndexSettings, HttpSettings,
            IndexSettings, IndexSourceKind, ObjectStoreSettings, ReloadSettings, ServerSettings,
            Settings,
        };

        Self {
            app: Arc::new(app),
            settings: Arc::new(Settings {
                server: ServerSettings { port: 8080 },
                http: HttpSettings::default(),
                index: IndexSettings {
                    source: IndexSourceKind::Disk,
                    path: None,
                    reload: ReloadSettings {
                        enabled: false,
                        interval_secs: None,
                    },
                    object_store: ObjectStoreSettings::default(),
                    http: HttpIndexSettings::default(),
                },
                formats: None,
                collections: CollectionsSettings {
                    max_memory_bytes: 1024 * 1024,
                    ..CollectionsSettings::default()
                },
                cards: CardsSettings::default(),
                artists: ArtistsSettings::default(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use index_core::catalog::Catalog;
    use roaring::RoaringBitmap;

    use crate::collections::CollectionStore;
    use crate::config::CollectionsSettings;
    use crate::formats::FormatIndex;
    use crate::index::UniquesIndex;

    use super::{AppState, QuerySnapshot};

    fn test_collections_settings() -> CollectionsSettings {
        CollectionsSettings {
            max_memory_bytes: 1024 * 1024,
            ..CollectionsSettings::default()
        }
    }

    fn minimal_index(built_at_secs: u64) -> UniquesIndex {
        UniquesIndex::minimal_for_test(
            Catalog {
                set: "TEST".to_string(),
                faction_order: vec![],
                families: vec![],
                total_bit_span: 0,
            },
            built_at_secs,
        )
    }

    fn snapshot_with_index(built_at_secs: u64) -> QuerySnapshot {
        QuerySnapshot::from_parts(
            Arc::new(minimal_index(built_at_secs)),
            None,
            Arc::new(BTreeMap::new()),
            Arc::new(FormatIndex::empty()),
            CollectionStore::new(&test_collections_settings()),
        )
    }

    #[test]
    fn commit_assembled_if_newer_replaces_when_strictly_newer() {
        let state = AppState::new(snapshot_with_index(10));
        let swapped = state.commit_assembled_if_newer(snapshot_with_index(20));
        assert_eq!(swapped, Some((10, 20)));
        assert_eq!(state.current_built_at_secs(), 20);
    }

    #[test]
    fn commit_assembled_if_newer_skips_when_equal_or_older() {
        let state = AppState::new(snapshot_with_index(20));
        assert_eq!(state.commit_assembled_if_newer(snapshot_with_index(20)), None);
        assert_eq!(state.commit_assembled_if_newer(snapshot_with_index(10)), None);
        assert_eq!(state.current_built_at_secs(), 20);
    }

    #[test]
    fn commit_assembled_if_newer_discards_collections() {
        use crate::collections::CollectionBitmaps;

        let state = AppState::new(snapshot_with_index(10));
        state.snapshot().collections.insert(
            "deck",
            Arc::new(CollectionBitmaps {
                unique: RoaringBitmap::from_iter([1]),
                nonunique: RoaringBitmap::new(),
            }),
        );
        assert!(state.snapshot().collections.contains("deck"));

        state
            .commit_assembled_if_newer(snapshot_with_index(20))
            .expect("swapped");

        assert!(!state.snapshot().collections.contains("deck"));
    }

    #[test]
    fn swap_formats_if_same_index_rejects_stale_formats_reload() {
        let state = AppState::new(snapshot_with_index(10));
        let snap10 = state.snapshot();

        // Concurrent index hot-reload advances built_at_secs from 10 to 20.
        state
            .commit_assembled_if_newer(snapshot_with_index(20))
            .expect("swapped to 20");
        let snap20 = state.snapshot();

        let mut stale_formats = FormatIndex::empty();
        stale_formats
            .manifest_versions
            .insert("frontier".to_string(), 99);
        assert!(
            !state.swap_formats_if_same_index(
                &snap10.index,
                snap10.nonunique.as_ref(),
                Arc::new(stale_formats),
            ),
            "formats built against index v10 must not clobber index v20"
        );
        assert_eq!(state.current_built_at_secs(), 20);
        assert!(state.formats().manifest_versions.is_empty());

        // Even a distinct Arc with the exact same built_at_secs (20) must be rejected.
        let other_v20 = Arc::new(minimal_index(20));
        assert!(
            !state.swap_formats_if_same_index(&other_v20, None, Arc::new(FormatIndex::empty())),
            "formats built against a distinct Arc with identical built_at_secs must be rejected"
        );

        let mut fresh_formats = FormatIndex::empty();
        fresh_formats
            .manifest_versions
            .insert("frontier".to_string(), 100);
        assert!(state.swap_formats_if_same_index(
            &snap20.index,
            snap20.nonunique.as_ref(),
            Arc::new(fresh_formats),
        ));
        assert_eq!(state.formats().manifest_versions.get("frontier"), Some(&100));
    }
}
