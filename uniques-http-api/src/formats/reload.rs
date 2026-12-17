use std::sync::Arc;
use std::time::Duration;

use crate::config::Settings;
use crate::formats::loader::{load_format_index, read_formats_snapshot_key};
use crate::formats::source::FormatsSource;
use crate::http::state::AppState;
use tokio::time::MissedTickBehavior;

pub fn spawn_formats_hot_reload(
    state: Arc<AppState>,
    settings: Arc<Settings>,
    interval_secs: u64,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        interval.tick().await;

        loop {
            interval.tick().await;
            if let Err(e) = formats_reload_tick(&state, &settings).await {
                eprintln!("formats hot-reload tick failed: {e:#}");
            }
        }
    });
}

async fn formats_reload_tick(state: &Arc<AppState>, settings: &Settings) -> anyhow::Result<()> {
    let Some(formats_settings) = settings.formats.as_ref().filter(|f| f.is_enabled()) else {
        return Ok(());
    };

    let source = FormatsSource::from_config(&formats_settings.source);
    let Some(new_key) =
        tokio::task::spawn_blocking(move || read_formats_snapshot_key(&source)).await?
    else {
        return Ok(());
    };

    let current = state.snapshot();
    if current.formats.manifest_versions == new_key.manifest_versions
        && current.formats.rules_digest == new_key.rules_digest
    {
        return Ok(());
    }

    eprintln!("formats hot-reload starting: format manifest or rules snapshot changed");
    let settings = formats_settings.clone();
    let index = Arc::clone(&current.index);
    let nonunique = current.nonunique.clone();
    let expected_index = Arc::clone(&current.index);
    let expected_nonunique = current.nonunique.clone();
    let state = Arc::clone(state);

    let new_formats = tokio::task::spawn_blocking(move || {
        load_format_index(index.as_ref(), nonunique.as_deref(), &settings)
    })
    .await?;

    if state.swap_formats_if_same_index(
        &expected_index,
        expected_nonunique.as_ref(),
        Arc::new(new_formats),
    ) {
        eprintln!("formats hot-reloaded");
    } else {
        eprintln!("formats hot-reload skipped: index reloaded concurrently");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Arc;

    use index_core::catalog::{Catalog, FamilyEntry, FamilySet};
    use roaring::RoaringBitmap;

    use crate::collections::CollectionStore;
    use crate::config::{
        ArtistsSettings, CardsSettings, CollectionsSettings, FormatsSettings, FormatsSourceConfig,
        HttpIndexSettings, HttpSettings, IndexSettings, IndexSourceKind, ObjectStoreSettings,
        ReloadSettings, ServerSettings, Settings,
    };
    use crate::formats::load_format_index;
    use crate::http::state::{AppState, QuerySnapshot};
    use crate::index::loader::{NonUniqueQueryIndex, SET_CORE};
    use crate::index::UniquesIndex;

    use super::formats_reload_tick;

    fn test_settings(formats_dir: &std::path::Path) -> Settings {
        Settings {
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
                nonunique: crate::config::NonUniqueOverlaySettings::default(),
            },
            formats: Some(FormatsSettings {
                source: FormatsSourceConfig::Disk {
                    path: formats_dir.display().to_string(),
                },
                reload_interval_secs: 5,
            }),
            collections: CollectionsSettings::default(),
            cards: CardsSettings::default(),
            artists: ArtistsSettings::default(),
        }
    }

    fn test_unique_and_nonunique() -> (UniquesIndex, NonUniqueQueryIndex) {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![FamilyEntry {
                start_bit: 0,
                faction: "AX".to_string(),
                family_number: "01".to_string(),
                family_id: "AX_01".to_string(),
                source_set: Some(SET_CORE.to_string()),
                max_unique_id: 1,
                card_count: 1,
                first_reference: "ALT_CORE_B_AX_01_U_1".to_string(),
                name: Default::default(),
                artist: String::new(),
                card_sub_types: vec![],
                set: FamilySet {
                    reference: "CORE".to_string(),
                    name: String::new(),
                    code: None,
                },
                card_family_id: None,
                collector_family_number: None,
            }],
            total_bit_span: 1,
        };
        let mut index = UniquesIndex::minimal_for_test(catalog, 1);
        index.present_cards = RoaringBitmap::from_iter([0]);

        let mut nu_cat = index_core::nonunique::NonUniqueCatalogBuilder::new();
        nu_cat.push("ALT_CORE_B_AX_01_C".to_string());
        nu_cat.push("ALT_CORE_B_LY_29_C".to_string());
        let mut nu = NonUniqueQueryIndex::minimal_for_test(nu_cat.into_catalog("TEST"));
        nu.set = BTreeMap::from([("CORE".to_string(), RoaringBitmap::from_iter([0, 1]))]);
        (index, nu)
    }

    #[tokio::test]
    async fn reload_tick_picks_up_deck_formats_change_without_manifest_version_bump() {
        let dir = std::env::temp_dir().join(format!("formats_reload_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[{"id":"frontier_s05","path":"frontier.s05.json","version":1}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("frontier.s05.json"),
            r#"{"id":"frontier_s05","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("deck-formats.json"),
            r#"{"version":1,"formats":[{"code":"frontier","forbiddenSets":[],"banned":[],"suspended":[],"seasons":[{"uniqueAllowlist":"frontier.s05.json","banned":[],"suspended":[]}]}]}"#,
        )
        .unwrap();

        let (index, nu) = test_unique_and_nonunique();
        let settings = test_settings(&dir);
        let initial_formats = load_format_index(&index, Some(&nu), settings.formats.as_ref().unwrap());
        let state = Arc::new(AppState::new(QuerySnapshot::from_parts(
            Arc::new(index),
            Some(Arc::new(nu)),
            Arc::new(BTreeMap::new()),
            Arc::new(initial_formats),
            CollectionStore::new(&settings.collections),
        )));

        // Unchanged tick keeps the same FormatIndex Arc.
        let before_ptr = Arc::as_ptr(&state.formats());
        formats_reload_tick(&state, &settings).await.unwrap();
        assert_eq!(Arc::as_ptr(&state.formats()), before_ptr);

        // Publish updated deck-formats.json suspending LY_29 without touching manifest.json version.
        fs::write(
            dir.join("deck-formats.json"),
            r#"{"version":2,"formats":[{"code":"frontier","forbiddenSets":[],"banned":[],"suspended":["LY_29"],"seasons":[{"uniqueAllowlist":"frontier.s05.json","banned":[],"suspended":[]}]}]}"#,
        )
        .unwrap();

        formats_reload_tick(&state, &settings).await.unwrap();
        assert_ne!(Arc::as_ptr(&state.formats()), before_ptr);

        let mut bm = RoaringBitmap::from_iter([0, 1]);
        state.formats().apply_to_nonunique("frontier_s05", &mut bm);
        assert_eq!(bm, RoaringBitmap::from_iter([0]), "LY_29 must be excluded after reload");

        let _ = fs::remove_dir_all(&dir);
    }
}
