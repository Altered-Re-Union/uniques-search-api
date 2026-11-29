use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use index_core::artist_credits::ArtistCredits;
use index_core::bitmap::EffectLine;
use index_core::catalog::Catalog;
use index_core::compact::{CompactCardView, RECORD_SIZE};
use index_core::faction_index::Faction;
use index_core::idgd_catalog::{IdGdCatalog, IdGdCatalogEntry};
use index_core::idgd_collapse::IdGdAliasMap;
use index_core::path::parse_card_reference;
use index_core::stat_index::StatField;
use roaring::RoaringBitmap;

use super::loader::{
    CollectorNumberLookupIndex, FamilyLookupIndex, FamilyResolveError, FamilySortIndex,
    FamilySpanGroup, FactionsSummary, IndexManifest, NameSearchIndex, SetBitmaps, StatsSummary,
};

/// In-memory representation of a loaded index directory.
pub struct UniquesIndex {
    pub index_dir: PathBuf,
    pub catalog: Catalog,
    pub manifest: IndexManifest,
    pub idgd_catalog: IdGdCatalog,
    /// O(1) lookup from `id_gd` to entry index in `idgd_catalog.entries` (built once at load).
    pub idgd_by_id: HashMap<u32, usize>,
    pub id_gd_aliases: IdGdAliasMap,
    pub stats_summary: StatsSummary,
    pub factions_summary: FactionsSummary,
    pub cards: Vec<u8>,
    /// Whole-card idGd bitmaps: `id_gd/{id}.roar`
    pub id_gd_whole: BTreeMap<u32, RoaringBitmap>,
    /// Per-line idGd bitmaps: `id_gd/{id}_m1.roar`, etc.
    pub id_gd_per_line: BTreeMap<(u32, EffectLine), RoaringBitmap>,
    /// Stat bucket bitmaps keyed by field and value 0..15.
    pub stats: BTreeMap<StatField, [RoaringBitmap; 16]>,
    pub factions: BTreeMap<Faction, RoaringBitmap>,
    pub set_bitmaps: SetBitmaps,
    pub cost_relations: crate::index::loader::CostRelationBitmaps,
    /// Derived at load time from `catalog.json`'s per-family `card_sub_types` (no separate
    /// bitmap files on disk) — a print can belong to more than one subtype.
    pub subtype_bitmaps: BTreeMap<String, RoaringBitmap>,
    pub no_effect_bitmap: RoaringBitmap,
    /// `status/{banned,errated,suspended}.roar` — absent (empty) for an index built before this
    /// was added, or for a set with none of a given flag.
    pub banned: RoaringBitmap,
    pub errated: RoaringBitmap,
    pub suspended: RoaringBitmap,
    pub name_search_index: NameSearchIndex,
    pub family_lookup_index: FamilyLookupIndex,
    pub family_span_groups: Vec<FamilySpanGroup>,
    pub family_sort_index: FamilySortIndex,
    /// Uniques only — see `cli-indexer/plans/24-collector-number-ingestion.md`.
    pub collector_number_lookup_index: CollectorNumberLookupIndex,
    /// Card indices that have a populated record in `cards.bin`, excluding unindexed/gap slots
    /// inside family spans.
    pub present_cards: RoaringBitmap,
    pub effects_body: Arc<Bytes>,
    /// Precomputed `(id_gd, normalized search keys)` per locale (including localized keyword
    /// expansions when `keywords.json` is bound), used by `bitmap_for_effect_text` & `bitmap_for_free_text`.
    pub effect_keys_by_locale: BTreeMap<String, Vec<(u32, Vec<String>)>>,
    /// Canonical expanded `search_key` per `(id_gd, locale)` for phase-2 multi-fragment phrase checks.
    pub effect_expanded_by_id_locale: BTreeMap<(u32, String), String>,
    /// Precomputed canonical keyword bitmaps (including `"ECHO"` from `EffectLine::Ec`), derived
    /// once at load time via `index_core::effect_text`.
    pub keyword_bitmaps: BTreeMap<String, RoaringBitmap>,
    /// Printed artist credit -> searchable names (`artist[]`, `/api/v2/artists`). Empty (each
    /// credit is its own name) until bound by `bind_artist_credits` at load time.
    pub artist_credits: Arc<ArtistCredits>,
}

