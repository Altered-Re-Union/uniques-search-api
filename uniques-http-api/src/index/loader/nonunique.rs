//! Loader and queryable in-memory index for non-unique cards (`<out>/nonunique/`).
//!
//! Reads the bitmap index + compact records emitted by `index_core::nonunique::build_nonunique_index`
//! plus optional rich metadata (`prints.json`, `card_types.json`, `keywords/`, `cost_relations/`,
//! `has_no_effect.roar`) so unified search (`/api/v2/search`) and `/api/v2/card/{reference}` can
//! filter, sort, and serialize non-unique prints alongside uniques with zero disk I/O per request.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{bail, Result};
use index_core::artist_credits::{normalize_wanted_artists, ArtistCredits};
use index_core::family_catalog::FamilyCatalogEntry;
use index_core::nonunique::{
    CompactNonUniqueFields, CompactNonUniqueView, NonUniqueCatalog, NonUniqueIdGdCatalog,
    NonUniqueIdGdEntry, NonUniqueManifest, NonUniquePrintMeta, RECORD_SIZE,
};
use roaring::RoaringBitmap;

use super::storage::{read_json, read_roar, IndexStorage};
use super::{faction_sort_rank, normalize_name_for_search, set_release_rank};
use crate::index::text_search::{search_key, SearchQuery};

const VALUE_BUCKETS: usize = 16;
const STAT_NAMES: [&str; 5] = [
    "main_cost",
    "recall_cost",
    "mountain_power",
    "ocean_power",
    "forest_power",
];
const FACTION_CODES: [&str; 7] = ["AX", "BR", "LY", "MU", "OR", "YZ", "NE"];

#[derive(Debug, Clone, Default)]
pub struct NonUniqueCostRelationBitmaps {
    pub equal: RoaringBitmap,
    pub main_higher: RoaringBitmap,
    pub recall_higher: RoaringBitmap,
}

pub type NonUniqueEffectLine = index_core::nonunique::NonUniqueLineKey;

#[derive(Debug, Clone, Default)]
pub struct NonUniqueSortIndex {
    pub set_date_asc: Vec<u32>,
    pub set_date_desc: Vec<u32>,
    pub collector_asc: Vec<u32>,
    pub reference_asc: Vec<u32>,
    pub name_asc_by_locale: BTreeMap<String, Vec<u32>>,
}

#[derive(Debug, Clone)]
pub struct NonUniqueQueryIndex {
    pub catalog: NonUniqueCatalog,
    cards: Vec<u8>,
    pub faction: BTreeMap<String, RoaringBitmap>,
    pub rarity: BTreeMap<String, RoaringBitmap>,
    pub product: BTreeMap<String, RoaringBitmap>,
    pub serialized: Option<RoaringBitmap>,
    pub stats: BTreeMap<String, BTreeMap<u8, RoaringBitmap>>,
    /// Per-stat bitmap of prints where the stat is missing (`None` / N/A, e.g. Heroes, Spells,
    /// Landmarks) so numeric stat sorts push NULLS LAST cleanly.
    pub stat_missing: BTreeMap<String, RoaringBitmap>,
    pub set: BTreeMap<String, RoaringBitmap>,
    pub card_type: BTreeMap<String, RoaringBitmap>,
    pub subtype: BTreeMap<String, RoaringBitmap>,
    pub keywords: BTreeMap<String, RoaringBitmap>,
    pub has_no_effect: RoaringBitmap,
    /// Prints whose product letter isn't `B` but that count as the `standard` variation (base
    /// version of a card that has no `B` print, see `index_core::variation_overrides`).
    pub standard_variation_overrides: RoaringBitmap,
    pub cost_relations: NonUniqueCostRelationBitmaps,
    pub family: BTreeMap<String, RoaringBitmap>,
    pub banned: RoaringBitmap,
    pub errated: RoaringBitmap,
    pub suspended: RoaringBitmap,
    /// Full per-print rich metadata (`prints[print_index]`), when `prints.json` is present.
    pub prints: Vec<NonUniquePrintMeta>,
    /// `CardTypeReference` -> localized names (`{"en_US": "Hero", "fr_FR": "Héros", ...}`).
    pub card_types_i18n: BTreeMap<String, BTreeMap<String, String>>,
    /// Reference (uppercased & exact-case insensitive) -> `print_index`.
    pub ref_lookup: HashMap<String, u32>,
    /// Normalized collector number keys (e.g. `BTG-001-C`, `SDU-001-C-EN`, `SDU-001-C`, `BTG-001`)
    /// -> matching `print_index` list.
    pub collector_lookup: HashMap<String, Vec<u32>>,
    /// Effect text per locale for each print, as [`search_key`]s (text search).
    pub effect_search_keys: Vec<BTreeMap<String, String>>,
    /// Normalized localized names per print, used for name sorting (populated via `bind_families`).
    pub normalized_names: Vec<BTreeMap<String, String>>,
    /// Localized names per print, as [`search_key`]s (text search; populated via `bind_families`).
    pub name_search_keys: Vec<BTreeMap<String, String>>,
    /// Pre-sorted `print_index` vectors for global sorting & pagination.
    pub sort_index: NonUniqueSortIndex,
    /// Printed artist credit -> searchable names, shared with the unique index (see
    /// `bind_artist_credits`).
    pub artist_credits: Arc<ArtistCredits>,
    /// Positive `idGd` fragments referenced by non-unique prints (`nonunique/idgd_catalog.json`).
    pub idgd_catalog: Vec<NonUniqueIdGdEntry>,
    pub idgd_by_id: BTreeMap<u32, usize>,
    pub id_gd_whole: BTreeMap<u32, RoaringBitmap>,
    pub id_gd_per_line: BTreeMap<(u32, NonUniqueEffectLine), RoaringBitmap>,
    /// Highest 1-based main effect line number seen across non-unique prints (at least 3).
    pub max_main_lines: u8,
    /// Unix epoch timestamp from `nonunique/manifest.json` (`0` when absent on legacy builds).
    pub built_at_secs: u64,
    /// Localized subtype names (`nonunique/subtypes.json`: `subtype_ref -> locale -> text`).
    pub subtypes_i18n: BTreeMap<String, BTreeMap<String, String>>,
    /// Localized keyword display texts (`nonunique/keywords.json`: `keyword_ref -> locale -> text`).
    pub keywords_i18n: BTreeMap<String, BTreeMap<String, String>>,
}

