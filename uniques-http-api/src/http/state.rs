use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use index_core::artist_credits::ArtistCreditsFile;
use index_core::family_catalog::FamilyCatalogEntry;

use crate::collections::CollectionStore;
use crate::config::{CollectionsSettings, Settings};
use crate::formats::{load_format_index, FormatIndex};
use crate::index::{NonUniqueOverlaySource, NonUniqueQueryIndex, UniquesIndex};

pub use crate::index::QuerySnapshot;

#[derive(Clone)]
pub struct ServerState {
    pub app: Arc<AppState>,
    pub settings: Arc<Settings>,
    pub nonunique_source: Option<NonUniqueOverlaySource>,
}

/// Axum shared state; holds the loaded index, format filters, and collections.
pub struct AppState {
    query: RwLock<Arc<QuerySnapshot>>,
    nonunique_version: AtomicU64,
}

impl AppState {
    pub(crate) fn new(snapshot: QuerySnapshot) -> Self {
        Self {
            query: RwLock::new(Arc::new(snapshot)),
            nonunique_version: AtomicU64::new(0),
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

    pub fn current_nonunique_version(&self) -> u64 {
        self.nonunique_version.load(Ordering::Acquire)
    }

    /// Atomically swap the non-unique index (plus optional families & artist credits) into the
    /// active snapshot when `version` is strictly newer than the last applied non-unique overlay,
    /// rebuilding unified effects, subtype names, and format non-unique bitmaps outside the write
    /// lock so concurrent search traffic is never stalled by format I/O.
    pub(crate) fn commit_nonunique_if_newer(
        &self,
        version: u64,
        mut nonunique: NonUniqueQueryIndex,
        families: Option<BTreeMap<i64, FamilyCatalogEntry>>,
        artist_credits: Option<ArtistCreditsFile>,
        settings: &Settings,
    ) -> anyhow::Result<Option<(u64, u64)>> {
        if version <= self.nonunique_version.load(Ordering::Acquire) {
            return Ok(None);
        }

        let current = self.snapshot();
        let expected_index = Arc::clone(&current.index);
        let new_families = match families {
            Some(map) => Arc::new(map),
            None => Arc::clone(&current.families),
        };
        nonunique.bind_families(&new_families);

        let credits = match artist_credits {
            Some(file) => Arc::new(crate::index::loader::resolve_artist_credits(
                Some(&file),
                &settings.artists,
            )?),
            None => Arc::clone(&current.index.artist_credits),
        };
        nonunique.artist_credits = credits;

        let new_formats = match settings.formats.as_ref().filter(|f| f.is_enabled()) {
            Some(fmt_settings) => Arc::new(load_format_index(
                &current.index,
                Some(&nonunique),
                fmt_settings,
            )),
            None => Arc::clone(&current.formats),
        };

        let mut guard = self.query.write().expect("query lock poisoned");
        let old_version = self.nonunique_version.load(Ordering::Acquire);
        if version <= old_version || !Arc::ptr_eq(&guard.index, &expected_index) {
            return Ok(None);
        }

        *guard = Arc::new(QuerySnapshot::from_parts(
            Arc::clone(&guard.index),
            Some(Arc::new(nonunique)),
            new_families,
            new_formats,
            guard.collections.clone(),
        ));
        self.nonunique_version.store(version, Ordering::Release);
        Ok(Some((old_version, version)))
    }

    /// Atomically commit an assembled snapshot under the write lock iff its effective
    /// `built_at_secs` (`max(unique, nonunique)`) is strictly newer than the currently active
    /// snapshot.
    pub(crate) fn commit_assembled_if_newer(&self, snapshot: QuerySnapshot) -> Option<(u64, u64)> {
        let mut guard = self.query.write().expect("query lock poisoned");
        let old_secs = guard.effective_built_at_secs();
        let new_secs = snapshot.effective_built_at_secs();
        if new_secs > old_secs {
            let nu_secs = snapshot
                .nonunique
                .as_ref()
                .map(|nu| nu.built_at_secs)
                .unwrap_or(0);
            *guard = Arc::new(snapshot);
            if nu_secs > 0 {
                self.nonunique_version.fetch_max(nu_secs, Ordering::AcqRel);
            }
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
            IndexSettings, IndexSourceKind, NonUniqueOverlaySettings, ObjectStoreSettings,
            ReloadSettings, ServerSettings, Settings,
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
                        api_key: None,
                    },
                    object_store: ObjectStoreSettings::default(),
                    http: HttpIndexSettings::default(),
                    nonunique: NonUniqueOverlaySettings::default(),
                },
                formats: None,
                collections: CollectionsSettings {
                    max_memory_bytes: 1024 * 1024,
                    ..CollectionsSettings::default()
                },
                cards: CardsSettings::default(),
                artists: ArtistsSettings::default(),
            }),
            nonunique_source: None,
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
