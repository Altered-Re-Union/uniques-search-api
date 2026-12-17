use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use index_core::artist_credits::{ArtistCredits, ArtistCreditsFile, ARTIST_CREDITS_FILE};
use index_core::bitmap::EffectLine;
use index_core::idgd_collapse::IdGdAliasMap;
use index_core::catalog::Catalog;
use index_core::compact::RECORD_SIZE;
use index_core::faction_index::Faction;
use index_core::idgd_catalog::IdGdCatalog;
use index_core::path::ParsedCardPath;
use index_core::stat_index::StatField;
use roaring::RoaringBitmap;
use unicode_normalization::UnicodeNormalization;

use crate::config::{ArtistsSettings, Settings};
use crate::http::api::effects::{build_effects_list, serialize_effects_list};
use crate::http::state::AppState;
use crate::index::text_search::{search_key, SearchQuery};
use crate::index::{QuerySnapshot, UniquesIndex};

pub mod archive;
pub mod disk;
pub mod http;
pub mod nonunique;
pub mod object_store;
pub mod storage;

pub use archive::TarZstIndexStorage;
pub use disk::DiskIndexStorage;
pub use http::{load_app_state_from_http, load_index_from_http, HttpIndexClient};
pub use nonunique::{load_nonunique_index, NonUniqueEffectLine, NonUniqueQueryIndex};
pub use object_store::{
    load_app_state_from_object_store, load_bundle_from_object_store, load_index_from_object_store,
    ObjectStoreIndexClient,
};
pub use storage::IndexStorage;

use storage::{read_json, read_roar, read_roar_id_gd};

pub use index_core::schema::{FactionsSummary, IndexManifest, StatsSummary};
pub(crate) use index_core::set_code::set_release_rank;

pub const SET_CORE: &str = "CORE";
pub const SET_COREKS: &str = "COREKS";

#[derive(Debug, Clone)]
pub struct SetBitmaps {
    pub by_set: BTreeMap<String, RoaringBitmap>,
    /// `CORE | COREKS` when both sets exist in `by_set`; built once at load.
    pub core_and_coreks: Option<RoaringBitmap>,
}

impl SetBitmaps {
    pub fn union_requested(&self, sets: &[String]) -> RoaringBitmap {
        let has_core = sets.iter().any(|s| s == SET_CORE);
        let has_coreks = sets.iter().any(|s| s == SET_COREKS);
        let use_combined = has_core && has_coreks;

        let mut out = RoaringBitmap::new();
        if use_combined {
            if let Some(combined) = &self.core_and_coreks {
                out = combined.clone();
            } else {
                if let Some(b) = self.by_set.get(SET_CORE) {
                    out |= b.clone();
                }
                if let Some(b) = self.by_set.get(SET_COREKS) {
                    out |= b.clone();
                }
            }
        }
        for code in sets {
            if use_combined && (code == SET_CORE || code == SET_COREKS) {
                continue;
            }
            if let Some(b) = self.by_set.get(code) {
                out |= b.clone();
            }
        }
        out
    }
}

pub fn build_set_bitmaps(catalog: &Catalog) -> SetBitmaps {
    let mut by_set: BTreeMap<String, RoaringBitmap> = BTreeMap::new();
    for family in &catalog.families {
        let code = family
            .source_set
            .as_deref()
            .unwrap_or(&catalog.set)
            .to_string();
        let end = family.start_bit.saturating_add(family.max_unique_id);
        by_set
            .entry(code)
            .or_default()
            .insert_range(family.start_bit..end);
    }

    let core_and_coreks = match (by_set.get(SET_CORE), by_set.get(SET_COREKS)) {
        (Some(a), Some(b)) => Some(a.clone() | b.clone()),
        _ => None,
    };

    SetBitmaps {
        by_set,
        core_and_coreks,
    }
}

/// One bitmap per `CardSubTypeReference`, expanded from each family's bit-span — mirrors
/// `build_set_bitmaps` exactly, but a family can carry more than one subtype, so a print can end
/// up in more than one bitmap here (unlike sets, which partition the cards).
///
/// Derived entirely from `catalog.json` (`family.card_sub_types` is already there for display) —
/// no new bitmap files, no `cli-indexer` changes needed.
pub fn build_subtype_bitmaps(catalog: &Catalog) -> BTreeMap<String, RoaringBitmap> {
    let mut by_subtype: BTreeMap<String, RoaringBitmap> = BTreeMap::new();
    for family in &catalog.families {
        if family.card_sub_types.is_empty() || family.max_unique_id == 0 {
            continue;
        }
        let end = family.start_bit.saturating_add(family.max_unique_id);
        for sub_type in &family.card_sub_types {
            let key = sub_type.reference.trim().to_ascii_uppercase();
            if key.is_empty() {
                continue;
            }
            by_subtype
                .entry(key)
                .or_default()
                .insert_range(family.start_bit..end);
        }
    }
    by_subtype
}

/// `Ok(empty bitmap)` when `relative_path` isn't present — a status flag with zero matches on
/// this set, or an index built before status flags existed, are indistinguishable and both fine.
fn load_status_flag(storage: &impl IndexStorage, relative_path: &str) -> Result<RoaringBitmap> {
    if !storage.has_file(relative_path) {
        return Ok(RoaringBitmap::new());
    }
    read_roar(storage, relative_path)
}

/// Locale names per catalog family row, as [`search_key`]s keyed by locale, built once at load.
#[derive(Debug, Clone)]
pub struct NameSearchIndex {
    by_family: Vec<BTreeMap<String, String>>,
}

impl NameSearchIndex {
    pub fn by_family(&self) -> &[BTreeMap<String, String>] {
        &self.by_family
    }

    pub fn locales(&self) -> BTreeSet<&str> {
        self.by_family
            .iter()
            .flat_map(|m| m.keys().map(String::as_str))
            .collect()
    }

    /// Families whose name, in at least one locale, contains every term of `query` (see
    /// [`SearchQuery`]). A query with nothing searchable in it matches every family.
    pub fn bitmap_for_contains(&self, catalog: &Catalog, query: &str) -> RoaringBitmap {
        let parsed = SearchQuery::parse(query);
        let mut bmp = RoaringBitmap::new();
        for (family, names) in catalog.families.iter().zip(&self.by_family) {
            let matches = match &parsed {
                Some(q) => names.values().any(|name| q.matches(name)),
                None => true,
            };
            if matches {
                let end = family.start_bit.saturating_add(family.max_unique_id);
                bmp.insert_range(family.start_bit..end);
            }
        }
        bmp
    }

