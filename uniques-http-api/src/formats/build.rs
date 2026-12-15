use anyhow::{anyhow, Context, Result};
use index_core::path::parse_card_reference;
use roaring::RoaringBitmap;

use crate::index::loader::NonUniqueQueryIndex;
use crate::index::UniquesIndex;

use super::schema::{DeckFormatsFile, FormatDefinition, FormatMode, FormatsManifestEntry};

const NON_DECKABLE_CARD_TYPES: &[&str] = &[
    "TOKEN",
    "TOKEN_MANA",
    "TOKEN_LANDMARK_PERMANENT",
    "FOILER",
];

pub struct BuiltFormatBitmaps {
    pub negated: bool,
    pub unique: RoaringBitmap,
    pub nonunique: RoaringBitmap,
    pub allow_all_nonuniques: bool,
    /// Excluded non-unique prints for Include formats with `allow_all_nonuniques == true`
    /// (forbidden sets, suspended/banned family/rarity/ref patterns, non-deckable card types).
    pub nonunique_excluded: RoaringBitmap,
}

/// Match a non-unique print reference against a format ban/suspension entry using the same rules
/// as `CardsData/data/formats/formats.json` and `alteredcore-website` `format-rules.ts::listed`:
///
/// - Full `ALT_...` reference: matches exact reference or canonical booster reference
///   (`ALT_<SET>_B_<FAC>_<NUM>_<RAR>`, so alt-arts/promos of a suspended card are also excluded).
/// - Family `<FAC>_<NUM>` (e.g. `LY_29`): matches every non-unique rarity/print of that family.
/// - Family+rarity `<FAC>_<NUM>_<RAR>` (e.g. `AX_17_R1`, `OR_27_R2`, `AX_53_C`; `R` aliases `R1`):
///   matches every print of that family and normalized rarity across sets/variations.
pub(crate) fn nonunique_ref_matches_pattern(reference: &str, pattern: &str) -> bool {
    let full = reference.trim().to_ascii_uppercase();
    let e = pattern.trim().to_ascii_uppercase();
    if full.is_empty() || e.is_empty() {
        return false;
    }

    let parts: Vec<&str> = full.split('_').collect();
    let valid_prefixed = parts.len() >= 6
        && matches!(parts[0], "ALT" | "FAN")
        && !parts[4].is_empty()
        && parts[4].bytes().all(|b| b.is_ascii_digit());

    if e.starts_with("ALT_") || e.starts_with("FAN_") {
        if e == full {
            return true;
        }
        if valid_prefixed {
            let mut booster_parts = parts.clone();
            booster_parts[2] = "B";
            return booster_parts.join("_") == e;
        }
        return false;
    }

    if !valid_prefixed {
        return false;
    }
    let Ok(ref_num) = parts[4].parse::<u32>() else {
        return false;
    };
    let ref_fac = parts[3];
    let ref_rarity = if parts[5] == "R" { "R1" } else { parts[5] };

    let ep: Vec<&str> = e.split('_').collect();
    if ep.len() < 2 || ep.len() > 3 || ep[1].is_empty() || !ep[1].bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(pat_num) = ep[1].parse::<u32>() else {
        return false;
    };
    if ep[0] != ref_fac || pat_num != ref_num {
        return false;
    }
    if ep.len() == 2 {
        return true;
    }
    let pat_rarity = if ep[2] == "R" { "R1" } else { ep[2] };
    pat_rarity == ref_rarity
}

fn build_nonunique_exclusions(
    nonunique: Option<&NonUniqueQueryIndex>,
    def: &FormatDefinition,
    exclude_non_deckables: bool,
) -> RoaringBitmap {
    let Some(nu) = nonunique else {
        return RoaringBitmap::new();
    };
    let mut excluded = RoaringBitmap::new();

    for set in &def.excluded_nonunique_sets {
        let upper = set.trim().to_ascii_uppercase();
        if !upper.is_empty() {
            excluded |= nu.set_bitmap_for_code(&upper);
        }
    }

    if exclude_non_deckables {
        for ct in NON_DECKABLE_CARD_TYPES {
            if let Some(bmp) = nu.card_type.get(*ct) {
                excluded |= bmp;
            }
        }
    }

    let patterns: Vec<&str> = def
        .excluded_nonunique_refs
        .iter()
        .chain(def.excluded_nonunique_patterns.iter())
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .collect();

    if !patterns.is_empty() {
        for print_idx in 0..nu.total() {
            if excluded.contains(print_idx) {
                continue;
            }
            if let Some(reference) = nu.reference_for(print_idx) {
                if patterns
                    .iter()
                    .any(|pat| nonunique_ref_matches_pattern(reference, pat))
                {
                    excluded.insert(print_idx);
                }
            }
        }
    }

    excluded
}