impl NonUniqueQueryIndex {
    #[cfg(test)]
    pub fn minimal_for_test(catalog: NonUniqueCatalog) -> Self {
        Self {
            catalog,
            cards: Vec::new(),
            faction: Default::default(),
            rarity: Default::default(),
            product: Default::default(),
            serialized: None,
            stats: Default::default(),
            stat_missing: Default::default(),
            set: Default::default(),
            card_type: Default::default(),
            subtype: Default::default(),
            keywords: Default::default(),
            has_no_effect: RoaringBitmap::new(),
            standard_variation_overrides: RoaringBitmap::new(),
            cost_relations: Default::default(),
            family: Default::default(),
            banned: RoaringBitmap::new(),
            errated: RoaringBitmap::new(),
            suspended: RoaringBitmap::new(),
            prints: Vec::new(),
            card_types_i18n: Default::default(),
            ref_lookup: Default::default(),
            collector_lookup: Default::default(),
            effect_search_keys: Vec::new(),
            normalized_names: Vec::new(),
            name_search_keys: Vec::new(),
            sort_index: Default::default(),
            artist_credits: Default::default(),
            idgd_catalog: Vec::new(),
            idgd_by_id: Default::default(),
            id_gd_whole: Default::default(),
            id_gd_per_line: Default::default(),
            max_main_lines: 3,
            built_at_secs: 0,
            subtypes_i18n: Default::default(),
            keywords_i18n: Default::default(),
        }
    }

    pub fn fields_for(&self, print_index: u32) -> Option<CompactNonUniqueFields> {
        CompactNonUniqueView::from_data(&self.cards, print_index).map(|v| v.fields())
    }

    pub fn print_for(&self, print_index: u32) -> Option<&NonUniquePrintMeta> {
        self.prints.get(print_index as usize)
    }

    pub fn reference_for(&self, print_index: u32) -> Option<&str> {
        self.catalog.reference_for_index(print_index)
    }

    pub fn total(&self) -> u32 {
        self.catalog.total_cards()
    }

    /// Prints of the `standard` variation: product `B`, plus the listed exceptions (base version
    /// of a card printed only as `P`), minus serialized prints.
    pub fn variation_standard(&self) -> RoaringBitmap {
        let mut out = self.product.get("B").cloned().unwrap_or_default();
        out |= &self.standard_variation_overrides;
        if let Some(serialized) = &self.serialized {
            out -= serialized;
        }
        out
    }

    /// Prints of the `alt-art` variation: product `A`, minus the `standard` exceptions and
    /// serialized prints.
    pub fn variation_alt_art(&self) -> RoaringBitmap {
        let mut out =
            self.product.get("A").cloned().unwrap_or_default() - &self.standard_variation_overrides;
        if let Some(serialized) = &self.serialized {
            out -= serialized;
        }
        out
    }