    /// Families whose name in `locale` contains the already-normalized `term`.
    pub fn bitmap_for_locale_term(
        &self,
        catalog: &Catalog,
        locale: &str,
        term: &str,
    ) -> RoaringBitmap {
        let mut bmp = RoaringBitmap::new();
        for (family, names) in catalog.families.iter().zip(&self.by_family) {
            if names.get(locale).is_some_and(|name| name.contains(term)) {
                let end = family.start_bit.saturating_add(family.max_unique_id);
                bmp.insert_range(family.start_bit..end);
            }
        }
        bmp
    }
}

/// Lowercase, strip combining marks, and fold non-NFD ligatures/eszett so `elementaire` matches
/// `Élémentaire` and `giesserei` matches `Gießerei`.
pub fn normalize_name_for_search(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name
        .nfd()
        .flat_map(char::to_lowercase)
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
    {
        crate::index::text_search::push_folded_char(&mut out, c);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FamilyKey {
    pub prefix: String,
    pub set: String,
    pub faction: String,
    pub family_number: String,
}

#[derive(Debug, Clone, Copy)]
pub struct FamilySpan {
    pub start_bit: u32,
    pub max_unique_id: u32,
}

#[derive(Debug, Clone)]
pub struct FamilyLookupIndex {
    by_key: HashMap<FamilyKey, FamilySpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyResolveError {
    NotFound,
    Padding,
}

impl FamilyLookupIndex {
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn max_unique_id(&self, parsed: &ParsedCardPath) -> Option<u32> {
        let key = FamilyKey {
            prefix: parsed.prefix.clone(),
            set: parsed.set.clone(),
            faction: parsed.faction.clone(),
            family_number: parsed.family_number.clone(),
        };
        self.by_key.get(&key).map(|s| s.max_unique_id)
    }

    pub fn resolve(&self, parsed: &ParsedCardPath) -> Result<u32, FamilyResolveError> {
        let key = FamilyKey {
            prefix: parsed.prefix.clone(),
            set: parsed.set.clone(),
            faction: parsed.faction.clone(),
            family_number: parsed.family_number.clone(),
        };
        let span = self.by_key.get(&key).ok_or(FamilyResolveError::NotFound)?;
        if parsed.unique_id > span.max_unique_id {
            return Err(FamilyResolveError::Padding);
        }
        Ok(span.start_bit + parsed.unique_id - 1)
    }
}

/// Precomputed contiguous `card_index` half-open range `[start, end)` for one catalog family,
/// carrying its `catalog.families` index so sorted merges avoid per-print O(F) family scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilySpanRange {
    pub family_index: usize,
    pub start: u32,
    pub end: u32,
}

/// Pre-sorted catalog family ranges built once at index load so family-level
/// sorts (`setDate`, `collector`, `reference`, `name`) paginate without scanning
/// or sorting millions of individual cards per request.
#[derive(Debug, Clone, Default)]
pub struct FamilySortIndex {
    pub set_date_asc: Vec<FamilySpanRange>,
    pub set_date_desc: Vec<FamilySpanRange>,
    pub collector_asc: Vec<FamilySpanRange>,
    pub reference_asc: Vec<FamilySpanRange>,
    pub name_asc_by_locale: BTreeMap<String, Vec<FamilySpanRange>>,
    /// Pre-normalized family names (`normalize_name_for_search`) indexed by `catalog.families`
    /// position for each locale (reused in unified `sort=name` two-way merge without per-compare
    /// NFD normalization / `String` allocation).
    pub normalized_names_by_locale: BTreeMap<String, Vec<String>>,
}

impl FamilySortIndex {
    pub fn normalized_name(&self, locale: &str, family_index: usize) -> Option<&str> {
        self.normalized_names_by_locale
            .get(locale)
            .or_else(|| self.normalized_names_by_locale.get("en_US"))
            .or_else(|| self.normalized_names_by_locale.values().next())
            .and_then(|names| names.get(family_index))
            .map(String::as_str)
    }
}

fn family_set_code<'a>(catalog: &'a Catalog, family: &'a index_core::catalog::FamilyEntry) -> &'a str {
    family.source_set.as_deref().unwrap_or(&catalog.set)
}

pub(crate) fn faction_sort_rank(faction: &str) -> (usize, &str) {
    let rank = match faction {
        "AX" => 0,
        "BR" => 1,
        "LY" => 2,
        "MU" => 3,
        "OR" => 4,
        "YZ" => 5,
        "NE" => 6,
        _ => usize::MAX,
    };
    (rank, faction)
}

fn numeric_family_num(family_number: &str) -> u32 {
    family_number.parse::<u32>().unwrap_or(u32::MAX)
}

fn family_range(family_index: usize, family: &index_core::catalog::FamilyEntry) -> FamilySpanRange {
    FamilySpanRange {
        family_index,
        start: family.start_bit,
        end: family.start_bit.saturating_add(family.max_unique_id),
    }
}

pub fn build_family_sort_index(catalog: &Catalog) -> FamilySortIndex {
    let count = catalog.families.len();
    let mut indices: Vec<usize> = (0..count).collect();

    indices.sort_by(|&a, &b| {
        let fa = &catalog.families[a];
        let fb = &catalog.families[b];
        let col_a = fa
            .collector_family_number
            .as_deref()
            .unwrap_or(&fa.family_number);
        let col_b = fb
            .collector_family_number
            .as_deref()
            .unwrap_or(&fb.family_number);
        let ka = (
            set_release_rank(family_set_code(catalog, fa)),
            faction_sort_rank(&fa.faction),
            numeric_family_num(col_a),
            fa.first_reference.as_str(),
            fa.start_bit,
        );
        let kb = (
            set_release_rank(family_set_code(catalog, fb)),
            faction_sort_rank(&fb.faction),
            numeric_family_num(col_b),
            fb.first_reference.as_str(),
            fb.start_bit,
        );
        ka.cmp(&kb)
    });
    let set_date_asc = indices
        .iter()
        .map(|&i| family_range(i, &catalog.families[i]))
        .collect();

    indices.sort_by(|&a, &b| {
        let fa = &catalog.families[a];
        let fb = &catalog.families[b];
        let col_a = fa
            .collector_family_number
            .as_deref()
            .unwrap_or(&fa.family_number);
        let col_b = fb
            .collector_family_number
            .as_deref()
            .unwrap_or(&fb.family_number);
        let ka = (
            Reverse(set_release_rank(family_set_code(catalog, fa))),
            faction_sort_rank(&fa.faction),
            numeric_family_num(col_a),
            fa.first_reference.as_str(),
            fa.start_bit,
        );
        let kb = (
            Reverse(set_release_rank(family_set_code(catalog, fb))),
            faction_sort_rank(&fb.faction),
            numeric_family_num(col_b),
            fb.first_reference.as_str(),
            fb.start_bit,
        );
        ka.cmp(&kb)
    });
    let set_date_desc = indices
        .iter()
        .map(|&i| family_range(i, &catalog.families[i]))
        .collect();

    indices.sort_by(|&a, &b| {
        let fa = &catalog.families[a];
        let fb = &catalog.families[b];
        let set_a = family_set_code(catalog, fa);
        let set_b = family_set_code(catalog, fb);
        let code_a = fa.set.code.as_deref().unwrap_or(set_a);
        let code_b = fb.set.code.as_deref().unwrap_or(set_b);
        let col_a = fa
            .collector_family_number
            .as_deref()
            .unwrap_or(&fa.family_number);
        let col_b = fb
            .collector_family_number
            .as_deref()
            .unwrap_or(&fb.family_number);
        let ka = (
            code_a,
            numeric_family_num(col_a),
            set_release_rank(set_a),
            fa.first_reference.as_str(),
            fa.start_bit,
        );
        let kb = (
            code_b,
            numeric_family_num(col_b),
            set_release_rank(set_b),
            fb.first_reference.as_str(),
            fb.start_bit,
        );
        ka.cmp(&kb)
    });
    let collector_asc = indices
        .iter()
        .map(|&i| family_range(i, &catalog.families[i]))
        .collect();

    // Sort by full `first_reference` string so the unique stream matches both
    // `NonUniqueSortIndex.reference_asc` and `compare_nu_vs_family` (including ASCII ordering
    // between `ALT_COREKS_...` and `ALT_CORE_...`).
    indices.sort_by(|&a, &b| {
        let fa = &catalog.families[a];
        let fb = &catalog.families[b];
        (fa.first_reference.as_str(), fa.start_bit)
            .cmp(&(fb.first_reference.as_str(), fb.start_bit))
    });
    let reference_asc = indices
        .iter()
        .map(|&i| family_range(i, &catalog.families[i]))
        .collect();

    let mut locales = BTreeSet::new();
    locales.insert("en_US".to_string());
    for family in &catalog.families {
        for loc in family.name.keys() {
            locales.insert(loc.clone());
        }
    }

    let mut name_asc_by_locale = BTreeMap::new();
    let mut normalized_names_by_locale = BTreeMap::new();
    for locale in locales {
        let normalized: Vec<String> = catalog
            .families
            .iter()
            .map(|f| {
                let raw = f
                    .name
                    .get(&locale)
                    .or_else(|| f.name.get("en_US"))
                    .or_else(|| f.name.values().next())
                    .map(String::as_str)
                    .unwrap_or("");
                normalize_name_for_search(raw)
            })
            .collect();

        let mut loc_indices: Vec<usize> = (0..count).collect();
        loc_indices.sort_by(|&a, &b| {
            let fa = &catalog.families[a];
            let fb = &catalog.families[b];
            (
                normalized[a].as_str(),
                set_release_rank(family_set_code(catalog, fa)),
                fa.start_bit,
            )
                .cmp(&(
                    normalized[b].as_str(),
                    set_release_rank(family_set_code(catalog, fb)),
                    fb.start_bit,
                ))
        });
        name_asc_by_locale.insert(
            locale.clone(),
            loc_indices
                .iter()
                .map(|&i| family_range(i, &catalog.families[i]))
                .collect(),
        );
        normalized_names_by_locale.insert(locale, normalized);
    }

    FamilySortIndex {
        set_date_asc,
        set_date_desc,
        collector_asc,
        reference_asc,
        name_asc_by_locale,
        normalized_names_by_locale,
    }
}

/// One logical family in merge order; CORE+COREKS rows with the same `family_id` share one range.
#[derive(Debug, Clone)]
pub struct FamilySpanGroup {
    pub family_id: String,
    pub faction: String,
    pub family_number: String,
    pub range_start: u32,
    /// Exclusive end: last row `start_bit + max_unique_id`.
    pub range_end: u32,
}

pub fn build_family_span_groups(catalog: &Catalog) -> Vec<FamilySpanGroup> {
    let mut out: Vec<FamilySpanGroup> = Vec::new();
    for family in &catalog.families {
        let end = family.start_bit.saturating_add(family.max_unique_id);
        if let Some(last) = out.last_mut() {
            if last.family_id == family.family_id && last.range_end == family.start_bit {
                last.range_end = end;
                continue;
            }
        }
        out.push(FamilySpanGroup {
            family_id: family.family_id.clone(),
            faction: family.faction.clone(),
            family_number: family.family_number.clone(),
            range_start: family.start_bit,
            range_end: end,
        });
    }
    out
}

pub fn build_family_lookup_index(catalog: &Catalog) -> FamilyLookupIndex {
    let mut by_key = HashMap::new();
    for family in &catalog.families {
        let set = family
            .source_set
            .as_deref()
            .unwrap_or(&catalog.set)
            .to_string();
        let key = FamilyKey {
            prefix: family.reference_prefix().to_string(),
            set,
            faction: family.faction.clone(),
            family_number: family.family_number.clone(),
        };
        by_key.insert(
            key,
            FamilySpan {
                start_bit: family.start_bit,
                max_unique_id: family.max_unique_id,
            },
        );
    }
    FamilyLookupIndex { by_key }
}

/// Keyed on the collector number's own `SET-FAMILY` segments (e.g. `("BTG", "011")`), which use a
/// **different** namespace than `FamilyKey`'s `(set reference, faction, family_number)` — the set
/// segment is the display `code` (`BTG`), not the internal set reference (`COREKS`), and the family
/// segment is `collector_family_number`, unrelated to `family_number`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CollectorNumberKey {
    pub set_code: String,
    pub family_collector_number: String,
}

/// One family sharing a `CollectorNumberKey`, with its faction so a printed code carrying the
/// faction (`ROC-AX-106-U-5`) can be checked against it.
#[derive(Debug, Clone)]
pub struct CollectorSpan {
    pub start_bit: u32,
    pub max_unique_id: u32,
    pub faction: String,
}

#[derive(Debug, Clone)]
pub struct CollectorNumberLookupIndex {
    by_key: HashMap<CollectorNumberKey, Vec<CollectorSpan>>,
}

impl CollectorNumberLookupIndex {
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn spans(
        &self,
        set_code: &str,
        family_collector_number: &str,
    ) -> Option<&[CollectorSpan]> {
        let key = CollectorNumberKey {
            set_code: set_code.trim().to_ascii_uppercase(),
            family_collector_number: family_collector_number.trim().to_ascii_uppercase(),
        };
        self.by_key.get(&key).map(Vec::as_slice)
    }

    pub fn resolve_all(
        &self,
        set_code: &str,
        family_collector_number: &str,
        unique_id: u32,
    ) -> Result<Vec<u32>, FamilyResolveError> {
        self.resolve_all_in_faction(set_code, None, family_collector_number, unique_id)
    }

    /// Like `resolve_all`, restricted to families of `faction` when given (case-insensitive).
    pub fn resolve_all_in_faction(
        &self,
        set_code: &str,
        faction: Option<&str>,
        family_collector_number: &str,
        unique_id: u32,
    ) -> Result<Vec<u32>, FamilyResolveError> {
        let Some(spans) = self.spans(set_code, family_collector_number) else {
            return Err(FamilyResolveError::NotFound);
        };
        let spans: Vec<&CollectorSpan> = spans
            .iter()
            .filter(|span| faction.is_none_or(|f| span.faction.eq_ignore_ascii_case(f.trim())))
            .collect();
        if spans.is_empty() {
            return Err(FamilyResolveError::NotFound);
        }
        if unique_id == 0 {
            return Err(FamilyResolveError::Padding);
        }
        let matches: Vec<u32> = spans
            .iter()
            .filter(|span| unique_id <= span.max_unique_id)
            .map(|span| span.start_bit + unique_id - 1)
            .collect();
        if matches.is_empty() {
            return Err(FamilyResolveError::Padding);
        }
        Ok(matches)
    }

    pub fn resolve(
        &self,
        set_code: &str,
        family_collector_number: &str,
        unique_id: u32,
    ) -> Result<u32, FamilyResolveError> {
        self.resolve_all(set_code, family_collector_number, unique_id)
            .map(|v| v[0])
    }
}

/// Families missing either `set.code` or `collector_family_number` (e.g. legacy indexes built
/// before collector-number ingestion) are simply absent from this index — resolution for them falls
/// through to `NotFound`, matching the `Option`-all-the-way-down tolerance the rest of this field
/// uses.
pub fn build_collector_number_lookup_index(catalog: &Catalog) -> CollectorNumberLookupIndex {
    let mut by_key: HashMap<CollectorNumberKey, Vec<CollectorSpan>> = HashMap::new();
    for family in &catalog.families {
        let (Some(set_code), Some(family_collector_number)) = (
            family.set.code.as_deref(),
            family.collector_family_number.as_deref(),
        ) else {
            continue;
        };
        let key = CollectorNumberKey {
            set_code: set_code.trim().to_ascii_uppercase(),
            family_collector_number: family_collector_number.trim().to_ascii_uppercase(),
        };
        by_key.entry(key).or_default().push(CollectorSpan {
            start_bit: family.start_bit,
            max_unique_id: family.max_unique_id,
            faction: family.faction.clone(),
        });
    }
    CollectorNumberLookupIndex { by_key }
}

pub fn build_name_search_index(catalog: &Catalog) -> NameSearchIndex {
    let by_family = catalog
        .families
        .iter()
        .map(|family| {
            family
                .name
                .iter()
                .map(|(locale, name)| (locale.clone(), search_key(name)))
                .collect()
        })
        .collect();
    NameSearchIndex { by_family }
}

/// Precomputed bitmaps comparing `MainCost` and `RecallCost` (`stats[MainCost]` vs `stats[RecallCost]`).
#[derive(Debug, Clone, Default)]
pub struct CostRelationBitmaps {
    pub equal: RoaringBitmap,
    pub main_higher: RoaringBitmap,
    pub recall_higher: RoaringBitmap,
}

/// Build cost-relation bitmaps from the 16-bucket stat bitmaps without scanning `cards.bin`.
pub fn build_cost_relation_bitmaps(
    stats: &BTreeMap<StatField, [RoaringBitmap; 16]>,
) -> CostRelationBitmaps {
    let (Some(main_by_cost), Some(recall_by_cost)) = (
        stats.get(&StatField::MainCost),
        stats.get(&StatField::RecallCost),
    ) else {
        return CostRelationBitmaps::default();
    };

    let mut out = CostRelationBitmaps::default();
    let mut recall_lt = RoaringBitmap::new();
    for m in 0..16 {
        let main_bm = &main_by_cost[m];
        if !main_bm.is_empty() {
            if !recall_by_cost[m].is_empty() {
                out.equal |= main_bm & &recall_by_cost[m];
            }
            if !recall_lt.is_empty() {
                out.main_higher |= main_bm & &recall_lt;
            }
        }
        recall_lt |= &recall_by_cost[m];
    }

    let mut main_lt = RoaringBitmap::new();
    for r in 0..16 {
        let recall_bm = &recall_by_cost[r];
        if !recall_bm.is_empty() && !main_lt.is_empty() {
            out.recall_higher |= recall_bm & &main_lt;
        }
        main_lt |= &main_by_cost[r];
    }

    out
}

/// Build bitmap of populated cards in `cards.bin` (any record with a non-zero byte),
/// excluding unindexed / gap slots inside family spans.
pub fn build_present_cards(cards: &[u8]) -> RoaringBitmap {
    let mut present = RoaringBitmap::new();
    for (idx, rec) in cards.chunks_exact(RECORD_SIZE).enumerate() {
        if rec.iter().any(|&b| b != 0) {
            present.insert(idx as u32);
        }
    }
    present
}

/// Build bitmap of populated cards with zero effects across `id_gd_whole`, `id_gd_per_line`, and `cards.bin`.
pub fn build_no_effect_bitmap(
    present_cards: &RoaringBitmap,
    cards: &[u8],
    id_gd_whole: &BTreeMap<u32, RoaringBitmap>,
    id_gd_per_line: &BTreeMap<(u32, EffectLine), RoaringBitmap>,
) -> RoaringBitmap {
    let mut has_effect = RoaringBitmap::new();
    for bm in id_gd_whole.values() {
        has_effect |= bm;
    }
    for bm in id_gd_per_line.values() {
        has_effect |= bm;
    }
    for (idx, rec) in cards.chunks_exact(RECORD_SIZE).enumerate() {
        if rec.len() > 6 && rec[6..].iter().any(|&b| b != 0) {
            has_effect.insert(idx as u32);
        }
    }

    present_cards - &has_effect
}

pub enum AnyIndexStorage {
    Disk(DiskIndexStorage),
    Archive(TarZstIndexStorage),
}

impl IndexStorage for AnyIndexStorage {
    fn source_path(&self) -> &Path {
        match self {
            Self::Disk(storage) => storage.source_path(),
            Self::Archive(storage) => storage.source_path(),
        }
    }

    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>> {
        match self {
            Self::Disk(storage) => storage.read_bytes(relative_path),
            Self::Archive(storage) => storage.read_bytes(relative_path),
        }
    }

    fn take_bytes(&self, relative_path: &str) -> Result<Vec<u8>> {
        match self {
            Self::Disk(storage) => storage.take_bytes(relative_path),
            Self::Archive(storage) => storage.take_bytes(relative_path),
        }
    }

    fn has_file(&self, relative_path: &str) -> bool {
        match self {
            Self::Disk(storage) => storage.has_file(relative_path),
            Self::Archive(storage) => storage.has_file(relative_path),
        }
    }
}

pub fn open_index_storage(path: &Path) -> Result<AnyIndexStorage> {
    if path.is_dir() {
        Ok(AnyIndexStorage::Disk(DiskIndexStorage::new(path)?))
    } else if is_tar_zst(path) {
        Ok(AnyIndexStorage::Archive(TarZstIndexStorage::open(path)?))
    } else {
        bail!(
            "INDEX_PATH must be a directory or a .tar.zst file (got {})",
            path.display()
        )
    }
}

fn is_tar_zst(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.ends_with(".tar"))
}