#[derive(Debug)]
pub enum CardResolveError {
    BadRequest { message: String },
    NotFound { message: String },
}

impl UniquesIndex {
    pub fn expected_cards_len(total_bit_span: u32) -> u64 {
        total_bit_span as u64 * RECORD_SIZE as u64
    }

    pub fn index_dir(&self) -> &PathBuf {
        &self.index_dir
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn manifest(&self) -> &IndexManifest {
        &self.manifest
    }

    pub fn idgd_catalog(&self) -> &IdGdCatalog {
        &self.idgd_catalog
    }

    pub fn idgd_entry(&self, id_gd: u32) -> Option<&IdGdCatalogEntry> {
        self.idgd_by_id
            .get(&id_gd)
            .and_then(|&idx| self.idgd_catalog.entries.get(idx))
    }

    pub fn id_gd_aliases(&self) -> &IdGdAliasMap {
        &self.id_gd_aliases
    }

    pub fn resolve_id_gd(&self, id: u32) -> u32 {
        self.id_gd_aliases.resolve(id)
    }

    /// Rebuild per-locale effect-text search keys with localized keyword display expansions (e.g.
    /// `[RESUPPLY]` -> `Ravitaillez`, `[ANCHORED]` -> `Ancré`) so `effectText` and `q` match
    /// unique cards in every locale consistently with non-unique prints.
    pub fn bind_effect_text_keywords(
        &mut self,
        keywords_i18n: &BTreeMap<String, BTreeMap<String, String>>,
    ) {
        let (by_locale, expanded) =
            build_effect_text_search_keys(&self.idgd_catalog, Some(keywords_i18n));
        self.effect_keys_by_locale = by_locale;
        self.effect_expanded_by_id_locale = expanded;
    }

    fn bitmap_for_effect_text_in_locale(&self, locale: &str, term: &str) -> RoaringBitmap {
        let Some(entries) = self.effect_keys_by_locale.get(locale) else {
            return RoaringBitmap::new();
        };
        let mut out = RoaringBitmap::new();
        for (id_gd, keys) in entries {
            if keys.iter().any(|k| k.contains(term)) {
                if let Some(bmp) = self.id_gd_whole.get(id_gd) {
                    out |= bmp;
                }
            }
        }
        // Quoted multi-word phrases may span adjacent fragments (e.g., Trigger + Condition/Output
        // or consecutive effect lines). Use word-level candidates and verify on CompactCardView.
        if term.contains(' ') {
            let words: Vec<&str> = term.split_whitespace().collect();
            if words.len() >= 2 {
                let mut candidates: Option<RoaringBitmap> = None;
                for &w in &words {
                    let mut word_bmp = RoaringBitmap::new();
                    for (id_gd, keys) in entries {
                        if keys.iter().any(|k| k.contains(w)) {
                            if let Some(bmp) = self.id_gd_whole.get(id_gd) {
                                word_bmp |= bmp;
                            }
                        }
                    }
                    candidates = Some(match candidates {
                        Some(cur) => cur & word_bmp,
                        None => word_bmp,
                    });
                    if candidates.as_ref().is_some_and(RoaringBitmap::is_empty) {
                        break;
                    }
                }
                if let Some(mut cand) = candidates {
                    cand -= &out;
                    for card_index in cand.iter() {
                        if self.card_effect_text_matches_phrase(card_index, locale, term) {
                            out.insert(card_index);
                        }
                    }
                }
            }
        }
        out
    }

    fn card_effect_text_matches_phrase(&self, card_index: u32, locale: &str, phrase: &str) -> bool {
        let Some(view) = self.card_view(card_index) else {
            return false;
        };
        let mut parts: Vec<&str> = Vec::new();
        for group in [
            view.main_effect_group(0),
            view.main_effect_group(1),
            view.main_effect_group(2),
            view.echo_effect(),
        ] {
            for id in group {
                if id == 0 {
                    continue;
                }
                let resolved = self.resolve_id_gd(id as u32);
                if let Some(text) = self
                    .effect_expanded_by_id_locale
                    .get(&(resolved, locale.to_string()))
                {
                    if !text.is_empty() {
                        parts.push(text.as_str());
                    }
                }
            }
        }
        if parts.is_empty() {
            return false;
        }
        parts.join(" ").contains(phrase)
    }

    /// Unique cards whose effect fragments match every term of `query` in **one same locale**
    /// (case/accent/punctuation-insensitive via [`crate::index::text_search::SearchQuery`]).
    pub fn bitmap_for_effect_text(&self, query: &str) -> RoaringBitmap {
        let Some(parsed) = crate::index::text_search::SearchQuery::parse(query) else {
            return self.present_cards.clone();
        };
        let mut out = RoaringBitmap::new();
        for locale in self.effect_keys_by_locale.keys() {
            let mut acc: Option<RoaringBitmap> = None;
            for term in parsed.terms() {
                let term_bmp = self.bitmap_for_effect_text_in_locale(locale, term.as_str());
                acc = Some(match acc {
                    Some(cur) => cur & term_bmp,
                    None => term_bmp,
                });
                if acc.as_ref().is_some_and(RoaringBitmap::is_empty) {
                    break;
                }
            }
            if let Some(lb) = acc {
                out |= lb;
            }
        }
        out
    }

    /// Free-text `q` for `/api/v2/search`: matches if every term is found across the card's name
    /// or effect text in **one same locale**, or if `query` matches an exact reference or exact
    /// collector number.
    pub fn bitmap_for_free_text(&self, query: &str) -> RoaringBitmap {
        let mut out = index_core::build_bitmap_from_ref_strs_lenient(&self.catalog, &[query]);
        for card_index in self.resolve_card_indices_by_collector_number(query) {
            out.insert(card_index);
        }
        let Some(parsed) = crate::index::text_search::SearchQuery::parse(query) else {
            return self.present_cards.clone();
        };
        let mut locales: std::collections::BTreeSet<&str> =
            self.effect_keys_by_locale.keys().map(String::as_str).collect();
        locales.extend(self.name_search_index.locales());

        for locale in locales {
            let mut acc: Option<RoaringBitmap> = None;
            for term in parsed.terms() {
                let mut term_bmp = self
                    .name_search_index
                    .bitmap_for_locale_term(&self.catalog, locale, term.as_str());
                term_bmp |= self.bitmap_for_effect_text_in_locale(locale, term.as_str());
                acc = Some(match acc {
                    Some(cur) => cur & term_bmp,
                    None => term_bmp,
                });
                if acc.as_ref().is_some_and(RoaringBitmap::is_empty) {
                    break;
                }
            }
            if let Some(lb) = acc {
                out |= lb;
            }
        }
        out
    }

    pub fn stats_summary(&self) -> &StatsSummary {
        &self.stats_summary
    }

    pub fn factions_summary(&self) -> &FactionsSummary {
        &self.factions_summary
    }

    pub fn cards(&self) -> &[u8] {
        &self.cards
    }

    pub fn present_cards(&self) -> &RoaringBitmap {
        &self.present_cards
    }

    pub fn id_gd_whole(&self) -> &BTreeMap<u32, RoaringBitmap> {
        &self.id_gd_whole
    }

    pub fn id_gd_per_line(&self) -> &BTreeMap<(u32, EffectLine), RoaringBitmap> {
        &self.id_gd_per_line
    }

    pub fn stats(&self) -> &BTreeMap<StatField, [RoaringBitmap; 16]> {
        &self.stats
    }

    pub fn factions(&self) -> &BTreeMap<Faction, RoaringBitmap> {
        &self.factions
    }

    pub fn set_bitmaps(&self) -> &SetBitmaps {
        &self.set_bitmaps
    }

    pub fn cost_relations(&self) -> &crate::index::loader::CostRelationBitmaps {
        &self.cost_relations
    }

    pub fn subtype_bitmaps(&self) -> &BTreeMap<String, RoaringBitmap> {
        &self.subtype_bitmaps
    }

    pub fn no_effect_bitmap(&self) -> &RoaringBitmap {
        &self.no_effect_bitmap
    }

    pub fn banned(&self) -> &RoaringBitmap {
        &self.banned
    }

    pub fn errated(&self) -> &RoaringBitmap {
        &self.errated
    }

    pub fn suspended(&self) -> &RoaringBitmap {
        &self.suspended
    }

    pub fn name_search_index(&self) -> &NameSearchIndex {
        &self.name_search_index
    }

    pub fn family_lookup_index(&self) -> &FamilyLookupIndex {
        &self.family_lookup_index
    }

    pub fn family_span_groups(&self) -> &[FamilySpanGroup] {
        &self.family_span_groups
    }

    pub fn family_sort_index(&self) -> &FamilySortIndex {
        &self.family_sort_index
    }

    pub fn collector_number_lookup_index(&self) -> &CollectorNumberLookupIndex {
        &self.collector_number_lookup_index
    }

    pub fn effects_body(&self) -> &Arc<Bytes> {
        &self.effects_body
    }

    pub fn keyword_bitmaps(&self) -> &BTreeMap<String, RoaringBitmap> {
        &self.keyword_bitmaps
    }

    #[cfg(test)]
    pub(crate) fn minimal_for_test(catalog: Catalog, built_at_secs: u64) -> Self {
        use crate::index::loader::{
            build_collector_number_lookup_index, build_family_lookup_index, build_family_sort_index,
            build_family_span_groups, build_name_search_index, build_set_bitmaps,
            CostRelationBitmaps, FactionsSummary, IndexManifest, StatsSummary,
        };
        let set_bitmaps = build_set_bitmaps(&catalog);
        let family_lookup_index = build_family_lookup_index(&catalog);
        let name_search_index = build_name_search_index(&catalog);
        let family_span_groups = build_family_span_groups(&catalog);
        let family_sort_index = build_family_sort_index(&catalog);
        let collector_number_lookup_index = build_collector_number_lookup_index(&catalog);
        let total_bit_span = catalog.total_bit_span;
        let family_count = catalog.families.len() as u64;
        Self {
            index_dir: PathBuf::from("/test"),
            manifest: IndexManifest {
                version: 1,
                set: catalog.set.clone(),
                kind: None,
                built_at_secs,
                card_count: total_bit_span,
                id_gd_count: 0,
                total_bit_span,
                family_count,
            },
            stats_summary: StatsSummary {
                version: 1,
                set: catalog.set.clone(),
                total_cards_indexed: total_bit_span,
                fields: vec![],
            },
            factions_summary: FactionsSummary {
                version: 1,
                set: catalog.set.clone(),
                total_cards_indexed: total_bit_span,
                source: String::new(),
                factions: vec![],
                unknown_count: 0,
                bitmap_dir: String::new(),
            },
            idgd_catalog: IdGdCatalog {
                set: catalog.set.clone(),
                entries: vec![],
            },
            idgd_by_id: HashMap::new(),
            id_gd_aliases: IdGdAliasMap::default(),
            catalog,
            cards: vec![],
            id_gd_whole: BTreeMap::new(),
            id_gd_per_line: BTreeMap::new(),
            stats: BTreeMap::new(),
            factions: BTreeMap::new(),
            set_bitmaps,
            cost_relations: CostRelationBitmaps::default(),
            subtype_bitmaps: BTreeMap::new(),
            no_effect_bitmap: RoaringBitmap::new(),
            banned: RoaringBitmap::new(),
            errated: RoaringBitmap::new(),
            suspended: RoaringBitmap::new(),
            name_search_index,
            family_lookup_index,
            family_span_groups,
            family_sort_index,
            collector_number_lookup_index,
            present_cards: RoaringBitmap::new(),
            effects_body: Arc::new(Bytes::from_static(b"[]")),
            effect_keys_by_locale: BTreeMap::new(),
            effect_expanded_by_id_locale: BTreeMap::new(),
            keyword_bitmaps: BTreeMap::new(),
            artist_credits: Default::default(),
        }
    }

    pub fn card_view(&self, card_index: u32) -> Option<CompactCardView<'_>> {
        CompactCardView::from_data(&self.cards, card_index)
    }

