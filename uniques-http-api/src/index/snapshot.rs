use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use index_core::family_catalog::FamilyCatalogEntry;

use crate::collections::CollectionStore;
use crate::config::{ArtistsSettings, CollectionsSettings, FormatsSettings};
use crate::formats::{load_format_index, FormatIndex};
use crate::http::api::cards::CardV2;
use crate::index::{
    card_v2_from_index, enrich_unique_card_v2, nonunique_card_v2, subtype_names_from_index,
    CardResolveError, NonUniqueQueryIndex, QueryError, UnifiedEffectIndex, UniquesIndex,
};

#[derive(Debug, Clone)]
pub(crate) struct FamilyPage {
    pub(crate) family_id: i64,
    pub(crate) name: BTreeMap<String, String>,
    pub(crate) card_type: String,
    pub(crate) subtypes: Vec<String>,
    pub(crate) unique_print_total: u32,
    pub(crate) unique_prints: Vec<String>,
    pub(crate) non_unique_prints: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum CardLookupError {
    Resolve(CardResolveError),
    NotFound(String),
    Query(QueryError),
}

#[derive(Clone)]
pub struct QuerySnapshot {
    pub index: Arc<UniquesIndex>,
    /// `None` when this index root has no `nonunique/` files — legacy unique-only indexes still
    /// load cleanly without non-unique results.
    pub nonunique: Option<Arc<NonUniqueQueryIndex>>,
    /// Shared family name/type/subtypes, by `CardFamilyId` — empty when `families.json` is absent.
    pub families: Arc<BTreeMap<i64, FamilyCatalogEntry>>,
    pub formats: Arc<FormatIndex>,
    pub collections: CollectionStore,
    /// Deep unified effect index (canonical `idGd` types, pre-canonicalized non-unique per-line
    /// bitmaps, pre-serialized `/api/v2/effects` body, and reachability).
    pub effects: Arc<UnifiedEffectIndex>,
    /// Precomputed `CardSubTypeReference` -> localized names map, built once per snapshot.
    pub subtype_names: Arc<BTreeMap<String, BTreeMap<String, String>>>,
}

impl QuerySnapshot {
    /// Single assembly seam for turning a loaded index bundle into a fully bound `QuerySnapshot`:
    /// binds artist credits, families, localized effect-text keywords, formats, unified effects,
    /// and derived lookup caches so unbound snapshots are unrepresentable.
    pub fn assemble(
        mut bundle: crate::index::loader::LoadedIndexBundle,
        artists_settings: &ArtistsSettings,
        formats_settings: Option<&FormatsSettings>,
        collections_settings: &CollectionsSettings,
    ) -> Result<Self> {
        bundle.bind_artist_credits(artists_settings)?;
        let crate::index::loader::LoadedIndexBundle {
            mut index,
            mut nonunique,
            families,
            ..
        } = bundle;
        if let Some(ref mut nu) = nonunique {
            nu.bind_families(&families);
            if !nu.keywords_i18n.is_empty() {
                index.bind_effect_text_keywords(&nu.keywords_i18n);
            }
        }
        let formats = match formats_settings.filter(|f| f.is_enabled()) {
            Some(settings) => Arc::new(load_format_index(&index, nonunique.as_ref(), settings)),
            None => Arc::new(FormatIndex::empty()),
        };
        Ok(Self::from_parts(
            Arc::new(index),
            nonunique.map(Arc::new),
            Arc::new(families),
            formats,
            CollectionStore::new(collections_settings),
        ))
    }

    /// Assemble a `QuerySnapshot` from already-bound parts, always deriving `effects` and
    /// `subtype_names` in one place.
    pub(crate) fn from_parts(
        index: Arc<UniquesIndex>,
        nonunique: Option<Arc<NonUniqueQueryIndex>>,
        families: Arc<BTreeMap<i64, FamilyCatalogEntry>>,
        formats: Arc<FormatIndex>,
        collections: CollectionStore,
    ) -> Self {
        let effects = Arc::new(UnifiedEffectIndex::build(index.as_ref(), nonunique.as_deref()));
        let mut subtype_names = subtype_names_from_index(index.as_ref());
        if let Some(nu) = nonunique.as_deref() {
            for (sub_ref, locs) in &nu.subtypes_i18n {
                let entry = subtype_names.entry(sub_ref.clone()).or_default();
                for (loc, name) in locs {
                    entry.entry(loc.clone()).or_insert_with(|| name.clone());
                }
            }
        }
        let subtype_names = Arc::new(subtype_names);
        Self {
            index,
            nonunique,
            families,
            formats,
            collections,
            effects,
            subtype_names,
        }
    }