fn apply_sibling_formats_defaults(
    def: &mut FormatDefinition,
    entry: &FormatsManifestEntry,
    deck_formats: Option<&DeckFormatsFile>,
) {
    let Some(deck_formats) = deck_formats else {
        return;
    };
    if def.mode() != Ok(FormatMode::Include) || def.allow_all_nonuniques == Some(false) {
        return;
    }
    if !def.excluded_nonunique_sets.is_empty()
        || !def.excluded_nonunique_refs.is_empty()
        || !def.excluded_nonunique_patterns.is_empty()
    {
        return;
    }
    if let Some((sets, patterns)) = deck_formats.nonunique_exclusions_for(&entry.id, &entry.path) {
        def.excluded_nonunique_sets = sets;
        def.excluded_nonunique_patterns = patterns;
    }
}

/// Resolve mixed unique and non-unique references strictly in O(1) per reference using the
/// loaded hash lookup indexes (matching `index_core::refs_bitmap::build_bitmaps_from_mixed_ref_strs`
/// semantics, including verbatim case-sensitive non-unique matching).
fn resolve_mixed_refs(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    refs: &[String],
) -> Result<(RoaringBitmap, RoaringBitmap)> {
    let mut unique = RoaringBitmap::new();
    let mut nonunique_bmp = RoaringBitmap::new();
    for reference in refs {
        if let Ok(parsed) = parse_card_reference(reference) {
            let bit = index
                .family_lookup_index()
                .resolve(&parsed)
                .map_err(|_| anyhow!("reference not in catalog: {reference}"))?;
            unique.insert(bit);
            continue;
        }
        let print_idx = nonunique
            .and_then(|nu| {
                nu.resolve_reference(reference)
                    .filter(|&idx| nu.reference_for(idx) == Some(reference.as_str()))
            })
            .with_context(|| format!("invalid reference {reference:?}"))?;
        nonunique_bmp.insert(print_idx);
    }
    Ok((unique, nonunique_bmp))
}

/// Build format bitmaps for both catalogs.
pub fn build_format_bitmap(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    def: &FormatDefinition,
) -> Result<BuiltFormatBitmaps> {
    match def.mode().map_err(|e| anyhow!(e))? {
        FormatMode::Include => {
            let (unique, mut nonunique_bmp) =
                resolve_mixed_refs(index, nonunique, &def.included_refs)?;
            let allow_all_nonuniques = def
                .allow_all_nonuniques
                .unwrap_or_else(|| nonunique_bmp.is_empty() && !unique.is_empty());
            let nonunique_excluded = if allow_all_nonuniques {
                let exclude_non_deckables = def.exclude_non_deckable_types.unwrap_or(true);
                build_nonunique_exclusions(nonunique, def, exclude_non_deckables)
            } else {
                let extra_excl = build_nonunique_exclusions(
                    nonunique,
                    def,
                    def.exclude_non_deckable_types.unwrap_or(false),
                );
                if !extra_excl.is_empty() {
                    nonunique_bmp -= &extra_excl;
                }
                RoaringBitmap::new()
            };
            Ok(BuiltFormatBitmaps {
                negated: false,
                unique,
                nonunique: nonunique_bmp,
                allow_all_nonuniques,
                nonunique_excluded,
            })
        }
        FormatMode::Exclude => {
            if def.allow_all_nonuniques.is_some()
                || !def.excluded_nonunique_sets.is_empty()
                || !def.excluded_nonunique_refs.is_empty()
                || !def.excluded_nonunique_patterns.is_empty()
                || def.exclude_non_deckable_types.is_some()
            {
                return Err(anyhow!(
                    "allow_all_nonuniques and excluded_nonunique_* are only supported for include-mode formats"
                ));
            }
            let mut unique = RoaringBitmap::new();
            let mut nonunique_bmp = RoaringBitmap::new();
            if !def.excluded_sets.is_empty() {
                for code in &def.excluded_sets {
                    let in_unique = index.set_bitmaps().by_set.contains_key(code);
                    let in_nonunique = nonunique.is_some_and(|nu| nu.set.contains_key(code));
                    if !in_unique && !in_nonunique {
                        return Err(anyhow!("unknown set code '{code}'"));
                    }
                    if let Some(nu) = nonunique {
                        if let Some(b) = nu.set.get(code) {
                            nonunique_bmp |= b;
                        }
                    }
                }
                unique |= index.set_bitmaps().union_requested(&def.excluded_sets);
            }
            if !def.excluded_refs.is_empty() {
                let (u_refs, nu_refs) = resolve_mixed_refs(index, nonunique, &def.excluded_refs)?;
                unique |= u_refs;
                nonunique_bmp |= nu_refs;
            }
            Ok(BuiltFormatBitmaps {
                negated: true,
                unique,
                nonunique: nonunique_bmp,
                allow_all_nonuniques: false,
                nonunique_excluded: RoaringBitmap::new(),
            })
        }
    }
}