/// Read only `manifest.json` from a local directory or `.tar.zst` archive without
/// loading the entire archive into RAM on every hot-reload poll tick.
pub fn read_manifest_from_local_path(path: &Path) -> Result<IndexManifest> {
    if path.is_dir() {
        let manifest_path = path.join("manifest.json");
        let bytes = std::fs::read(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?;
        return serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", manifest_path.display()));
    }
    if is_tar_zst(path) {
        let bytes = TarZstIndexStorage::read_single_entry(path, "manifest.json")?;
        return serde_json::from_slice(&bytes)
            .with_context(|| format!("parse manifest.json from {}", path.display()));
    }
    bail!(
        "INDEX_PATH must be a directory or a .tar.zst file (got {})",
        path.display()
    )
}

/// Version metadata read from a `.tar.zst` archive in a single streaming pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ArchiveVersionInfo {
    pub built_at_secs: u64,
    pub has_embedded_nonunique: bool,
}

/// Read `manifest.json` and optional `nonunique/manifest.json` from a `.tar.zst` archive in one
/// streaming pass, returning `max(unique.built_at_secs, nonunique.built_at_secs)` and whether the
/// archive embeds its own `nonunique/` directory (matching `load_bundle_from_local_path`).
pub(crate) fn read_archive_version_info(path: &Path) -> Result<ArchiveVersionInfo> {
    if !is_tar_zst(path) {
        bail!(
            "INDEX_PATH must be a directory or a .tar.zst file (got {})",
            path.display()
        );
    }
    let (entries, has_catalog) = TarZstIndexStorage::read_selected_entries(
        path,
        &["manifest.json", "nonunique/manifest.json"],
        &["nonunique/catalog.json"],
    )?;
    let manifest_bytes = entries
        .get("manifest.json")
        .with_context(|| format!("missing manifest.json in archive {}", path.display()))?;
    let unique_manifest: IndexManifest = serde_json::from_slice(manifest_bytes)
        .with_context(|| format!("parse manifest.json from {}", path.display()))?;
    let nu_secs = match entries.get("nonunique/manifest.json") {
        Some(bytes) => {
            let nu_manifest: index_core::nonunique::NonUniqueManifest =
                serde_json::from_slice(bytes).with_context(|| {
                    format!("parse nonunique/manifest.json from {}", path.display())
                })?;
            nu_manifest.built_at_secs
        }
        None => 0,
    };
    Ok(ArchiveVersionInfo {
        built_at_secs: unique_manifest.built_at_secs.max(nu_secs),
        has_embedded_nonunique: has_catalog || entries.contains_key("nonunique/manifest.json"),
    })
}