    pub fn decode_reference(&self, card_index: u32) -> anyhow::Result<String> {
        Ok(self.catalog.decode_bit(card_index)?.reference)
    }

    pub fn resolve_card_index(&self, reference: &str) -> Result<u32, CardResolveError> {
        let parsed = parse_card_reference(reference).map_err(|e| CardResolveError::BadRequest {
            message: e.to_string(),
        })?;
        self.family_lookup_index
            .resolve(&parsed)
            .map_err(|e| match e {
                FamilyResolveError::NotFound => CardResolveError::NotFound {
                    message: format!("reference not found: {}", parsed.reference()),
                },
                FamilyResolveError::Padding => CardResolveError::NotFound {
                    message: format!(
                        "reference {} falls in padding (max UniqueID {})",
                        parsed.reference(),
                        self.family_lookup_index
                            .max_unique_id(&parsed)
                            .unwrap_or(0)
                    ),
                },
            })
    }

    /// Resolves an exact `collectorNumberFormatted` string (`SET-FAMILY-U-UID`, e.g.
    /// `BTG-011-U-5`, case-insensitive) to a populated `card_index`. Uniques only — see
    /// `cli-indexer/plans/24-collector-number-ingestion.md`.
    pub fn resolve_card_index_by_collector_number(&self, s: &str) -> Result<u32, CardResolveError> {
        let norm = s.trim().to_ascii_uppercase();
        let parts: Vec<&str> = norm.split('-').collect();
        let [set_code, family_collector_number, rarity, unique_id_str] = parts.as_slice() else {
            return Err(CardResolveError::BadRequest {
                message: format!("invalid collector number '{s}': expected SET-FAMILY-U-UID"),
            });
        };
        if *rarity != "U" {
            return Err(CardResolveError::BadRequest {
                message: format!(
                    "invalid collector number '{s}': expected 'U' rarity marker (uniques only)"
                ),
            });
        }
        let unique_id: u32 = unique_id_str.parse().map_err(|_| CardResolveError::BadRequest {
            message: format!("invalid collector number '{s}': non-numeric unique id"),
        })?;
        if unique_id == 0 {
            return Err(CardResolveError::NotFound {
                message: format!("collector number {s} falls in padding"),
            });
        }

        let candidates = self
            .collector_number_lookup_index
            .resolve_all(set_code, family_collector_number, unique_id)
            .map_err(|e| match e {
                FamilyResolveError::NotFound => CardResolveError::NotFound {
                    message: format!("collector number not found: {s}"),
                },
                FamilyResolveError::Padding => CardResolveError::NotFound {
                    message: format!("collector number {s} falls in padding"),
                },
            })?;

        candidates
            .into_iter()
            .find(|&idx| self.present_cards.contains(idx))
            .ok_or_else(|| CardResolveError::NotFound {
                message: format!("collector number {s} falls in padding"),
            })
    }

