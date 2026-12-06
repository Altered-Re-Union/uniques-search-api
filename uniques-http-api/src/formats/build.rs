use anyhow::{anyhow, Context, Result};
use index_core::path::parse_card_reference;
use roaring::RoaringBitmap;

use crate::index::loader::NonUniqueQueryIndex;
use crate::index::UniquesIndex;

use super::schema::{FormatDefinition, FormatMode, FormatsManifestEntry};

pub struct BuiltFormatBitmaps {
    pub negated: bool,
    pub unique: RoaringBitmap,
    pub nonunique: RoaringBitmap,
    pub allow_all_nonuniques: bool,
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
            let (unique, nonunique) = resolve_mixed_refs(index, nonunique, &def.included_refs)?;
            let allow_all_nonuniques = def
                .allow_all_nonuniques
                .unwrap_or_else(|| nonunique.is_empty() && !unique.is_empty());
            Ok(BuiltFormatBitmaps {
                negated: false,
                unique,
                nonunique,
                allow_all_nonuniques,
            })
        }
        FormatMode::Exclude => {
            if def.allow_all_nonuniques.is_some() {
                return Err(anyhow!(
                    "allow_all_nonuniques is only supported for include-mode formats"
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
            })
        }
    }
}

pub fn load_single_format(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    entry: &FormatsManifestEntry,
    file_path: &std::path::Path,
) -> Result<BuiltFormatBitmaps> {
    let text = std::fs::read_to_string(file_path)
        .map_err(|e| anyhow!("read {}: {e}", file_path.display()))?;
    load_single_format_from_text(index, nonunique, entry, &text, &file_path.display().to_string())
}

/// Same as [`load_single_format`], but for a format already fetched into memory
/// (e.g. downloaded over HTTP). `label` is used in error messages in place of a file path.
pub fn load_single_format_from_text(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    entry: &FormatsManifestEntry,
    text: &str,
    label: &str,
) -> Result<BuiltFormatBitmaps> {
    let def: FormatDefinition =
        serde_json::from_str(text).map_err(|e| anyhow!("parse {label}: {e}"))?;
    def.cross_check_manifest(entry).map_err(|e| anyhow!(e))?;
    def.mode().map_err(|e| anyhow!(e))?;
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
}