/// Read optional `nonunique/manifest.json` `built_at_secs` under `dir` (`0` when absent).
pub(crate) fn read_optional_nonunique_version_from_dir(dir: &Path) -> Result<u64> {
    let manifest_path = dir.join("nonunique").join("manifest.json");
    let bytes = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("read {}", manifest_path.display())),
    };
    let manifest: index_core::nonunique::NonUniqueManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {}", manifest_path.display()))?;
    Ok(manifest.built_at_secs)
}

/// Read the effective index version (`max(unique.built_at_secs, nonunique.built_at_secs)`) from a
/// local directory or `.tar.zst` archive (including sibling `nonunique/manifest.json` when the
/// archive does not embed `nonunique/`).
pub fn read_effective_version_from_local_path(path: &Path) -> Result<u64> {
    if path.is_dir() {
        let unique_secs = read_manifest_from_local_path(path)?.built_at_secs;
        let nu_secs = read_optional_nonunique_version_from_dir(path)?;
        return Ok(unique_secs.max(nu_secs));
    }
    let info = read_archive_version_info(path)?;
    if !info.has_embedded_nonunique {
        if let Some(parent_dir) = path.parent().filter(|p| p.is_dir()) {
            let sibling_nu = read_optional_nonunique_version_from_dir(parent_dir)?;
            return Ok(info.built_at_secs.max(sibling_nu));
        }
    }
    Ok(info.built_at_secs)
}