pub fn load_single_format(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    entry: &FormatsManifestEntry,
    file_path: &std::path::Path,
    deck_formats: Option<&DeckFormatsFile>,
) -> Result<BuiltFormatBitmaps> {
    let text = std::fs::read_to_string(file_path)
        .map_err(|e| anyhow!("read {}: {e}", file_path.display()))?;
    load_single_format_from_text(
        index,
        nonunique,
        entry,
        &text,
        &file_path.display().to_string(),
        deck_formats,
    )
}

/// Same as [`load_single_format`], but for a format already fetched into memory
/// (e.g. downloaded over HTTP). `label` is used in error messages in place of a file path.
pub fn load_single_format_from_text(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    entry: &FormatsManifestEntry,
    text: &str,
    label: &str,
    deck_formats: Option<&DeckFormatsFile>,
) -> Result<BuiltFormatBitmaps> {
    let mut def: FormatDefinition =
        serde_json::from_str(text).map_err(|e| anyhow!("parse {label}: {e}"))?;
    def.cross_check_manifest(entry).map_err(|e| anyhow!(e))?;
    def.mode().map_err(|e| anyhow!(e))?;
    apply_sibling_formats_defaults(&mut def, entry, deck_formats);
    build_format_bitmap(index, nonunique, &def)
}

#[cfg(test)]
mod tests {
    use index_core::catalog::{Catalog, FamilyEntry, FamilySet};

    use crate::index::loader::{SET_CORE, SET_COREKS};
    use crate::index::UniquesIndex;

    use super::*;