    /// Prints of the `promo` variation: product `P`, minus the `standard` exceptions and
    /// serialized prints (collector-booster serialized cards carry `product == "P"`).
    pub fn variation_promo(&self) -> RoaringBitmap {
        let mut out =
            self.product.get("P").cloned().unwrap_or_default() - &self.standard_variation_overrides;
        if let Some(serialized) = &self.serialized {
            out -= serialized;
        }
        out
    }

    /// Prints matching one of `artists` (case-insensitive, trimmed): one of the searchable names
    /// of the print's credit (its members for a team credit such as `"A - B"`), or the printed
    /// credit itself. See [`ArtistCredits::credit_matches`].
    pub fn bitmap_for_artists(&self, artists: &[String]) -> RoaringBitmap {
        let wanted = normalize_wanted_artists(artists);
        self.bitmap_where(|i| {
            self.prints
                .get(i)
                .is_some_and(|p| self.artist_credits.credit_matches(&p.artist, &wanted))
        })
    }

    /// Prints with at least one power (forest, mountain, ocean) equal to 0. Prints without powers
    /// (Heroes, Spells, ...) never match.
    pub fn bitmap_for_zero_power(&self) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        for stat in ["forest_power", "mountain_power", "ocean_power"] {
            if let Some(zero) = self.stats.get(stat).and_then(|b| b.get(&0)) {
                out |= zero;
            }
        }
        out
    }

    /// Prints whose faction isn't the one in their reference: the `R2` rares
    /// (`ALT_CORE_B_AX_04_R2` is a Bravos card).
    pub fn bitmap_for_out_of_faction(&self) -> RoaringBitmap {
        self.bitmap_where(|i| {
            self.prints.get(i).is_some_and(|p| {
                p.reference
                    .split('_')
                    .nth(3)
                    .is_some_and(|code| !code.eq_ignore_ascii_case(&p.faction))
            })
        })
    }

    pub fn resolve_reference(&self, reference: &str) -> Option<u32> {
        self.ref_lookup
            .get(&reference.trim().to_ascii_uppercase())
            .copied()
    }

    /// Recompute localized names and `NonUniqueSortIndex` once `FamilyCatalog` is attached.
    pub fn bind_families(&mut self, families: &BTreeMap<i64, FamilyCatalogEntry>) {
        let total = self.total() as usize;
        let mut norm_names = Vec::with_capacity(total);
        let mut search_keys = Vec::with_capacity(total);

        for i in 0..total {
            let mut per_loc = BTreeMap::new();
            let mut keys_per_loc = BTreeMap::new();
            if let Some(meta) = self.prints.get(i) {
                if let Some(fam) = families.get(&meta.card_family_id) {
                    for (loc, raw) in &fam.name {
                        per_loc.insert(loc.clone(), normalize_name_for_search(raw));
                        keys_per_loc.insert(loc.clone(), search_key(raw));
                    }
                }
            }
            norm_names.push(per_loc);
            search_keys.push(keys_per_loc);
        }

        self.normalized_names = norm_names;
        self.name_search_keys = search_keys;
        self.sort_index =
            build_nonunique_sort_index(&self.catalog, &self.prints, &self.normalized_names, families);
    }

    /// Prints whose effect text, in at least one locale, contains every term of `query` (see
    /// [`SearchQuery`]). A query with nothing searchable in it matches every print.
    pub fn bitmap_for_effect_contains(&self, query: &str) -> RoaringBitmap {
        let Some(q) = SearchQuery::parse(query) else {
            return self.all_prints();
        };
        self.bitmap_where(|i| {
            self.effect_search_keys
                .get(i)
                .is_some_and(|per_loc| per_loc.values().any(|key| q.matches(key)))
        })
    }

    /// Prints whose name, in at least one locale, contains every term of `query`, or whose
    /// reference / collector number contains `query`. A query with nothing searchable in it
    /// matches every print.
    pub fn bitmap_for_name_or_ident(&self, query: &str) -> RoaringBitmap {
        let Some(q) = SearchQuery::parse(query) else {
            return self.all_prints();
        };
        let ident = IdentNeedle::new(query);
        self.bitmap_where(|i| {
            self.name_search_keys
                .get(i)
                .is_some_and(|per_loc| per_loc.values().any(|key| q.matches(key)))
                || self.ident_matches(i, &ident)
        })
    }

    /// Free-text `q`: prints where every term of `query` is found in the name or effect text of
    /// one same locale (terms may be split between name and effect), or whose reference /
    /// collector number contains `query`. A query with nothing searchable in it matches every
    /// print.
    pub fn bitmap_for_free_text(&self, query: &str) -> RoaringBitmap {
        let Some(q) = SearchQuery::parse(query) else {
            return self.all_prints();
        };
        let ident = IdentNeedle::new(query);
        let empty = BTreeMap::new();
        self.bitmap_where(|i| {
            let names = self.name_search_keys.get(i).unwrap_or(&empty);
            let effects = self.effect_search_keys.get(i).unwrap_or(&empty);
            let text_matches = names.keys().chain(effects.keys()).any(|loc| {
                let name = names.get(loc).map_or("", String::as_str);
                let effect = effects.get(loc).map_or("", String::as_str);
                q.matches_any_field(&[name, effect])
            });
            text_matches || self.ident_matches(i, &ident)
        })
    }

    /// Reference or collector number contains the needle (lowercased, as `normalize_name_for_search`).
    fn ident_matches(&self, i: usize, ident: &IdentNeedle) -> bool {
        let needle = ident.needle.as_str();
        if needle.is_empty() {
            return false;
        }
        let ref_matches = self
            .catalog
            .reference_for_index(i as u32)
            .is_some_and(|r| r.to_ascii_lowercase().contains(needle));
        let col_matches = self
            .prints
            .get(i)
            .and_then(|p| p.collector_number.as_deref())
            .is_some_and(|c| {
                let c = c.to_ascii_lowercase();
                c.contains(needle)
                    || ident.without_faction.as_deref().is_some_and(|n| c.contains(n))
            });
        ref_matches || col_matches
    }

    pub fn all_prints(&self) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        out.insert_range(0..self.total());
        out
    }

    /// Derive distinct card types per raw non-unique `idGd` directly from loaded bitmaps so
    /// prebuilt indexes without persisted `card_types` still report exact card types.
    pub fn derive_card_types_by_idgd(&self) -> BTreeMap<u32, Vec<String>> {
        let mut nu_card_types = BTreeMap::new();
        if self.card_type.is_empty() {
            return nu_card_types;
        }
        for (&raw_id, id_bmp) in &self.id_gd_whole {
            let types: Vec<String> = self
                .card_type
                .iter()
                .filter(|(_, ct_bmp)| !id_bmp.is_disjoint(ct_bmp))
                .map(|(ct, _)| ct.clone())
                .collect();
            if !types.is_empty() {
                nu_card_types.insert(raw_id, types);
            }
        }
        nu_card_types
    }

    /// Resolve a set reference or display code (`CORE`, `BTG`, etc.) to a bitmap of prints.
    pub fn set_bitmap_for_code(&self, code: &str) -> RoaringBitmap {
        let upper = code.to_ascii_uppercase();
        if let Some(bmp) = self.set.get(code).or_else(|| self.set.get(upper.as_str())) {
            return bmp.clone();
        }
        let mut combined = RoaringBitmap::new();
        let mut matched_set_bitmap = false;
        for set_ref in index_core::set_code::references_for_display_code(&upper) {
            if let Some(bmp) = self.set.get(set_ref) {
                combined |= bmp;
                matched_set_bitmap = true;
            }
        }
        if !matched_set_bitmap {
            // Fallback scan of print metadata when display code aliases are outside KNOWN_SETS.
            for (idx, meta) in self.prints.iter().enumerate() {
                if meta.set.eq_ignore_ascii_case(&upper)
                    || meta
                        .set_code
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case(&upper))
                {
                    combined.insert(idx as u32);
                }
            }
        }
        combined
    }

    fn bitmap_where(&self, mut pred: impl FnMut(usize) -> bool) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        for i in 0..(self.total() as usize) {
            if pred(i) {
                out.insert(i as u32);
            }
        }
        out
    }
}