/// Eagerly load the full index from storage into memory.
pub fn load_uniques_index_from(storage: &impl IndexStorage) -> Result<UniquesIndex> {
    let index_dir = storage.source_path().to_path_buf();

    eprintln!("loading index from {}", index_dir.display());

    let catalog: Catalog = read_json(storage, "catalog.json").with_context(|| "load catalog.json")?;
    eprintln!(
        "  catalog: {} families, total_bit_span={}",
        catalog.families.len(),
        catalog.total_bit_span
    );

    let manifest: IndexManifest = read_json(storage, "manifest.json")?;
    let idgd_catalog: IdGdCatalog = read_json(storage, "idgd_catalog.json")?;
    let stats_summary: StatsSummary = read_json(storage, "stats_summary.json")?;
    let factions_summary: FactionsSummary = read_json(storage, "factions_summary.json")?;

    let cards = storage
        .take_bytes("cards.bin")
        .with_context(|| format!("read cards.bin from {}", index_dir.display()))?;
    let expected_len = UniquesIndex::expected_cards_len(catalog.total_bit_span);
    if cards.len() as u64 != expected_len {
        bail!(
            "cards.bin size mismatch: expected {expected_len} bytes (total_bit_span {} * {RECORD_SIZE}), got {}",
            catalog.total_bit_span,
            cards.len()
        );
    }
    eprintln!("  cards.bin: {} bytes", cards.len());

    let id_gd_whole = load_id_gd_whole(storage, &idgd_catalog)?;
    eprintln!("  id_gd whole-card bitmaps: {}", id_gd_whole.len());

    let id_gd_per_line = load_id_gd_per_line(storage, &idgd_catalog)?;
    eprintln!("  id_gd per-line bitmaps: {}", id_gd_per_line.len());

    let stats = load_stats(storage, &stats_summary)?;
    eprintln!("  stats field groups: {}", stats.len());

    let factions = load_factions(storage, &factions_summary)?;
    eprintln!("  faction bitmaps: {}", factions.len());

    let set_bitmaps = build_set_bitmaps(&catalog);
    let subtype_bitmaps = build_subtype_bitmaps(&catalog);
    eprintln!("  subtype bitmaps: {} subtypes", subtype_bitmaps.len());

    let banned = load_status_flag(storage, "status/banned.roar")?;
    let errated = load_status_flag(storage, "status/errated.roar")?;
    let suspended = load_status_flag(storage, "status/suspended.roar")?;
    eprintln!(
        "  status flags: banned={} errated={} suspended={}",
        banned.len(),
        errated.len(),
        suspended.len()
    );

    eprintln!(
        "  set bitmaps: {} sets{}",
        set_bitmaps.by_set.len(),
        if set_bitmaps.core_and_coreks.is_some() {
            ", CORE+COREKS combined"
        } else {
            ""
        }
    );

    let name_search_index = build_name_search_index(&catalog);
    eprintln!(
        "  name search index: {} families",
        name_search_index.by_family().len()
    );

    let family_lookup_index = build_family_lookup_index(&catalog);
    eprintln!(
        "  family lookup index: {} families",
        family_lookup_index.len()
    );

    let family_span_groups = build_family_span_groups(&catalog);
    eprintln!(
        "  family span groups: {} ({} catalog rows)",
        family_span_groups.len(),
        catalog.families.len()
    );

    let family_sort_index = build_family_sort_index(&catalog);

    let cost_relations = build_cost_relation_bitmaps(&stats);
    let present_cards = build_present_cards(&cards);
    let no_effect_bitmap =
        build_no_effect_bitmap(&present_cards, &cards, &id_gd_whole, &id_gd_per_line);
    eprintln!(
        "  derived bitmaps: {} present_cards, {} subtypes, {} no_effect cards",
        present_cards.len(),
        subtype_bitmaps.len(),
        no_effect_bitmap.len()
    );

    let collector_number_lookup_index = build_collector_number_lookup_index(&catalog);
    eprintln!(
        "  collector number lookup index: {} families",
        collector_number_lookup_index.len()
    );

    let id_gd_aliases = IdGdAliasMap::from_catalog(&idgd_catalog);
    let (effect_keys_by_locale, effect_expanded_by_id_locale) =
        crate::index::uniques_index::build_effect_text_search_keys(&idgd_catalog, None);

    let effects_list = build_effects_list(&idgd_catalog);
    let effects_body = Arc::new(serialize_effects_list(&effects_list)?);
    eprintln!(
        "  effects list: {} triggers, {} conditions, {} outputs ({} bytes JSON)",
        effects_list.triggers.len(),
        effects_list.conditions.len(),
        effects_list.output.len(),
        effects_body.len()
    );

    eprintln!("index load complete");

    let keyword_bitmaps = crate::index::uniques_index::build_unique_keyword_bitmaps(
        &idgd_catalog,
        &id_gd_whole,
        &id_gd_per_line,
    );

    let idgd_by_id: HashMap<u32, usize> = idgd_catalog
        .entries
        .iter()
        .enumerate()
        .map(|(idx, e)| (e.id_gd, idx))
        .collect();

    Ok(UniquesIndex {
        index_dir,
        catalog,
        manifest,
        idgd_catalog,
        idgd_by_id,
        id_gd_aliases,
        stats_summary,
        factions_summary,
        cards,
        id_gd_whole,
        id_gd_per_line,
        stats,
        factions,
        set_bitmaps,
        cost_relations,
        subtype_bitmaps,
        no_effect_bitmap,
        banned,
        errated,
        suspended,
        name_search_index,
        family_lookup_index,
        family_span_groups,
        family_sort_index,
        collector_number_lookup_index,
        present_cards,
        effects_body,
        effect_keys_by_locale,
        effect_expanded_by_id_locale,
        keyword_bitmaps,
        artist_credits: Default::default(),
    })
}

