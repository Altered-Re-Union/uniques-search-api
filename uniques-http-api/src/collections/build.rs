use anyhow::{anyhow, Context, Result};
use index_core::path::parse_card_reference;
use roaring::RoaringBitmap;

use crate::index::{NonUniqueQueryIndex, UniquesIndex};

use super::CollectionBitmaps;

/// Resolves a mixed reference list (unique- and non-unique-shaped references) strictly in O(1)
/// per reference via the prebuilt hash lookup indexes (`family_lookup_index` + `present_cards`
/// for uniques; `ref_lookup` for non-uniques, case-insensitive).
///
/// Rejects unknown references and unindexed unique padding gaps (all-or-nothing validation).
pub fn build_collection_bitmaps(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    refs: &[String],
) -> Result<(u64, CollectionBitmaps)> {
    let mut unique = RoaringBitmap::new();
    let mut nonunique_bitmap = RoaringBitmap::new();
    let family_lookup = index.family_lookup_index();
    let present_cards = index.present_cards();

    for reference in refs {
        let norm = reference.trim().to_ascii_uppercase();
        if norm.is_empty() {
            continue;
        }
        if let Ok(parsed) = parse_card_reference(&norm) {
            let bit = family_lookup
                .resolve(&parsed)
                .map_err(|_| anyhow!("reference not in catalog: {reference}"))?;
            if !present_cards.contains(bit) {
                return Err(anyhow!(
                    "reference {reference} is not an indexed card (unpopulated padding slot)"
                ));
            }
            unique.insert(bit);
            continue;
        }
        let print_idx = nonunique
            .and_then(|nu| nu.resolve_reference(&norm))
            .with_context(|| format!("invalid or unknown reference {reference:?}"))?;
        nonunique_bitmap.insert(print_idx);
    }

    let count = unique.len() + nonunique_bitmap.len();
    Ok((
        count,
        CollectionBitmaps {
            unique,
            nonunique: nonunique_bitmap,
        },
    ))
}