    /// Effective build timestamp across the unique and optional non-unique indexes so
    /// non-unique-only rebuilds trigger and commit hot-reloads cleanly.
    pub fn effective_built_at_secs(&self) -> u64 {
        self.index
            .manifest
            .built_at_secs
            .max(self.nonunique.as_deref().map_or(0, |nu| nu.built_at_secs))
    }

    /// Hydrate one unique `CardV2` by bit index, enriched with unified-search metadata
    /// (`rarity`, `cardType`, status flags, `legalFormats`).
    pub(crate) fn hydrate_unique(
        &self,
        card_index: u32,
        debug_bga_trigram: bool,
    ) -> Result<CardV2, QueryError> {
        let index = self.index.as_ref();
        let mut card = card_v2_from_index(index, card_index, debug_bga_trigram)?;
        enrich_unique_card_v2(
            &mut card,
            card_index,
            index,
            self.nonunique.as_deref(),
            self.formats.as_ref(),
        );
        Ok(card)
    }

    /// Hydrate one non-unique `CardV2` by print index.
    pub(crate) fn hydrate_nonunique(&self, print_index: u32) -> Option<CardV2> {
        let nu = self.nonunique.as_deref()?;
        nonunique_card_v2(
            nu,
            print_index,
            &self.families,
            &self.subtype_names,
            self.formats.as_ref(),
            self.index.id_gd_aliases(),
        )
    }

    /// Resolve a card reference across both non-unique and unique indexes and hydrate its full
    /// enriched `CardV2` representation.
    pub(crate) fn card_by_reference(
        &self,
        reference: &str,
        debug_bga_trigram: bool,
    ) -> std::result::Result<CardV2, CardLookupError> {
        if let Some(card) = self
            .nonunique
            .as_deref()
            .and_then(|nu| nu.resolve_reference(reference))
            .and_then(|print_index| self.hydrate_nonunique(print_index))
        {
            return Ok(card);
        }

        let index = self.index.as_ref();
        let card_index = index
            .resolve_card_index(reference)
            .map_err(CardLookupError::Resolve)?;

        if index.card_view(card_index).is_none() {
            return Err(CardLookupError::NotFound(format!(
                "missing compact record for card_index {card_index}"
            )));
        }
        if !index.present_cards().contains(card_index) {
            return Err(CardLookupError::NotFound(format!(
                "card not indexed at {reference}"
            )));
        }

        self.hydrate_unique(card_index, debug_bga_trigram)
            .map_err(CardLookupError::Query)
    }