/// `Ok(empty)` when this storage root has no `families.json` — older build, or nothing built via
/// the CardsData path yet.
pub fn load_family_catalog(
    storage: &impl IndexStorage,
) -> Result<BTreeMap<i64, index_core::family_catalog::FamilyCatalogEntry>> {
    if !storage.has_file("families.json") {
        return Ok(BTreeMap::new());
    }
    let catalog: index_core::family_catalog::FamilyCatalog = read_json(storage, "families.json")?;
    Ok(catalog.families.into_iter().map(|f| (f.id, f)).collect())
}

/// `Ok(None)` when this storage root has no `artist_credits.json` (index built before it existed,
/// or not from CardsData).
pub fn load_artist_credits_file(storage: &impl IndexStorage) -> Result<Option<ArtistCreditsFile>> {
    if !storage.has_file(ARTIST_CREDITS_FILE) {
        return Ok(None);
    }
    read_json(storage, ARTIST_CREDITS_FILE).map(Some)
}

/// Artist credit -> searchable names for a freshly loaded index: built from
/// `artists.cardsdata_csv_dir` when that setting is set (it wins over the index's file), else the
/// index's `artist_credits.json`, else the fallback where each credit is its own searchable name.
pub fn resolve_artist_credits(
    index_file: Option<&ArtistCreditsFile>,
    settings: &ArtistsSettings,
) -> Result<ArtistCredits> {
    if let Some(csv_dir) = settings.cardsdata_csv_dir() {
        let file = index_core::artist_credits::build_artist_credits(&csv_dir).with_context(|| {
            format!(
                "build artist credits from artists.cardsdata_csv_dir = {}",
                csv_dir.display()
            )
        })?;
        eprintln!(
            "artist credits: {} credits from {}",
            file.credits.len(),
            csv_dir.display()
        );
        return Ok(ArtistCredits::from_file(&file));
    }
    match index_file {
        Some(file) => {
            eprintln!("artist credits: {} credits from {ARTIST_CREDITS_FILE}", file.credits.len());
            Ok(ArtistCredits::from_file(file))
        }
        None => {
            eprintln!(
                "artist credits: no {ARTIST_CREDITS_FILE} in the index and no \
                 artists.cardsdata_csv_dir: each printed credit is its own artist name"
            );
            Ok(ArtistCredits::default())
        }
    }
}

/// Attach the artist credit mapping to both indexes (one shared copy).
pub fn bind_artist_credits(
    index: &mut UniquesIndex,
    nonunique: Option<&mut NonUniqueQueryIndex>,
    credits: ArtistCredits,
) {
    let credits = Arc::new(credits);
    if let Some(nu) = nonunique {
        nu.artist_credits = Arc::clone(&credits);
    }
    index.artist_credits = credits;
}

/// Full loaded index bundle: unique index + optional non-unique index + shared family catalog +
/// optional artist credit mapping.
pub struct LoadedIndexBundle {
    pub index: UniquesIndex,
    pub nonunique: Option<NonUniqueQueryIndex>,
    pub families: BTreeMap<i64, index_core::family_catalog::FamilyCatalogEntry>,
    /// `artist_credits.json`, `None` when the index has none (see [`resolve_artist_credits`]).
    pub artist_credits: Option<ArtistCreditsFile>,
}