pub fn load_nonunique_index(storage: &impl IndexStorage) -> Result<Option<NonUniqueQueryIndex>> {
    if !storage.has_file("nonunique/catalog.json") {
        return Ok(None);
    }
    let catalog: NonUniqueCatalog = read_json(storage, "nonunique/catalog.json")?;
    let built_at_secs = if storage.has_file("nonunique/manifest.json") {
        let manifest: NonUniqueManifest = read_json(storage, "nonunique/manifest.json")?;
        manifest.built_at_secs
    } else {
        0
    };
    let cards = storage.take_bytes("nonunique/cards.bin")?;
    let expected_cards_len = catalog.total_cards() as u64 * RECORD_SIZE as u64;
    if cards.len() as u64 != expected_cards_len {
        bail!(
            "nonunique/cards.bin size mismatch: expected {expected_cards_len} bytes ({} * {RECORD_SIZE}), got {}",
            catalog.total_cards(),
            cards.len()
        );
    }

    let faction = load_named_bitmap_list(storage, "nonunique/factions", &FACTION_CODES)?;
    let rarity = load_named_bitmap_list(storage, "nonunique/rarity", &["C", "R", "E", "U"])?;
    let product = load_named_bitmap_list(storage, "nonunique/product", &["B", "A", "P"])?;

    let serialized_rel = "nonunique/serialized.roar";
    let serialized = storage
        .has_file(serialized_rel)
        .then(|| read_roar(storage, serialized_rel))
        .transpose()?;

    let mut stats = BTreeMap::new();
    for stat in STAT_NAMES {
        let mut buckets = BTreeMap::new();
        for value in 0..VALUE_BUCKETS as u8 {
            let rel = format!("nonunique/stats/{stat}/{value:02}.roar");
            if storage.has_file(&rel) {
                buckets.insert(value, read_roar(storage, &rel)?);
            }
        }
        stats.insert(stat.to_string(), buckets);
    }

    let set = load_indexed_bitmaps(storage, "nonunique/set")?;
    let card_type = load_indexed_bitmaps(storage, "nonunique/type")?;
    let subtype = load_indexed_bitmaps(storage, "nonunique/subtype")?;
    let keywords = load_indexed_bitmaps(storage, "nonunique/keywords")?;
    let family = load_indexed_bitmaps(storage, "nonunique/family")?;

    let banned = load_optional_bitmap(storage, "nonunique/status/banned.roar")?;
    let errated = load_optional_bitmap(storage, "nonunique/status/errated.roar")?;
    let suspended = load_optional_bitmap(storage, "nonunique/status/suspended.roar")?;
    let has_no_effect = load_optional_bitmap(storage, "nonunique/has_no_effect.roar")?;

    let effect_text: Vec<BTreeMap<String, String>> = if storage.has_file("nonunique/effect_text.json")
    {
        read_json(storage, "nonunique/effect_text.json")?
    } else {
        Vec::new()
    };

    let prints: Vec<NonUniquePrintMeta> = if storage.has_file("nonunique/prints.json") {
        read_json(storage, "nonunique/prints.json")?
    } else {
        Vec::new()
    };

    let card_types_i18n: BTreeMap<String, BTreeMap<String, String>> =
        if storage.has_file("nonunique/card_types.json") {
            read_json(storage, "nonunique/card_types.json")?
        } else {
            BTreeMap::new()
        };

    let total = catalog.total_cards();
    let mut all_prints = RoaringBitmap::new();
    all_prints.insert_range(0..total);

    let cost_relations = if storage.has_file("nonunique/cost_relations/equal.roar")
        || storage.has_file("nonunique/cost_relations/main_higher.roar")
        || storage.has_file("nonunique/cost_relations/recall_higher.roar")
    {
        NonUniqueCostRelationBitmaps {
            equal: load_optional_bitmap(storage, "nonunique/cost_relations/equal.roar")?,
            main_higher: load_optional_bitmap(storage, "nonunique/cost_relations/main_higher.roar")?,
            recall_higher: load_optional_bitmap(
                storage,
                "nonunique/cost_relations/recall_higher.roar",
            )?,
        }
    } else {
        derive_cost_relations(&prints)
    };

    let stat_missing = compute_stat_missing(&all_prints, &stats, &prints);

    let mut ref_lookup = HashMap::with_capacity(total as usize);
    for idx in 0..total {
        if let Some(reference) = catalog.reference_for_index(idx) {
            ref_lookup.insert(reference.to_ascii_uppercase(), idx);
        }
    }

    let collector_lookup = build_collector_lookup(&prints);

    let standard_variation_overrides: RoaringBitmap =
        index_core::variation_overrides::standard_variation_overrides()
            .iter()
            .filter_map(|reference| ref_lookup.get(reference).copied())
            .collect();

    let effect_search_keys: Vec<BTreeMap<String, String>> = effect_text
        .iter()
        .map(|per_loc| {
            per_loc
                .iter()
                .map(|(loc, text)| (loc.clone(), search_key(text)))
                .collect()
        })
        .collect();

    let empty_families = BTreeMap::new();
    let normalized_names = vec![BTreeMap::new(); total as usize];
    let name_search_keys = vec![BTreeMap::new(); total as usize];
    let sort_index =
        build_nonunique_sort_index(&catalog, &prints, &normalized_names, &empty_families);

    let idgd_catalog_file: NonUniqueIdGdCatalog = if storage.has_file("nonunique/idgd_catalog.json") {
        read_json(storage, "nonunique/idgd_catalog.json")?
    } else {
        NonUniqueIdGdCatalog::default()
    };
    let idgd_catalog = idgd_catalog_file.entries;
    let mut idgd_by_id = BTreeMap::new();
    let mut id_gd_whole = BTreeMap::new();
    let mut id_gd_per_line = BTreeMap::new();
    let mut max_main_lines: u8 = 3;

    for (idx, entry) in idgd_catalog.iter().enumerate() {
        idgd_by_id.insert(entry.id_gd, idx);
        let whole_rel = format!("nonunique/id_gd/{}.roar", entry.id_gd);
        if storage.has_file(&whole_rel) {
            let bmp = read_roar(storage, &whole_rel)?;
            if !bmp.is_empty() {
                id_gd_whole.insert(entry.id_gd, bmp);
            }
        }
        for &line in &entry.main_lines {
            if line > max_main_lines {
                max_main_lines = line;
            }
            let line_key = NonUniqueEffectLine::Main(line);
            let rel = format!("nonunique/id_gd/{}_{}.roar", entry.id_gd, line_key.suffix());
            if storage.has_file(&rel) {
                let bmp = read_roar(storage, &rel)?;
                if !bmp.is_empty() {
                    id_gd_per_line.insert((entry.id_gd, line_key), bmp);
                }
            }
        }
        if entry.is_echo {
            let line_key = NonUniqueEffectLine::Echo;
            let rel = format!("nonunique/id_gd/{}_{}.roar", entry.id_gd, line_key.suffix());
            if storage.has_file(&rel) {
                let bmp = read_roar(storage, &rel)?;
                if !bmp.is_empty() {
                    id_gd_per_line.insert((entry.id_gd, line_key), bmp);
                }
            }
        }
    }

    let subtypes_i18n: BTreeMap<String, BTreeMap<String, String>> =
        if storage.has_file("nonunique/subtypes.json") {
            read_json(storage, "nonunique/subtypes.json")?
        } else {
            BTreeMap::new()
        };

    let keywords_i18n: BTreeMap<String, BTreeMap<String, String>> =
        if storage.has_file("nonunique/keywords.json") {
            read_json(storage, "nonunique/keywords.json")?
        } else {
            BTreeMap::new()
        };

    Ok(Some(NonUniqueQueryIndex {
        catalog,
        cards,
        faction,
        rarity,
        product,
        serialized,
        stats,
        stat_missing,
        set,
        card_type,
        subtype,
        keywords,
        has_no_effect,
        standard_variation_overrides,
        cost_relations,
        family,
        banned,
        errated,
        suspended,
        prints,
        card_types_i18n,
        ref_lookup,
        collector_lookup,
        effect_search_keys,
        normalized_names,
        name_search_keys,
        sort_index,
        artist_credits: Default::default(),
        idgd_catalog,
        idgd_by_id,
        id_gd_whole,
        id_gd_per_line,
        max_main_lines,
        built_at_secs,
        subtypes_i18n,
        keywords_i18n,
    }))
}