    fn test_index() -> UniquesIndex {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![
                FamilyEntry {
                    start_bit: 0,
                    faction: "AX".to_string(),
                    family_number: "01".to_string(),
                    family_id: "AX_01".to_string(),
                    source_set: Some(SET_CORE.to_string()),
                    max_unique_id: 5,
                    card_count: 5,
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
                },
                FamilyEntry {
                    start_bit: 5,
                    faction: "BR".to_string(),
                    family_number: "02".to_string(),
                    family_id: "BR_02".to_string(),
                    source_set: Some(SET_COREKS.to_string()),
                    max_unique_id: 3,
                    card_count: 3,
                    first_reference: "ALT_COREKS_B_BR_02_U_1".to_string(),
                    name: Default::default(),
                    artist: String::new(),
                    card_sub_types: vec![],
                    set: FamilySet {
                        reference: "COREKS".to_string(),
                        name: String::new(),
                        code: None,
                    },
                    card_family_id: None,
                    collector_family_number: None,
                },
            ],
            total_bit_span: 8,
        };
        let mut idx = UniquesIndex::minimal_for_test(catalog, 0);
        idx.present_cards = RoaringBitmap::from_iter(0..idx.catalog.total_bit_span);
        idx
    }

    #[test]
    fn include_refs_builds_bitmap() {
        let index = test_index();
        let def = FormatDefinition {
            id: "std".into(),
            version: 1,
            included_refs: vec!["ALT_CORE_B_AX_01_U_1".into()],
            ..Default::default()
        };
        let built = build_format_bitmap(&index, None, &def).unwrap();
        assert!(!built.negated);
        assert!(built.unique.contains(0));
        assert_eq!(built.unique.len(), 1);
        assert!(built.nonunique.is_empty());
    }

    #[test]
    fn exclude_set_unions_spans() {
        let index = test_index();
        let def = FormatDefinition {
            id: "no-core".into(),
            version: 1,
            excluded_sets: vec![SET_CORE.into()],
            ..Default::default()
        };
        let built = build_format_bitmap(&index, None, &def).unwrap();
        assert!(built.negated);
        assert_eq!(built.unique.len(), 5);
        assert!(built.nonunique.is_empty());
        assert!(!built.allow_all_nonuniques);
    }

    #[test]
    fn allow_all_nonuniques_overrides_include_heuristic_and_rejects_exclude() {
        let index = test_index();

        let default_unique_only = FormatDefinition {
            id: "frontier".into(),
            version: 1,
            included_refs: vec!["ALT_CORE_B_AX_01_U_1".into()],
            ..Default::default()
        };
        assert!(build_format_bitmap(&index, None, &default_unique_only)
            .unwrap()
            .allow_all_nonuniques);

        let strict_unique_only = FormatDefinition {
            id: "strict-uniques".into(),
            version: 1,
            included_refs: vec!["ALT_CORE_B_AX_01_U_1".into()],
            allow_all_nonuniques: Some(false),
            ..Default::default()
        };
        assert!(!build_format_bitmap(&index, None, &strict_unique_only)
            .unwrap()
            .allow_all_nonuniques);

        let exclude_with_flag = FormatDefinition {
            id: "bad-exclude".into(),
            version: 1,
            excluded_sets: vec![SET_CORE.into()],
            allow_all_nonuniques: Some(true),
            ..Default::default()
        };
        assert!(build_format_bitmap(&index, None, &exclude_with_flag).is_err());
    }

    #[test]
    fn nonunique_ref_matches_pattern_handles_exact_booster_family_and_rarity() {
        assert!(nonunique_ref_matches_pattern("ALT_CORE_B_AX_17_R1", "AX_17_R1"));
        assert!(nonunique_ref_matches_pattern("ALT_CORE_A_AX_17_R1", "AX_17_R1"));
        assert!(nonunique_ref_matches_pattern("ALT_COREKS_B_AX_17_R1", "AX_17_R"));
        assert!(!nonunique_ref_matches_pattern("ALT_CORE_B_AX_17_C", "AX_17_R1"));
        assert!(!nonunique_ref_matches_pattern("ALT_CORE_B_AX_17_R2", "AX_17_R1"));

        // Family-only pattern matches all rarities and prints.
        assert!(nonunique_ref_matches_pattern("ALT_CORE_B_LY_29_C", "LY_29"));
        assert!(nonunique_ref_matches_pattern("ALT_CORE_B_LY_29_R1", "LY_29"));
        assert!(nonunique_ref_matches_pattern("ALT_TCS3_P_LY_29_R2", "LY_29"));
        assert!(!nonunique_ref_matches_pattern("ALT_CORE_B_LY_28_C", "LY_29"));

        // Fan-content prints (`FAN_<SET>_...`) match family, family+rarity, exact, and booster ref.
        assert!(nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "LY_102"));
        assert!(nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "LY_102_C"));
        assert!(nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "FAN_RUA1_B_LY_102_C"));
        assert!(nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "FAN_RUA1_A_LY_102_C"));
        assert!(!nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "ALT_RUA1_B_LY_102_C"));
        assert!(!nonunique_ref_matches_pattern("FAN_RUA1_A_LY_102_C", "LY_102_R1"));

        // Full reference matches exact or canonical booster print of an alt-art.
        assert!(nonunique_ref_matches_pattern(
            "ALT_CORE_A_AX_17_R1",
            "ALT_CORE_B_AX_17_R1"
        ));
        assert!(!nonunique_ref_matches_pattern(
            "ALT_ALIZE_B_AX_17_R1",
            "ALT_CORE_B_AX_17_R1"
        ));
    }
}