impl LoadedIndexBundle {
    /// Resolve the artist credit mapping (see [`resolve_artist_credits`]) and attach it to the
    /// unique and non-unique indexes.
    pub fn bind_artist_credits(&mut self, settings: &ArtistsSettings) -> Result<()> {
        let credits = resolve_artist_credits(self.artist_credits.as_ref(), settings)?;
        bind_artist_credits(&mut self.index, self.nonunique.as_mut(), credits);
        Ok(())
    }
}

/// Load unique index, optional `nonunique/`, optional `families.json` and optional
/// `artist_credits.json` from any [`IndexStorage`].
pub fn load_bundle_from_storage(storage: &impl IndexStorage) -> Result<LoadedIndexBundle> {
    let index = load_uniques_index_from(storage)?;
    let nonunique = load_nonunique_index(storage)?;
    let families = load_family_catalog(storage)?;
    let artist_credits = load_artist_credits_file(storage)?;
    Ok(LoadedIndexBundle {
        index,
        nonunique,
        families,
        artist_credits,
    })
}

/// Load a full bundle from a local directory or `.tar.zst` archive, falling back to sibling
/// files next to a `.tar.zst` archive for optional `nonunique/`, `families.json`, and
/// `artist_credits.json`. Shared by startup (`load_app_state`) and hot-reload (`DiskIndexSource`).
pub fn load_bundle_from_local_path(index_path: &Path) -> Result<LoadedIndexBundle> {
    let storage = open_index_storage(index_path)?;
    let mut bundle = load_bundle_from_storage(&storage)?;
    if index_path.is_file() {
        if let Some(parent_dir) = index_path.parent().filter(|p| p.is_dir()) {
            if let Ok(disk_storage) = DiskIndexStorage::new(parent_dir) {
                if bundle.nonunique.is_none() {
                    bundle.nonunique = load_nonunique_index(&disk_storage)?;
                }
                if bundle.families.is_empty() {
                    bundle.families = load_family_catalog(&disk_storage)?;
                }
                if bundle.artist_credits.is_none() {
                    bundle.artist_credits = load_artist_credits_file(&disk_storage)?;
                }
            }
        }
    }
    Ok(bundle)
}

/// Load index and format filters; wrap in [`AppState`].
pub fn load_app_state(settings: &Settings) -> Result<AppState> {
    let bundle = match settings.index.source {
        crate::config::IndexSourceKind::Disk | crate::config::IndexSourceKind::Archive => {
            let index_path = settings.index_path()?;
            load_bundle_from_local_path(&index_path)?
        }
        crate::config::IndexSourceKind::ObjectStore => {
            bail!("load_app_state for object_store: use load_index_from_object_store in main")
        }
        crate::config::IndexSourceKind::Http => {
            bail!("load_app_state for http: use load_index_from_http in main")
        }
    };
    build_app_state(bundle, settings)
}

pub fn build_app_state(bundle: LoadedIndexBundle, settings: &Settings) -> Result<AppState> {
    let snapshot = QuerySnapshot::assemble(
        bundle,
        &settings.artists,
        settings.formats.as_ref(),
        &settings.collections,
    )?;
    Ok(AppState::new(snapshot))
}

/// Load index only (empty format catalog) for tests.
pub fn load_index(index_path: &Path) -> Result<AppState> {
    let index = load_uniques_index_from(&open_index_storage(index_path)?)?;
    Ok(AppState::new_with_index(index))
}

fn load_id_gd_whole(
    storage: &impl IndexStorage,
    catalog: &IdGdCatalog,
) -> Result<BTreeMap<u32, RoaringBitmap>> {
    let mut map = BTreeMap::new();

    for entry in &catalog.entries {
        if entry.bitmap_bytes == 0 {
            continue;
        }
        let relative_path = format!("id_gd/{}", entry.bitmap_file);
        if !storage.has_file(&relative_path) {
            continue;
        }
        let bmp = read_roar_id_gd(storage, entry.id_gd, &relative_path)?;
        if !bmp.is_empty() {
            map.insert(entry.id_gd, bmp);
        }
    }

    Ok(map)
}

fn load_id_gd_per_line(
    storage: &impl IndexStorage,
    catalog: &IdGdCatalog,
) -> Result<BTreeMap<(u32, EffectLine), RoaringBitmap>> {
    let mut map = BTreeMap::new();

    for entry in &catalog.entries {
        for line in EffectLine::ALL {
            let meta = match line {
                EffectLine::M1 => entry.m1.as_ref(),
                EffectLine::M2 => entry.m2.as_ref(),
                EffectLine::M3 => entry.m3.as_ref(),
                EffectLine::M4 => entry.m4.as_ref(),
                EffectLine::Ec => entry.ec.as_ref(),
            };
            let Some(meta) = meta else { continue };
            if meta.bitmap_bytes == 0 {
                continue;
            }
            let relative_path = format!("id_gd/{}", meta.bitmap_file);
            if !storage.has_file(&relative_path) {
                continue;
            }
            let bmp = read_roar_id_gd(storage, entry.id_gd, &relative_path)?;
            if !bmp.is_empty() {
                map.insert((entry.id_gd, line), bmp);
            }
        }
    }

    Ok(map)
}

fn stat_field_from_dir_name(name: &str) -> Option<StatField> {
    StatField::ALL.into_iter().find(|f| f.dir_name() == name)
}

fn load_stats(
    storage: &impl IndexStorage,
    summary: &StatsSummary,
) -> Result<BTreeMap<StatField, [RoaringBitmap; 16]>> {
    let mut out = BTreeMap::new();

    for field_summary in &summary.fields {
        let Some(field) = stat_field_from_dir_name(&field_summary.field) else {
            eprintln!("  warning: unknown stat field {}", field_summary.field);
            continue;
        };

        let mut buckets: [RoaringBitmap; 16] = std::array::from_fn(|_| RoaringBitmap::new());

        for (&value, &count) in &field_summary.counts {
            if count == 0 {
                continue;
            }
            if (value as usize) >= buckets.len() {
                bail!(
                    "stat field {} bucket {} out of range 0..={}",
                    field_summary.field,
                    value,
                    buckets.len() - 1
                );
            }
            let relative_path = format!("{}/{value:02}.roar", field_summary.bitmap_dir);
            if !storage.has_file(&relative_path) {
                eprintln!(
                    "  warning: missing stat bitmap {relative_path} (count={count})"
                );
                continue;
            }
            let bmp = read_roar(storage, &relative_path)?;
            buckets[value as usize] = bmp;
        }

        out.insert(field, buckets);
    }

    Ok(out)
}

fn faction_from_reference(reference: &str) -> Option<Faction> {
    Faction::ALL
        .into_iter()
        .find(|f| f.reference() == reference)
}