fn derive_cost_relations(prints: &[NonUniquePrintMeta]) -> NonUniqueCostRelationBitmaps {
    let mut rel = NonUniqueCostRelationBitmaps::default();
    for (idx, meta) in prints.iter().enumerate() {
        if let (Some(mc), Some(rc)) = (meta.main_cost, meta.recall_cost) {
            let i = idx as u32;
            match mc.cmp(&rc) {
                std::cmp::Ordering::Equal => {
                    rel.equal.insert(i);
                }
                std::cmp::Ordering::Greater => {
                    rel.main_higher.insert(i);
                }
                std::cmp::Ordering::Less => {
                    rel.recall_higher.insert(i);
                }
            }
        }
    }
    rel
}

fn compute_stat_missing(
    all_prints: &RoaringBitmap,
    stats: &BTreeMap<String, BTreeMap<u8, RoaringBitmap>>,
    prints: &[NonUniquePrintMeta],
) -> BTreeMap<String, RoaringBitmap> {
    let mut missing = BTreeMap::new();
    for stat in STAT_NAMES {
        let bmp = if prints.len() as u32 == all_prints.len() as u32 && !prints.is_empty() {
            let mut m = RoaringBitmap::new();
            for (idx, meta) in prints.iter().enumerate() {
                let in_bucket = |v: Option<u8>| v.is_some_and(|x| (x as usize) < VALUE_BUCKETS);
                let present = match stat {
                    "main_cost" => in_bucket(meta.main_cost),
                    "recall_cost" => in_bucket(meta.recall_cost),
                    "mountain_power" => in_bucket(meta.mountain_power),
                    "ocean_power" => in_bucket(meta.ocean_power),
                    "forest_power" => in_bucket(meta.forest_power),
                    _ => false,
                };
                if !present {
                    m.insert(idx as u32);
                }
            }
            m
        } else {
            let mut present = RoaringBitmap::new();
            if let Some(buckets) = stats.get(stat) {
                for b in buckets.values() {
                    present |= b;
                }
            }
            all_prints - present
        };
        missing.insert(stat.to_string(), bmp);
    }
    missing
}