    /// Resolves a full collector number (`SET-FAMILY-U-UID`) or a 2-part family collector prefix
    /// (`SET-FAMILY`, case-insensitive) to all populated matching `card_index` values across
    /// spans sharing the same `(set.code, collector_family_number)` (e.g. `CORE` + `COREKS`).
    pub fn resolve_card_indices_by_collector_number(&self, s: &str) -> Vec<u32> {
        let norm = s.trim().to_ascii_uppercase();
        let parts: Vec<&str> = norm.split('-').collect();
        match parts.as_slice() {
            [set_code, family_collector_number, "U", unique_id_str] => {
                let Ok(unique_id) = unique_id_str.parse::<u32>() else {
                    return Vec::new();
                };
                if unique_id == 0 {
                    return Vec::new();
                }
                self.collector_number_lookup_index
                    .resolve_all(set_code, family_collector_number, unique_id)
                    .map(|idxs| {
                        idxs.into_iter()
                            .filter(|&idx| self.present_cards.contains(idx))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            [set_code, family_collector_number] => {
                let Some(spans) = self
                    .collector_number_lookup_index
                    .spans(set_code, family_collector_number)
                else {
                    return Vec::new();
                };
                let mut out = Vec::new();
                for span in spans {
                    for idx in span.start_bit..span.start_bit + span.max_unique_id {
                        if self.present_cards.contains(idx) {
                            out.push(idx);
                        }
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }
}

impl Drop for UniquesIndex {
    fn drop(&mut self) {
        eprintln!(
            "UniquesIndex deallocated (built_at_secs={}, dir={})",
            self.manifest.built_at_secs,
            self.index_dir.display(),
        );
    }
}

/// Derive per-canonical-keyword bitmaps for the unique catalog once at load time (including
/// `"ECHO"` from `EffectLine::Ec`), using the shared `index_core::effect_text` parser so unique
/// and non-unique keyword filtering never drift.
pub(crate) fn build_unique_keyword_bitmaps(
    catalog: &IdGdCatalog,
    id_gd_whole: &BTreeMap<u32, RoaringBitmap>,
    id_gd_per_line: &BTreeMap<(u32, EffectLine), RoaringBitmap>,
) -> BTreeMap<String, RoaringBitmap> {
    let mut out: BTreeMap<String, RoaringBitmap> = BTreeMap::new();
    let mut echo = RoaringBitmap::new();
    for entry in &catalog.entries {
        if entry.ec.is_some() {
            if let Some(b) = id_gd_per_line.get(&(entry.id_gd, EffectLine::Ec)) {
                echo |= b;
            }
        }
        let Some(en) = entry.translations.get("en_US").map(|t| t.text.as_str()) else {
            continue;
        };
        let Some(whole) = id_gd_whole.get(&entry.id_gd) else {
            continue;
        };
        let mut kws = std::collections::BTreeSet::new();
        index_core::effect_text::extract_canonical_keywords(en, &mut kws);
        for kw in kws {
            out.entry(kw)
                .and_modify(|bmp| *bmp |= whole)
                .or_insert_with(|| whole.clone());
        }
    }
    if !echo.is_empty() {
        out.insert("ECHO".to_string(), echo);
    }
    out
}

/// Precompute normalized effect-text search keys per locale and `id_gd`, including localized
/// keyword expansions when `keywords_i18n` (`nonunique/keywords.json`) is available. Keyword
/// fallback translations for locales missing from `entry.translations` are placed strictly in
/// their own locale bucket so cross-locale queries never match.
#[allow(clippy::type_complexity)]
pub(crate) fn build_effect_text_search_keys(
    catalog: &IdGdCatalog,
    keywords_i18n: Option<&BTreeMap<String, BTreeMap<String, String>>>,
) -> (
    BTreeMap<String, Vec<(u32, Vec<String>)>>,
    BTreeMap<(u32, String), String>,
) {
    let mut by_locale: BTreeMap<String, Vec<(u32, Vec<String>)>> = BTreeMap::new();
    let mut expanded_map: BTreeMap<(u32, String), String> = BTreeMap::new();

    for entry in &catalog.entries {
        let mut per_loc: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (locale, t) in &entry.translations {
            let raw = t.text.trim();
            if raw.is_empty() || index_core::effect_text::is_empty_sentinel(raw) {
                continue;
            }
            let raw_key = crate::index::text_search::search_key(raw);
            if !raw_key.is_empty() {
                let list = per_loc.entry(locale.clone()).or_default();
                if !list.contains(&raw_key) {
                    list.push(raw_key.clone());
                }
            }
            if let Some(kw_map) = keywords_i18n {
                let expanded = index_core::effect_text::expand_keyword_tokens(raw, locale, kw_map);
                let exp_key = crate::index::text_search::search_key(&expanded);
                if !exp_key.is_empty() {
                    expanded_map.insert((entry.id_gd, locale.clone()), exp_key.clone());
                    let list = per_loc.entry(locale.clone()).or_default();
                    if !list.contains(&exp_key) {
                        list.push(exp_key);
                    }
                }
                for token in index_core::effect_text::extract_bracket_tokens(raw) {
                    let norm = token.trim().replace(' ', "_");
                    if let Some(by_kw_loc) = kw_map.get(token).or_else(|| kw_map.get(norm.as_str())) {
                        for (kw_loc, disp) in by_kw_loc {
                            if entry.translations.contains_key(kw_loc) {
                                continue;
                            }
                            let kw_key = crate::index::text_search::search_key(disp);
                            if !kw_key.is_empty() {
                                expanded_map
                                    .entry((entry.id_gd, kw_loc.clone()))
                                    .or_insert_with(|| kw_key.clone());
                                let list = per_loc.entry(kw_loc.clone()).or_default();
                                if !list.contains(&kw_key) {
                                    list.push(kw_key);
                                }
                            }
                        }
                    }
                }
            } else if !raw_key.is_empty() {
                expanded_map.insert((entry.id_gd, locale.clone()), raw_key);
            }
        }
        for (locale, keys) in per_loc {
            if !keys.is_empty() {
                by_locale.entry(locale).or_default().push((entry.id_gd, keys));
            }
        }
    }
    (by_locale, expanded_map)
}