fn load_factions(
    storage: &impl IndexStorage,
    summary: &FactionsSummary,
) -> Result<BTreeMap<Faction, RoaringBitmap>> {
    let mut out = BTreeMap::new();

    for entry in &summary.factions {
        if entry.card_count == 0 {
            continue;
        }
        let Some(faction) = faction_from_reference(&entry.reference) else {
            eprintln!("  warning: unknown faction {}", entry.reference);
            continue;
        };
        if !storage.has_file(&entry.bitmap_file) {
            eprintln!(
                "  warning: missing faction bitmap {} (card_count={})",
                entry.bitmap_file, entry.card_count
            );
            continue;
        }
        let bmp = read_roar(storage, &entry.bitmap_file)?;
        if !bmp.is_empty() {
            out.insert(faction, bmp);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_core::catalog::{FamilyEntry, FamilySet};
    use index_core::path::parse_card_reference;

    fn test_family_entry(start_bit: u32, max_unique_id: u32) -> FamilyEntry {
        FamilyEntry {
            start_bit,
            faction: "AX".to_string(),
            family_number: "04".to_string(),
            family_id: "AX_04".to_string(),
            source_set: None,
            max_unique_id,
            card_count: max_unique_id,
            first_reference: "ALT_TEST_B_AX_04_U_1".to_string(),
            name: Default::default(),
            artist: String::new(),
            card_sub_types: vec![],
            set: FamilySet {
                reference: "TEST".to_string(),
                name: String::new(),
                code: None,
            },
            card_family_id: None,
            collector_family_number: None,
        }
    }

    #[test]
    fn family_lookup_index_has_one_entry_per_catalog_family() {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![test_family_entry(0, 3)],
            total_bit_span: 3,
        };
        let index = build_family_lookup_index(&catalog);
        assert_eq!(index.len(), 1);
        let parsed = parse_card_reference("ALT_TEST_B_AX_04_U_2").unwrap();
        assert_eq!(index.resolve(&parsed).unwrap(), 1);
    }

    #[test]
    fn family_lookup_index_rejects_padding_uid() {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![test_family_entry(10, 1)],
            total_bit_span: 11,
        };
        let index = build_family_lookup_index(&catalog);
        let parsed = parse_card_reference("ALT_TEST_B_AX_04_U_99").unwrap();
        assert_eq!(index.resolve(&parsed), Err(FamilyResolveError::Padding));
    }

    fn test_family_entry_with_set(
        start_bit: u32,
        max_unique_id: u32,
        family_id: &str,
        source_set: &str,
    ) -> FamilyEntry {
        let mut entry = test_family_entry(start_bit, max_unique_id);
        entry.family_id = family_id.to_string();
        entry.source_set = Some(source_set.to_string());
        entry
    }

    #[test]
    fn family_span_groups_merges_adjacent_core_coreks_rows() {
        let catalog = Catalog {
            set: "ALL_SETS".to_string(),
            faction_order: vec![],
            families: vec![
                test_family_entry_with_set(0, 3, "AX_04", SET_COREKS),
                test_family_entry_with_set(3, 3, "AX_04", SET_CORE),
                test_family_entry_with_set(6, 2, "AX_05", SET_COREKS),
            ],
            total_bit_span: 8,
        };
        let groups = build_family_span_groups(&catalog);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].family_id, "AX_04");
        assert_eq!(groups[0].range_start, 0);
        assert_eq!(groups[0].range_end, 6);
        assert_eq!(groups[1].family_id, "AX_05");
        assert_eq!(groups[1].range_start, 6);
        assert_eq!(groups[1].range_end, 8);

        let mut bmp = RoaringBitmap::new();
        bmp.insert(1);
        bmp.insert(4);
        assert_eq!(bmp.range_cardinality(0..6), 2);
        assert_eq!(bmp.range_cardinality(0..3), 1);
        assert_eq!(bmp.range_cardinality(3..6), 1);
    }

    #[test]
    fn normalize_name_for_search_folds_diacritics_and_lowercases() {
        assert_eq!(normalize_name_for_search("Élémentaire"), "elementaire");
        assert_eq!(normalize_name_for_search("elementaire"), "elementaire");
        assert_eq!(
            normalize_name_for_search("Élémentaire de Kélon"),
            "elementaire de kelon"
        );
    }

    #[test]
    fn set_date_sort_uses_collector_family_number_when_inverted_from_family_number() {
        let mut fam_a = test_family_entry_with_set(0, 2, "AX_01", SET_CORE);
        fam_a.family_number = "01".to_string();
        fam_a.collector_family_number = Some("020".to_string());

        let mut fam_b = test_family_entry_with_set(2, 2, "AX_02", SET_CORE);
        fam_b.family_number = "02".to_string();
        fam_b.collector_family_number = Some("005".to_string());

        let catalog = Catalog {
            set: "ALL_SETS".to_string(),
            faction_order: vec![],
            families: vec![fam_a, fam_b],
            total_bit_span: 4,
        };
        let sort = build_family_sort_index(&catalog);
        // collector_family_number 005 (start=2) must precede 020 (start=0) for both directions.
        assert_eq!(sort.set_date_asc[0].start, 2);
        assert_eq!(sort.set_date_asc[1].start, 0);
        assert_eq!(sort.set_date_desc[0].start, 2);
        assert_eq!(sort.set_date_desc[1].start, 0);
    }

    #[test]
    fn load_stats_rejects_out_of_range_bucket_without_panicking() {
        let dir = std::env::temp_dir().join(format!("load_stats_oob_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = DiskIndexStorage::new(&dir).unwrap();
        let summary = StatsSummary {
            version: 1,
            set: "TEST".to_string(),
            total_cards_indexed: 1,
            fields: vec![index_core::schema::StatFieldSummary {
                field: "main_cost".to_string(),
                element_reference: "MAIN_COST".to_string(),
                bitmap_dir: "stats/main_cost".to_string(),
                counts: BTreeMap::from([(16u8, 1u64)]),
            }],
        };
        let err = load_stats(&storage, &summary).unwrap_err();
        assert!(err.to_string().contains("out of range"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn family_sort_index_caches_normalized_names_by_locale() {
        let mut fam = test_family_entry_with_set(0, 1, "AX_01", SET_CORE);
        fam.name
            .insert("en_US".to_string(), "Kelon Elemental".to_string());
        fam.name
            .insert("fr_FR".to_string(), "Élémentaire de Kélon".to_string());
        let catalog = Catalog {
            set: "ALL_SETS".to_string(),
            faction_order: vec![],
            families: vec![fam],
            total_bit_span: 1,
        };
        let sort = build_family_sort_index(&catalog);
        assert_eq!(sort.normalized_name("en_US", 0), Some("kelon elemental"));
        assert_eq!(
            sort.normalized_name("fr_FR", 0),
            Some("elementaire de kelon")
        );
        // Unknown locale falls back to en_US.
        assert_eq!(sort.normalized_name("de_DE", 0), Some("kelon elemental"));
        assert_eq!(sort.normalized_name("en_US", 1), None);
    }
}
