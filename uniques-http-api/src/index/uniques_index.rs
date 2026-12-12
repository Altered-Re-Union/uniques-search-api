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
use index_core::path::{parse_card_reference, split_collector_faction};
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
    /// Unique collector-number (`SET-FAMILY` -> spans) lookup index.
    pub collector_number_lookup_index: CollectorNumberLookupIndex,
    /// Card indices that have a populated record in `cards.bin`, excluding unindexed/gap slots
    /// inside family spans.
    pub present_cards: RoaringBitmap,
    pub effects_body: Arc<Bytes>,
    /// Precomputed `(id_gd, normalized search keys)` per locale (including localized keyword
    /// expansions when `keywords.json` is bound), used by `bitmap_for_effect_text` & `bitmap_for_free_text`.
    pub effect_keys_by_locale: BTreeMap<String, Vec<(u32, Vec<String>)>>,
    /// Canonical expanded `search_key` per `locale -> id_gd` for phase-2 multi-fragment phrase checks.
    pub effect_expanded_by_id_locale: BTreeMap<String, HashMap<u32, String>>,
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

    fn effect_keys_bitmap(
        entries: &[(u32, Vec<String>)],
        whole: &BTreeMap<u32, RoaringBitmap>,
        needle: &str,
    ) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        for (id_gd, keys) in entries {
            if keys.iter().any(|k| k.contains(needle)) {
                if let Some(bmp) = whole.get(id_gd) {
                    out |= bmp;
                }
            }
        }
        out
    }

    fn intersect_terms_in_locale<'a>(
        terms: impl IntoIterator<Item = &'a str>,
        initial_scope: Option<&RoaringBitmap>,
        mut term_bitmap: impl FnMut(&str, Option<&RoaringBitmap>) -> RoaringBitmap,
    ) -> Option<RoaringBitmap> {
        let mut acc: Option<RoaringBitmap> = initial_scope.cloned();
        let mut saw_term = false;
        for term in terms {
            saw_term = true;
            let bmp = term_bitmap(term, acc.as_ref());
            acc = Some(match acc {
                Some(cur) => cur & bmp,
                None => bmp,
            });
            if acc.as_ref().is_some_and(RoaringBitmap::is_empty) {
                break;
            }
        }
        if saw_term {
            acc
        } else {
            None
        }
    }

    fn fragment_matches_right_boundary(text: &str, right: &str) -> bool {
        text.starts_with(right)
            || (right.starts_with(text) && right.as_bytes().get(text.len()) == Some(&b' '))
    }

    fn bitmap_for_effect_text_in_locale(
        &self,
        locale: &str,
        term: &str,
        scope: Option<&RoaringBitmap>,
    ) -> RoaringBitmap {
        if scope.is_some_and(RoaringBitmap::is_empty) {
            return RoaringBitmap::new();
        }
        let Some(entries) = self.effect_keys_by_locale.get(locale) else {
            return RoaringBitmap::new();
        };
        let mut out = Self::effect_keys_bitmap(entries, &self.id_gd_whole, term);
        if let Some(s) = scope {
            out &= s;
        }
        // Quoted multi-word phrases may span adjacent fragments (e.g., Trigger + Condition/Output
        // or consecutive effect lines). Pre-prune to cards owning a fragment pair whose text can
        // cross at least one space boundary of `term`, then verify on CompactCardView without
        // per-card heap allocations.
        if term.contains(' ') {
            if let Some(expanded_by_id) = self.effect_expanded_by_id_locale.get(locale) {
                let mut boundary_cand = RoaringBitmap::new();
                for (sp, _) in term.match_indices(' ') {
                    let left = &term[..sp];
                    let right = &term[sp + 1..];
                    if left.is_empty() || right.is_empty() {
                        continue;
                    }
                    let mut left_bmp = RoaringBitmap::new();
                    for (id_gd, text) in expanded_by_id {
                        if !text.is_empty() && text.ends_with(left) {
                            if let Some(bmp) = self.id_gd_whole.get(id_gd) {
                                left_bmp |= bmp;
                            }
                        }
                    }
                    if let Some(s) = scope {
                        left_bmp &= s;
                    }
                    if left_bmp.is_empty() {
                        continue;
                    }
                    let mut right_bmp = RoaringBitmap::new();
                    for (id_gd, text) in expanded_by_id {
                        if !text.is_empty() && Self::fragment_matches_right_boundary(text, right) {
                            if let Some(bmp) = self.id_gd_whole.get(id_gd) {
                                right_bmp |= bmp;
                            }
                        }
                    }
                    left_bmp &= right_bmp;
                    boundary_cand |= left_bmp;
                }
                boundary_cand -= &out;
                if !boundary_cand.is_empty() {
                    let words: Vec<&str> = term.split_whitespace().collect();
                    if words.len() >= 3 {
                        for w in words {
                            let mut w_bmp = RoaringBitmap::new();
                            for (id_gd, text) in expanded_by_id {
                                if text.contains(w) {
                                    if let Some(bmp) = self.id_gd_whole.get(id_gd) {
                                        w_bmp |= bmp;
                                    }
                                }
                            }
                            boundary_cand &= w_bmp;
                            if boundary_cand.is_empty() {
                                break;
                            }
                        }
                    }
                }
                if !boundary_cand.is_empty() {
                    let mut scratch = String::new();
                    for card_index in boundary_cand.iter() {
                        if self.card_effect_text_matches_phrase(
                            card_index,
                            expanded_by_id,
                            term,
                            &mut scratch,
                        ) {
                            out.insert(card_index);
                        }
                    }
                }
            }
        }
        out
    }

    fn card_effect_text_matches_phrase(
        &self,
        card_index: u32,
        expanded_by_id: &HashMap<u32, String>,
        phrase: &str,
        buf: &mut String,
    ) -> bool {
        let Some(view) = self.card_view(card_index) else {
            return false;
        };
        buf.clear();
        for group in [
            view.main_effect_group(0),
            view.main_effect_group(1),
            view.main_effect_group(2),
            view.main_effect_group(3),
            view.echo_effect(),
        ] {
            for id in group {
                if id == 0 {
                    continue;
                }
                let resolved = self.resolve_id_gd(id as u32);
                if let Some(text) = expanded_by_id.get(&resolved) {
                    if !text.is_empty() {
                        if !buf.is_empty() {
                            buf.push(' ');
                        }
                        buf.push_str(text);
                    }
                }
            }
        }
        !buf.is_empty() && buf.contains(phrase)
    }

    /// Order single-word terms ahead of multi-word quoted phrases so cheap bitmap intersections
    /// narrow the scope before any phase-2 cross-fragment phrase verification.
    fn ordered_terms(terms: &[String]) -> Vec<&str> {
        let mut single = Vec::with_capacity(terms.len());
        let mut phrases = Vec::new();
        for t in terms {
            if t.contains(' ') {
                phrases.push(t.as_str());
            } else {
                single.push(t.as_str());
            }
        }
        single.extend(phrases);
        single
    }

    /// Unique cards whose effect fragments match every term of `query` in **one same locale**
    /// (case/accent/punctuation-insensitive via [`crate::index::text_search::SearchQuery`]).
    pub fn bitmap_for_effect_text(&self, query: &str) -> RoaringBitmap {
        self.bitmap_for_effect_text_in(query, None)
    }

    /// Scoped variant of [`Self::bitmap_for_effect_text`]: restricts matching and phase-2 phrase
    /// verification to `scope` when provided, short-circuiting immediately on an empty scope.
    pub fn bitmap_for_effect_text_in(
        &self,
        query: &str,
        scope: Option<&RoaringBitmap>,
    ) -> RoaringBitmap {
        if scope.is_some_and(RoaringBitmap::is_empty) {
            return RoaringBitmap::new();
        }
        let Some(parsed) = crate::index::text_search::SearchQuery::parse(query) else {
            return scope.cloned().unwrap_or_else(|| self.present_cards.clone());
        };
        let terms = Self::ordered_terms(parsed.terms());
        let mut out = RoaringBitmap::new();
        for locale in self.effect_keys_by_locale.keys() {
            if let Some(lb) = Self::intersect_terms_in_locale(
                terms.iter().copied(),
                scope,
                |term, cur_scope| self.bitmap_for_effect_text_in_locale(locale, term, cur_scope),
            ) {
                out |= lb;
            }
        }
        out
    }

    /// Free-text `q` for `/api/v2/search`: matches if every term is found across the card's name
    /// or effect text in **one same locale**, or if `query` matches an exact reference or exact
    /// collector number.
    pub fn bitmap_for_free_text(&self, query: &str) -> RoaringBitmap {
        self.bitmap_for_free_text_in(query, None)
    }

    /// Scoped variant of [`Self::bitmap_for_free_text`]: restricts matching and phase-2 phrase
    /// verification to `scope` when provided, short-circuiting immediately on an empty scope.
    pub fn bitmap_for_free_text_in(
        &self,
        query: &str,
        scope: Option<&RoaringBitmap>,
    ) -> RoaringBitmap {
        if scope.is_some_and(RoaringBitmap::is_empty) {
            return RoaringBitmap::new();
        }
        let norm_ref = query.trim().to_ascii_uppercase();
        let mut out = index_core::build_bitmap_from_ref_strs_lenient(&self.catalog, &[norm_ref.as_str()]);
        for card_index in self.resolve_card_indices_by_collector_number(query) {
            out.insert(card_index);
        }
        if let Some(s) = scope {
            out &= s;
        }
        let Some(parsed) = crate::index::text_search::SearchQuery::parse(query) else {
            return scope.cloned().unwrap_or_else(|| self.present_cards.clone());
        };
        let terms = Self::ordered_terms(parsed.terms());
        let mut locales: std::collections::BTreeSet<&str> =
            self.effect_keys_by_locale.keys().map(String::as_str).collect();
        locales.extend(self.name_search_index.locales());

        for locale in locales {
            if let Some(lb) = Self::intersect_terms_in_locale(
                terms.iter().copied(),
                scope,
                |term, cur_scope| {
                    let mut term_bmp = self
                        .name_search_index
                        .bitmap_for_locale_term(&self.catalog, locale, term);
                    if let Some(s) = cur_scope {
                        term_bmp &= s;
                        let remaining = s - &term_bmp;
                        if !remaining.is_empty() {
                            term_bmp |=
                                self.bitmap_for_effect_text_in_locale(locale, term, Some(&remaining));
                        }
                    } else {
                        term_bmp |= self.bitmap_for_effect_text_in_locale(locale, term, None);
                    }
                    term_bmp
                },
            ) {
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
        let norm = reference.trim().to_ascii_uppercase();
        let parsed = parse_card_reference(&norm).map_err(|e| CardResolveError::BadRequest {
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

    /// Resolves an exact collector number (`SET-FAMILY-U-UID`, e.g. `BTG-011-U-5`, or the code
    /// as printed on the card, with the faction: `ROC-AX-106-U-5`; case-insensitive) to a
    /// populated `card_index` in the unique catalog.
    pub fn resolve_card_index_by_collector_number(&self, s: &str) -> Result<u32, CardResolveError> {
        let (norm, faction) = normalize_collector_number(s);
        let parts: Vec<&str> = norm.split('-').collect();
        let [set_code, family_collector_number, rarity, unique_id_str] = parts.as_slice() else {
            return Err(CardResolveError::BadRequest {
                message: format!(
                    "invalid collector number '{s}': expected SET-FAMILY-U-UID or SET-FACTION-FAMILY-U-UID"
                ),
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
            .resolve_all_in_faction(set_code, faction.as_deref(), family_collector_number, unique_id)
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
    /// The printed forms with the faction (`ROC-AX-106-U-5`, `ROC-AX-106`) are accepted too and
    /// only match families of that faction.
    pub fn resolve_card_indices_by_collector_number(&self, s: &str) -> Vec<u32> {
        let (norm, faction) = normalize_collector_number(s);
        let faction = faction.as_deref();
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
                    .resolve_all_in_faction(set_code, faction, family_collector_number, unique_id)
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
                    if faction.is_some_and(|f| !span.faction.eq_ignore_ascii_case(f)) {
                        continue;
                    }
                    out.extend(
                        self.present_cards
                            .range(span.start_bit..span.start_bit + span.max_unique_id),
                    );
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

/// Uppercased, trimmed collector number with a printed faction segment removed
/// (`ROC-AX-106-U-5` → `ROC-106-U-5`, `Some("AX")`).
fn normalize_collector_number(s: &str) -> (String, Option<String>) {
    let norm = s.trim().to_ascii_uppercase();
    match split_collector_faction(&norm) {
        Some((stripped, faction)) => (stripped, Some(faction)),
        None => (norm, None),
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
    BTreeMap<String, HashMap<u32, String>>,
) {
    let mut by_locale: BTreeMap<String, Vec<(u32, Vec<String>)>> = BTreeMap::new();
    let mut expanded_map: BTreeMap<String, HashMap<u32, String>> = BTreeMap::new();

    for entry in &catalog.entries {
        let mut per_loc: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (locale, t) in &entry.translations {
            let raw = t.text.trim();
            if raw.is_empty() || index_core::effect_text::is_empty_sentinel(raw) {
                continue;
            }
            if let Some(kw_map) = keywords_i18n {
                let expanded = index_core::effect_text::expand_keyword_tokens(raw, locale, kw_map);
                let exp_key = crate::index::text_search::search_key(&expanded);
                if !exp_key.is_empty() {
                    expanded_map
                        .entry(locale.clone())
                        .or_default()
                        .insert(entry.id_gd, exp_key.clone());
                    let list = per_loc.entry(locale.clone()).or_default();
                    if !list.contains(&exp_key) {
                        list.push(exp_key);
                    }
                }
                for token in index_core::effect_text::extract_bracket_tokens(raw) {
                    if let Some((by_kw_loc, append_param)) =
                        index_core::effect_text::resolve_keyword_translations(token, kw_map)
                    {
                        for (kw_loc, disp) in by_kw_loc {
                            if entry.translations.contains_key(kw_loc) {
                                continue;
                            }
                            let rendered = match append_param.as_deref() {
                                Some(p) => format!("{disp} {p}"),
                                None => disp.clone(),
                            };
                            let kw_key = crate::index::text_search::search_key(&rendered);
                            if !kw_key.is_empty() {
                                let loc_map = expanded_map.entry(kw_loc.clone()).or_default();
                                loc_map
                                    .entry(entry.id_gd)
                                    .and_modify(|existing| {
                                        if !existing.split(' ').any(|part| part == kw_key)
                                            && !existing.contains(&kw_key)
                                        {
                                            existing.push(' ');
                                            existing.push_str(&kw_key);
                                        }
                                    })
                                    .or_insert_with(|| kw_key.clone());
                                let list = per_loc.entry(kw_loc.clone()).or_default();
                                if !list.contains(&kw_key) {
                                    list.push(kw_key);
                                }
                            }
                        }
                    }
                }
            } else {
                let raw_key = crate::index::text_search::search_key(raw);
                if !raw_key.is_empty() {
                    expanded_map
                        .entry(locale.clone())
                        .or_default()
                        .insert(entry.id_gd, raw_key.clone());
                    let list = per_loc.entry(locale.clone()).or_default();
                    if !list.contains(&raw_key) {
                        list.push(raw_key);
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use index_core::card::LocaleText;
    use index_core::compact::{encode_record, CompactCardFields};

    fn idgd_entry(id_gd: u32, element_type: &str, en: &str) -> IdGdCatalogEntry {
        IdGdCatalogEntry {
            id_gd,
            card_count: 1,
            bitmap_bytes: 1,
            bitmap_file: format!("{id_gd}.roar"),
            element_type: element_type.to_string(),
            translations: BTreeMap::from([(
                "en_US".to_string(),
                LocaleText {
                    locale: "en_US".to_string(),
                    text: en.to_string(),
                },
            )]),
            m1: None,
            m2: None,
            m3: None,
            m4: None,
            ec: None,
            is_main: true,
            is_echo: false,
            duplicated_id_gd: vec![],
        }
    }

    #[test]
    fn scoped_cross_fragment_phrase_search_handles_2_and_3_fragments() {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![],
            total_bit_span: 2,
        };
        let mut idx = UniquesIndex::minimal_for_test(catalog, 1);
        idx.idgd_catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![
                idgd_entry(1, "TRIGGER", "When played"),
                idgd_entry(2, "CONDITION", "if you"),
                idgd_entry(3, "OUTPUT", "draw a card"),
            ],
        };
        idx.idgd_by_id = HashMap::from([(1, 0), (2, 1), (3, 2)]);
        idx.id_gd_whole = BTreeMap::from([
            (1, RoaringBitmap::from_iter([0, 1])),
            (2, RoaringBitmap::from_iter([0, 1])),
            (3, RoaringBitmap::from_iter([0, 1])),
        ]);
        // Card 0 has fragments in order 1 -> 2 -> 3 ("when played if you draw a card").
        // Card 1 has fragments in reversed order 3 -> 2 -> 1 ("draw a card if you when played").
        let f0 = CompactCardFields {
            faction_code: 1,
            main_cost: 0,
            recall_cost: 0,
            mountain_power: 0,
            ocean_power: 0,
            forest_power: 0,
            main_effect: [[1, 2, 3], [0, 0, 0], [0, 0, 0], [0, 0, 0]],
            echo_effect: [0, 0, 0],
        };
        let f1 = CompactCardFields {
            faction_code: 1,
            main_cost: 0,
            recall_cost: 0,
            mountain_power: 0,
            ocean_power: 0,
            forest_power: 0,
            main_effect: [[3, 2, 1], [0, 0, 0], [0, 0, 0], [0, 0, 0]],
            echo_effect: [0, 0, 0],
        };
        idx.cards.extend_from_slice(&encode_record(&f0));
        idx.cards.extend_from_slice(&encode_record(&f1));
        idx.present_cards = RoaringBitmap::from_iter([0, 1]);

        let (by_locale, expanded) = build_effect_text_search_keys(&idx.idgd_catalog, None);
        idx.effect_keys_by_locale = by_locale;
        idx.effect_expanded_by_id_locale = expanded;

        // 2-fragment boundary phrase.
        assert_eq!(
            idx.bitmap_for_effect_text("\"played if\""),
            RoaringBitmap::from_iter([0])
        );
        // 3-fragment spanning phrase.
        assert_eq!(
            idx.bitmap_for_effect_text("\"played if you draw\""),
            RoaringBitmap::from_iter([0])
        );
        // Empty scope short-circuits immediately.
        assert!(idx
            .bitmap_for_effect_text_in("\"played if\"", Some(&RoaringBitmap::new()))
            .is_empty());
        // Narrow scope excluding card 0 returns empty.
        assert!(idx
            .bitmap_for_effect_text_in("\"played if\"", Some(&RoaringBitmap::from_iter([1])))
            .is_empty());
    }

    #[test]
    fn fallback_keyword_expansion_keeps_all_tokens_and_uses_suffix_fallback() {
        let catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![idgd_entry(
                10,
                "OUTPUT",
                "Gain [FLEETING] and [TOUGH_PER_P_1].",
            )],
        };
        let kw_map = BTreeMap::from([
            (
                "FLEETING".to_string(),
                BTreeMap::from([
                    ("en_US".to_string(), "Fleeting".to_string()),
                    ("fr_FR".to_string(), "Fugace".to_string()),
                ]),
            ),
            (
                "TOUGH_1".to_string(),
                BTreeMap::from([
                    ("en_US".to_string(), "Tough 1".to_string()),
                    ("fr_FR".to_string(), "Coriace 1".to_string()),
                ]),
            ),
        ]);
        let (_by_loc, expanded) = build_effect_text_search_keys(&catalog, Some(&kw_map));
        let fr = expanded.get("fr_FR").and_then(|m| m.get(&10)).unwrap();
        assert!(fr.contains("fugace"), "fr={fr}");
        assert!(fr.contains("coriace 1"), "fr={fr}");
    }

    #[test]
    fn expanded_keywords_do_not_index_raw_low_suffix_or_cross_locale_codes() {
        let mut entry = idgd_entry(20, "OUTPUT", "You may [RESUPPLY_LOW].");
        entry.translations.insert(
            "fr_FR".to_string(),
            LocaleText {
                locale: "fr_FR".to_string(),
                text: "Vous pouvez [RESUPPLY_LOW].".to_string(),
            },
        );
        let catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![entry],
        };
        let kw_map = BTreeMap::from([(
            "RESUPPLY_LOW".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Resupply".to_string()),
                ("fr_FR".to_string(), "Ravitaillez".to_string()),
            ]),
        )]);
        let (by_loc, _) = build_effect_text_search_keys(&catalog, Some(&kw_map));
        let en_keys = &by_loc.get("en_US").unwrap()[0].1;
        let fr_keys = &by_loc.get("fr_FR").unwrap()[0].1;

        assert!(en_keys.iter().any(|k| k.contains("resupply")));
        assert!(
            en_keys.iter().all(|k| !k.contains("low")),
            "raw _LOW token suffix must not pollute EN search keys: {en_keys:?}"
        );
        assert!(fr_keys.iter().any(|k| k.contains("ravitaillez")));
        assert!(
            fr_keys.iter().all(|k| !k.contains("resupply") && !k.contains("low")),
            "raw EN keyword code must not pollute FR search keys: {fr_keys:?}"
        );
    }
}