    /// Build a paginated view of one family: counts matching unique prints in O(family_spans) via
    /// `range_cardinality` and materializes only the `<= limit` requested references without
    /// cloning all prints across the family.
    pub(crate) fn family_page(&self, family_id: i64, page: u32, limit: usize) -> Option<FamilyPage> {
        let catalog_entry = self.families.get(&family_id);
        let default_set = &self.index.catalog().set;
        let present = self.index.present_cards();

        let matching_families: Vec<_> = self
            .index
            .catalog()
            .families
            .iter()
            .filter(|f| f.card_family_id == Some(family_id))
            .collect();

        let mut unique_print_total: u64 = 0;
        let mut remaining_skip = (page.saturating_sub(1) as u64).saturating_mul(limit as u64);
        let mut unique_prints = Vec::with_capacity(limit);

        for f in &matching_families {
            let end = f.start_bit.saturating_add(f.max_unique_id);
            let span_count = present.range_cardinality(f.start_bit..end);
            unique_print_total += span_count;
            if span_count == 0 || unique_prints.len() >= limit {
                continue;
            }
            if remaining_skip >= span_count {
                remaining_skip -= span_count;
                continue;
            }
            let set = f.source_set.as_deref().unwrap_or(default_set);
            let need = limit - unique_prints.len();
            let skip = remaining_skip as usize;
            remaining_skip = 0;
            for bit in present.range(f.start_bit..end).skip(skip).take(need) {
                let uid = bit - f.start_bit + 1;
                let prefix = f.reference_prefix();
                unique_prints.push(format!(
                    "{prefix}_{set}_B_{}_{}_U_{uid}",
                    f.faction, f.family_number
                ));
            }
        }

        let non_unique_prints: Vec<String> = self
            .nonunique
            .as_ref()
            .and_then(|nu| {
                nu.family.get(&family_id.to_string()).map(|bitmap| {
                    bitmap
                        .iter()
                        .filter_map(|idx| nu.reference_for(idx).map(str::to_string))
                        .collect()
                })
            })
            .unwrap_or_default();

        if catalog_entry.is_none() && matching_families.is_empty() && non_unique_prints.is_empty() {
            return None;
        }

        Some(FamilyPage {
            family_id,
            name: catalog_entry.map(|e| e.name.clone()).unwrap_or_default(),
            card_type: catalog_entry
                .map(|e| e.card_type.clone())
                .unwrap_or_default(),
            subtypes: catalog_entry.map(|e| e.subtypes.clone()).unwrap_or_default(),
            unique_print_total: unique_print_total as u32,
            unique_prints,
            non_unique_prints,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_core::catalog::{Catalog, FamilyEntry, FamilySet};
    use roaring::RoaringBitmap;

    use crate::config::CollectionsSettings;

    fn test_collections_settings() -> CollectionsSettings {
        CollectionsSettings {
            max_memory_bytes: 1024 * 1024,
            ..CollectionsSettings::default()
        }
    }

    #[test]
    fn family_page_paginates_across_multiple_spans_skipping_gaps() {
        let catalog = Catalog {
            set: "ALL_SETS".to_string(),
            faction_order: vec![],
            families: vec![
                FamilyEntry {
                    start_bit: 0,
                    faction: "AX".to_string(),
                    family_number: "01".to_string(),
                    family_id: "AX_01".to_string(),
                    source_set: Some("CORE".to_string()),
                    max_unique_id: 4,
                    card_count: 2,
                    first_reference: "ALT_CORE_B_AX_01_U_1".to_string(),
                    name: BTreeMap::new(),
                    artist: String::new(),
                    card_sub_types: vec![],
                    set: FamilySet {
                        reference: "CORE".to_string(),
                        name: "CORE".to_string(),
                        code: Some("BTG".to_string()),
                    },
                    card_family_id: Some(42),
                    collector_family_number: Some("001".to_string()),
                },
                FamilyEntry {
                    start_bit: 10,
                    faction: "AX".to_string(),
                    family_number: "01".to_string(),
                    family_id: "AX_01".to_string(),
                    source_set: Some("COREKS".to_string()),
                    max_unique_id: 3,
                    card_count: 2,
                    first_reference: "ALT_COREKS_B_AX_01_U_1".to_string(),
                    name: BTreeMap::new(),
                    artist: String::new(),
                    card_sub_types: vec![],
                    set: FamilySet {
                        reference: "COREKS".to_string(),
                        name: "COREKS".to_string(),
                        code: Some("BTG".to_string()),
                    },
                    card_family_id: Some(42),
                    collector_family_number: Some("001".to_string()),
                },
            ],
            total_bit_span: 13,
        };
        let mut index = UniquesIndex::minimal_for_test(catalog, 1);
        // Populated bits: CORE uid 1 (bit 0), CORE uid 4 (bit 3), COREKS uid 2 (bit 11), COREKS uid 3 (bit 12)
        index.present_cards = RoaringBitmap::from_iter([0, 3, 11, 12]);
        let snapshot = QuerySnapshot::from_parts(
            Arc::new(index),
            None,
            Arc::new(BTreeMap::new()),
            Arc::new(FormatIndex::empty()),
            CollectionStore::new(&test_collections_settings()),
        );

        let page1 = snapshot.family_page(42, 1, 2).expect("family exists");
        assert_eq!(page1.unique_print_total, 4);
        assert_eq!(
            page1.unique_prints,
            vec!["ALT_CORE_B_AX_01_U_1", "ALT_CORE_B_AX_01_U_4"]
        );

        let page2 = snapshot.family_page(42, 2, 2).expect("family exists");
        assert_eq!(page2.unique_print_total, 4);
        assert_eq!(
            page2.unique_prints,
            vec!["ALT_COREKS_B_AX_01_U_2", "ALT_COREKS_B_AX_01_U_3"]
        );

        let page3 = snapshot.family_page(42, 3, 2).expect("family exists");
        assert_eq!(page3.unique_print_total, 4);
        assert!(page3.unique_prints.is_empty());

        assert!(snapshot.family_page(999, 1, 10).is_none());
    }
}