/// Lowercased reference / collector-number needle, plus its form without the faction segment
/// printed on cards (`roc-ax-106-c` → `roc-106-c`), which the indexed collector numbers may lack.
struct IdentNeedle {
    needle: String,
    without_faction: Option<String>,
}

impl IdentNeedle {
    fn new(query: &str) -> Self {
        let needle = normalize_name_for_search(query.trim());
        let without_faction = index_core::path::split_collector_faction(&needle).map(|(n, _)| n);
        Self {
            needle,
            without_faction,
        }
    }
}

fn insert_collector_key(map: &mut HashMap<String, Vec<u32>>, key: String, print_index: u32) {
    let list = map.entry(key).or_default();
    if !list.contains(&print_index) {
        list.push(print_index);
    }
}

fn index_collector_base_keys(map: &mut HashMap<String, Vec<u32>>, code: &str, print_index: u32) {
    // Strip rarity / card-type suffix: Common, Rare, Out-of-faction Rare (-F), Exalted (-E),
    // Unique (-U), Hero (-H), Token (-T).
    for rar in ["-C", "-R", "-F", "-E", "-U", "-H", "-T"] {
        if let Some(base) = code.strip_suffix(rar) {
            insert_collector_key(map, base.to_string(), print_index);
            // For 5-segment promo/alt codes (e.g. `ROC-A-075-H-EN` -> base `ROC-A-075`,
            // `WCS26-S-010-T-EN` -> base `WCS26-S-010`), also index `<SET>-<NUM>` (`ROC-075`).
            let parts: Vec<&str> = base.split('-').collect();
            if parts.len() == 3
                && !parts[2].is_empty()
                && parts[2].bytes().all(|b| b.is_ascii_digit())
            {
                insert_collector_key(map, format!("{}-{}", parts[0], parts[2]), print_index);
            }
        }
    }
}

fn build_collector_lookup(prints: &[NonUniquePrintMeta]) -> HashMap<String, Vec<u32>> {
    let mut map: HashMap<String, Vec<u32>> = HashMap::new();
    for (idx, meta) in prints.iter().enumerate() {
        let Some(raw) = meta.collector_number.as_deref() else {
            continue;
        };
        let norm = raw.trim().to_ascii_uppercase();
        if norm.is_empty() {
            continue;
        }
        let i = idx as u32;
        insert_collector_key(&mut map, norm.clone(), i);

        // Strip locale suffix (e.g. `TBF-045-F-EN` -> `TBF-045-F`, `ROC-A-075-H-EN` -> `ROC-A-075-H`).
        for suffix in ["-EN", "-FR", "-ES", "-DE", "-IT"] {
            if let Some(prefix) = norm.strip_suffix(suffix) {
                insert_collector_key(&mut map, prefix.to_string(), i);
                index_collector_base_keys(&mut map, prefix, i);
            }
        }
        // Also handle locale-less collector numbers (`BTG-001-H` -> `BTG-001`).
        index_collector_base_keys(&mut map, &norm, i);
    }
    map
}

/// Extract the numeric collector sequence from a formatted collector number, supporting both
/// standard 4-segment (`BTG-011-C-EN`, `TBF-045-F-EN`) and 5-segment promo/alt codes
/// (`ROC-A-075-H-EN`, `WCS26-S-010-T-EN`) by taking the first purely numeric dash-segment after
/// the set code.
pub(crate) fn parse_collector_number(raw: Option<&str>) -> u32 {
    raw.and_then(|s| {
        s.split('-').skip(1).find_map(|seg| {
            (!seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
                .then(|| seg.parse::<u32>().ok())
                .flatten()
        })
    })
    .unwrap_or(u32::MAX)
}

fn build_nonunique_sort_index(
    catalog: &NonUniqueCatalog,
    prints: &[NonUniquePrintMeta],
    normalized_names: &[BTreeMap<String, String>],
    families: &BTreeMap<i64, FamilyCatalogEntry>,
) -> NonUniqueSortIndex {
    let total = catalog.total_cards() as usize;
    if total == 0 {
        return NonUniqueSortIndex::default();
    }

    let print_ref = |i: usize| catalog.reference_for_index(i as u32).unwrap_or("");
    let print_set = |i: usize| prints.get(i).map(|p| p.set.as_str()).unwrap_or("");
    let print_set_code = |i: usize| {
        prints
            .get(i)
            .and_then(|p| p.set_code.as_deref().or(Some(p.set.as_str())))
            .unwrap_or("")
    };
    let print_faction = |i: usize| prints.get(i).map(|p| p.faction.as_str()).unwrap_or("");
    let print_col_num = |i: usize| {
        parse_collector_number(prints.get(i).and_then(|p| p.collector_number.as_deref()))
    };

    let mut indices: Vec<u32> = (0..total as u32).collect();

    indices.sort_by(|&a, &b| {
        let ia = a as usize;
        let ib = b as usize;
        (
            set_release_rank(print_set(ia)),
            faction_sort_rank(print_faction(ia)),
            print_col_num(ia),
            print_ref(ia),
        )
            .cmp(&(
                set_release_rank(print_set(ib)),
                faction_sort_rank(print_faction(ib)),
                print_col_num(ib),
                print_ref(ib),
            ))
    });
    let set_date_asc = indices.clone();

    indices.sort_by(|&a, &b| {
        let ia = a as usize;
        let ib = b as usize;
        (
            Reverse(set_release_rank(print_set(ia))),
            faction_sort_rank(print_faction(ia)),
            print_col_num(ia),
            print_ref(ia),
        )
            .cmp(&(
                Reverse(set_release_rank(print_set(ib))),
                faction_sort_rank(print_faction(ib)),
                print_col_num(ib),
                print_ref(ib),
            ))
    });
    let set_date_desc = indices.clone();

    indices.sort_by(|&a, &b| {
        let ia = a as usize;
        let ib = b as usize;
        (
            print_set_code(ia),
            print_col_num(ia),
            set_release_rank(print_set(ia)),
            print_ref(ia),
        )
            .cmp(&(
                print_set_code(ib),
                print_col_num(ib),
                set_release_rank(print_set(ib)),
                print_ref(ib),
            ))
    });
    let collector_asc = indices.clone();

    indices.sort_by(|&a, &b| print_ref(a as usize).cmp(print_ref(b as usize)));
    let reference_asc = indices.clone();

    let mut locales = BTreeSet::new();
    locales.insert("en_US".to_string());
    for fam in families.values() {
        for loc in fam.name.keys() {
            locales.insert(loc.clone());
        }
    }

    let mut name_asc_by_locale = BTreeMap::new();
    for locale in locales {
        let mut loc_indices: Vec<u32> = (0..total as u32).collect();
        let names_for_locale: Vec<&str> = (0..total)
            .map(|i| {
                normalized_names
                    .get(i)
                    .and_then(|m| {
                        m.get(&locale)
                            .or_else(|| m.get("en_US"))
                            .or_else(|| m.values().next())
                    })
                    .map(String::as_str)
                    .unwrap_or_else(|| print_ref(i))
            })
            .collect();
        loc_indices.sort_by(|&a, &b| {
            let ia = a as usize;
            let ib = b as usize;
            (
                names_for_locale[ia],
                set_release_rank(print_set(ia)),
                print_ref(ia),
            )
                .cmp(&(
                    names_for_locale[ib],
                    set_release_rank(print_set(ib)),
                    print_ref(ib),
                ))
        });
        name_asc_by_locale.insert(locale, loc_indices);
    }

    NonUniqueSortIndex {
        set_date_asc,
        set_date_desc,
        collector_asc,
        reference_asc,
        name_asc_by_locale,
    }
}

fn load_named_bitmap_list(
    storage: &impl IndexStorage,
    dir_rel: &str,
    codes: &[&str],
) -> Result<BTreeMap<String, RoaringBitmap>> {
    let mut out = BTreeMap::new();
    for code in codes {
        let rel = format!("{dir_rel}/{code}.roar");
        if storage.has_file(&rel) {
            out.insert((*code).to_string(), read_roar(storage, &rel)?);
        }
    }
    Ok(out)
}

fn load_indexed_bitmaps(
    storage: &impl IndexStorage,
    dir_rel: &str,
) -> Result<BTreeMap<String, RoaringBitmap>> {
    let index_rel = format!("{dir_rel}/_index.json");
    if !storage.has_file(&index_rel) {
        return Ok(BTreeMap::new());
    }
    let names: Vec<String> = read_json(storage, &index_rel)?;
    let mut out = BTreeMap::new();
    for name in names {
        let rel = format!("{dir_rel}/{name}.roar");
        if storage.has_file(&rel) {
            out.insert(name, read_roar(storage, &rel)?);
        }
    }
    Ok(out)
}

fn load_optional_bitmap(storage: &impl IndexStorage, relative_path: &str) -> Result<RoaringBitmap> {
    if !storage.has_file(relative_path) {
        return Ok(RoaringBitmap::new());
    }
    read_roar(storage, relative_path)
}
