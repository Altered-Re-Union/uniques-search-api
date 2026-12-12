//! Unified unique + non-unique bitmap query evaluation (`search_bitmaps`).

use index_core::bitmap::EffectLine;
use index_core::faction_index::Faction;
use index_core::nonunique::canonical_keyword;
use index_core::set_code::references_for_display_code;
use roaring::RoaringBitmap;

use crate::collections::CollectionStore;
use crate::http::api::cards::models::{
    AbilityFilters, CardsRequest, CardsSort, CostPredicate, CostRelation, EffectCombineMode,
    EffectSlotFilter,
};
use super::error::QueryResult;
use crate::index::{
    build_bitmap, evaluate_cost_predicate, NonUniqueQueryIndex, QuerySnapshot, UniquesIndex,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KindFilter {
    All,
    UniqueOnly,
    NonUniqueOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeywordMode {
    Or,
    And,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VariationKind {
    Standard,
    AltArt,
    Promo,
    Serialized,
}

#[derive(Clone)]
pub(crate) struct SearchRequest {
    pub(crate) q: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) effect_text: Option<String>,
    pub(crate) effects: Vec<EffectSlotFilter>,
    pub(crate) effect_mode: EffectCombineMode,
    pub(crate) support_t: Vec<u32>,
    pub(crate) support_c: Vec<u32>,
    pub(crate) support_o: Vec<u32>,
    pub(crate) factions: Vec<String>,
    pub(crate) sets: Vec<String>,
    pub(crate) rarities: Vec<String>,
    pub(crate) card_types: Vec<String>,
    pub(crate) sub_types: Vec<String>,
    pub(crate) keywords: Vec<String>,
    pub(crate) keyword_mode: KeywordMode,
    pub(crate) products: Vec<String>,
    pub(crate) variations: Vec<VariationKind>,
    pub(crate) serialized: Option<bool>,
    pub(crate) family: Option<i64>,
    pub(crate) banned: Option<bool>,
    pub(crate) errated: Option<bool>,
    pub(crate) suspended: Option<bool>,
    pub(crate) main_cost: Option<CostPredicate>,
    pub(crate) recall_cost: Option<CostPredicate>,
    pub(crate) mountain_power: Option<CostPredicate>,
    pub(crate) ocean_power: Option<CostPredicate>,
    pub(crate) forest_power: Option<CostPredicate>,
    pub(crate) cost_relation: Option<CostRelation>,
    pub(crate) has_no_effect: Option<bool>,
    pub(crate) has_zero_power: bool,
    pub(crate) out_of_faction: Option<bool>,
    pub(crate) artists: Vec<String>,
    pub(crate) refs: Vec<String>,
    pub(crate) collector_numbers: Vec<String>,
    pub(crate) format: Option<String>,
    pub(crate) collection: Option<String>,
    pub(crate) kind: KindFilter,
    pub(crate) sort: Option<CardsSort>,
    pub(crate) page: Option<u32>,
    pub(crate) offset: Option<usize>,
    pub(crate) limit: usize,
    pub(crate) debug_bga_trigram: bool,
}

impl SearchRequest {
    fn has_unique_only_effects(&self) -> bool {
        !self.effects.is_empty()
            || !self.support_t.is_empty()
            || !self.support_c.is_empty()
            || !self.support_o.is_empty()
    }

    pub(crate) fn nonunique_branch_excluded(&self) -> bool {
        if self.kind == KindFilter::UniqueOnly || self.has_unique_only_effects() {
            return true;
        }
        // Formats only index uniques for now (e.g. Frontier include-list of uniques).
        if self.format.is_some() {
            return true;
        }
        if !self.rarities.is_empty()
            && !self
                .rarities
                .iter()
                .any(|r| matches!(r.as_str(), "C" | "R" | "E"))
        {
            return true;
        }
        false
    }

    pub(crate) fn unique_branch_excluded(&self) -> bool {
        if self.kind == KindFilter::NonUniqueOnly {
            return true;
        }
        if !self.rarities.is_empty() && !self.rarities.iter().any(|r| r == "U") {
            return true;
        }
        if !self.card_types.is_empty() && !self.card_types.iter().any(|t| t == "CHARACTER") {
            return true;
        }
        if !self.factions.is_empty() && !self.factions.iter().any(|f| f != "NE") {
            return true;
        }
        if !self.products.is_empty() && !self.products.iter().any(|p| p == "B") {
            return true;
        }
        if !self.variations.is_empty() && !self.variations.contains(&VariationKind::Standard) {
            return true;
        }
        if self.serialized == Some(true) {
            return true;
        }
        if self.effect_text.is_some() {
            // `effectText` is targeted for non-unique card effect substring search, though we can
            // fall through if combined; keeping uniques excluded when strictly filtering by effectText
            // unless empty.
            return true;
        }
        false
    }

    fn to_cards_request(&self) -> Option<CardsRequest> {
        let factions: Vec<Faction> = self
            .factions
            .iter()
            .filter_map(|f| Faction::ALL.into_iter().find(|fac| fac.reference() == f.as_str()))
            .collect();
        if !self.factions.is_empty() && factions.is_empty() {
            return None;
        }
        let sets: Vec<String> = self
            .sets
            .iter()
            .flat_map(|s| {
                let refs = references_for_display_code(s);
                if refs.is_empty() {
                    vec![s.to_ascii_uppercase()]
                } else {
                    refs.into_iter().map(str::to_string).collect()
                }
            })
            .collect();
        Some(CardsRequest {
            filters: AbilityFilters {
                effects: self.effects.clone(),
                effect_mode: self.effect_mode,
                support_t: self.support_t.clone(),
                support_c: self.support_c.clone(),
                support_o: self.support_o.clone(),
            },
            factions,
            sets,
            main_cost: self.main_cost.clone(),
            recall_cost: self.recall_cost.clone(),
            forest_power: self.forest_power.clone(),
            mountain_power: self.mountain_power.clone(),
            ocean_power: self.ocean_power.clone(),
            name: self.name.clone(),
            cost_relation: self.cost_relation,
            sub_types: self.sub_types.clone(),
            has_no_effect: self.has_no_effect,
            has_zero_power: self.has_zero_power,
            out_of_faction: self.out_of_faction,
            artists: self.artists.clone(),
            q: self.q.clone(),
            format: self.format.clone(),
            collection: self.collection.clone(),
            sort: self.sort.clone(),
            limit: self.limit,
            cursor: None,
            page: self.page,
            refs: self.refs.clone(),
            collector_numbers: self.collector_numbers.clone(),
            with_families: false,
            debug_bga_trigram: self.debug_bga_trigram,
        })
    }
}

/// Matching cards of both branches for `req`: `(unique card indices, non-unique print indices)`.
/// A branch excluded by `req` (see `unique_branch_excluded` / `nonunique_branch_excluded`) is empty.
pub(crate) fn search_bitmaps(
    snapshot: &QuerySnapshot,
    req: &SearchRequest,
) -> QueryResult<(RoaringBitmap, RoaringBitmap)> {
    let nonunique_bitmap = if req.nonunique_branch_excluded() {
        RoaringBitmap::new()
    } else {
        match snapshot.nonunique.as_deref() {
            Some(nu) => build_nonunique_bitmap(nu, &snapshot.collections, req),
            None => RoaringBitmap::new(),
        }
    };

    let unique_bitmap = if req.unique_branch_excluded() {
        RoaringBitmap::new()
    } else {
        build_unique_search_bitmap(
            snapshot.index.as_ref(),
            &snapshot.formats,
            &snapshot.collections,
            req,
        )?
    };

    Ok((unique_bitmap, nonunique_bitmap))
}

fn build_nonunique_bitmap(
    nu: &NonUniqueQueryIndex,
    collections: &CollectionStore,
    req: &SearchRequest,
) -> RoaringBitmap {
    let total = nu.total();
    if total == 0 {
        return RoaringBitmap::new();
    }
    let mut acc: Option<RoaringBitmap> = None;

    if !req.factions.is_empty() {
        let mut combined = RoaringBitmap::new();
        for f in &req.factions {
            if let Some(bmp) = nu.faction.get(f) {
                combined |= bmp;
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.rarities.is_empty() {
        let mut combined = RoaringBitmap::new();
        for r in &req.rarities {
            if r != "U" {
                if let Some(bmp) = nu.rarity.get(r) {
                    combined |= bmp;
                }
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.sets.is_empty() {
        let mut combined = RoaringBitmap::new();
        for s in &req.sets {
            if let Some(bmp) = nu.set.get(s.as_str()) {
                combined |= bmp;
            } else {
                // Also support matching display set code (`BTG` -> `CORE`, etc.).
                let upper = s.to_ascii_uppercase();
                for (idx, meta) in nu.prints.iter().enumerate() {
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
        }
        intersect(&mut acc, combined);
    }

    if !req.card_types.is_empty() {
        let mut combined = RoaringBitmap::new();
        for t in &req.card_types {
            if let Some(bmp) = nu.card_type.get(t) {
                combined |= bmp;
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.sub_types.is_empty() {
        let mut combined = RoaringBitmap::new();
        for st in &req.sub_types {
            if let Some(bmp) = nu.subtype.get(st) {
                combined |= bmp;
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.keywords.is_empty() {
        intersect(&mut acc, keyword_bitmap(&nu.keywords, &req.keywords, req.keyword_mode));
    }

    if !req.products.is_empty() {
        let mut combined = RoaringBitmap::new();
        for p in &req.products {
            if let Some(bmp) = nu.product.get(p) {
                combined |= bmp;
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.variations.is_empty() {
        // Variation = product letter (B/A/P), except the prints listed in
        // `index_core::variation_overrides` (e.g. Kuraokami, Sofia: `P` but base cards).
        let mut combined = RoaringBitmap::new();
        for v in &req.variations {
            match v {
                VariationKind::Standard => combined |= nu.variation_standard(),
                VariationKind::AltArt => combined |= nu.variation_alt_art(),
                VariationKind::Promo => combined |= nu.variation_promo(),
                VariationKind::Serialized => {
                    if let Some(ser_bmp) = &nu.serialized {
                        combined |= ser_bmp;
                    }
                }
            }
        }
        intersect(&mut acc, combined);
    }

    if let Some(serialized) = req.serialized {
        let empty = RoaringBitmap::new();
        let ser_ref = nu.serialized.as_ref().unwrap_or(&empty);
        intersect(&mut acc, bool_bitmap(serialized, ser_ref, total));
    }

    if let Some(family_id) = req.family {
        intersect(
            &mut acc,
            nu.family
                .get(&family_id.to_string())
                .cloned()
                .unwrap_or_default(),
        );
    }

    if let Some(banned) = req.banned {
        intersect(&mut acc, bool_bitmap(banned, &nu.banned, total));
    }
    if let Some(errated) = req.errated {
        intersect(&mut acc, bool_bitmap(errated, &nu.errated, total));
    }
    if let Some(suspended) = req.suspended {
        intersect(&mut acc, bool_bitmap(suspended, &nu.suspended, total));
    }

    if let Some(rel) = req.cost_relation {
        let bmp = match rel {
            CostRelation::Equal => &nu.cost_relations.equal,
            CostRelation::MainHigher => &nu.cost_relations.main_higher,
            CostRelation::RecallHigher => &nu.cost_relations.recall_higher,
        };
        intersect(&mut acc, bmp.clone());
    }

    if let Some(has_no_effect) = req.has_no_effect {
        intersect(&mut acc, bool_bitmap(has_no_effect, &nu.has_no_effect, total));
    }

    if req.has_zero_power {
        intersect(&mut acc, nu.bitmap_for_zero_power());
    }

    if let Some(out_of_faction) = req.out_of_faction {
        intersect(
            &mut acc,
            bool_bitmap(out_of_faction, &nu.bitmap_for_out_of_faction(), total),
        );
    }

    if !req.artists.is_empty() {
        intersect(&mut acc, nu.bitmap_for_artists(&req.artists));
    }

    if let Some(id) = &req.collection {
        if let Some(bitmaps) = collections.get(id) {
            intersect(&mut acc, bitmaps.nonunique.clone());
        }
    }

    if !req.refs.is_empty() {
        let mut combined = RoaringBitmap::new();
        for r in &req.refs {
            if let Some(idx) = nu.resolve_reference(r) {
                combined.insert(idx);
            }
        }
        intersect(&mut acc, combined);
    }

    if !req.collector_numbers.is_empty() {
        let mut combined = RoaringBitmap::new();
        for cn in &req.collector_numbers {
            let key = cn.trim().to_ascii_uppercase();
            // Printed codes carry the faction (`ROC-AX-106-C`); the indexed ones may not.
            let stripped = index_core::path::split_collector_faction(&key).map(|(k, _)| k);
            for k in std::iter::once(&key).chain(stripped.as_ref()) {
                if let Some(list) = nu.collector_lookup.get(k) {
                    for &idx in list {
                        combined.insert(idx);
                    }
                }
            }
        }
        intersect(&mut acc, combined);
    }

    if let Some(q) = &req.q {
        if !q.trim().is_empty() {
            intersect(&mut acc, nu.bitmap_for_free_text(q));
        }
    }

    if let Some(name) = &req.name {
        if !name.trim().is_empty() {
            intersect(&mut acc, nu.bitmap_for_name_or_ident(name));
        }
    }

    if let Some(effect_text) = &req.effect_text {
        intersect(&mut acc, nu.bitmap_for_effect_contains(effect_text));
    }

    for (predicate, field) in [
        (&req.main_cost, "main_cost"),
        (&req.recall_cost, "recall_cost"),
        (&req.mountain_power, "mountain_power"),
        (&req.ocean_power, "ocean_power"),
        (&req.forest_power, "forest_power"),
    ] {
        if let Some(predicate) = predicate {
            let buckets = nu.stats.get(field);
            let bitmap =
                evaluate_cost_predicate(predicate, |value| buckets.and_then(|b| b.get(&value)).cloned());
            intersect(&mut acc, bitmap);
        }
    }

    acc.unwrap_or_else(|| {
        let mut all = RoaringBitmap::new();
        all.insert_range(0..total);
        all
    })
}

fn build_unique_search_bitmap(
    unique: &UniquesIndex,
    format_index: &crate::formats::FormatIndex,
    collections: &CollectionStore,
    req: &SearchRequest,
) -> QueryResult<RoaringBitmap> {
    let Some(mut cards_req) = req.to_cards_request() else {
        return Ok(RoaringBitmap::new());
    };
    cards_req.sort = None;
    let mut bitmap = build_bitmap(unique, format_index, collections, &cards_req)?;
    if let Some(banned) = req.banned {
        apply_bool_flag(&mut bitmap, banned, unique.banned());
    }
    if let Some(errated) = req.errated {
        apply_bool_flag(&mut bitmap, errated, unique.errated());
    }
    if let Some(suspended) = req.suspended {
        apply_bool_flag(&mut bitmap, suspended, unique.suspended());
    }
    if let Some(family_id) = req.family {
        let mut fam_bmp = RoaringBitmap::new();
        for family in &unique.catalog().families {
            if family.card_family_id == Some(family_id) {
                let end = family.start_bit.saturating_add(family.max_unique_id);
                fam_bmp.insert_range(family.start_bit..end);
            }
        }
        bitmap &= fam_bmp;
    }
    if !req.keywords.is_empty() {
        bitmap &= unique_keyword_bitmap(unique, &req.keywords, req.keyword_mode);
    }
    Ok(bitmap)
}

fn unique_keyword_bitmap(
    unique: &UniquesIndex,
    keywords: &[String],
    mode: KeywordMode,
) -> RoaringBitmap {
    let single_kw_bitmap = |canon: &str| -> RoaringBitmap {
        if canon == "ECHO" {
            let mut echo = RoaringBitmap::new();
            for entry in &unique.idgd_catalog().entries {
                if entry.ec.is_some() {
                    if let Some(b) = unique.id_gd_per_line().get(&(entry.id_gd, EffectLine::Ec)) {
                        echo |= b;
                    }
                }
            }
            return echo;
        }
        let mut matching_ids = Vec::new();
        for entry in &unique.idgd_catalog().entries {
            let Some(en) = entry.translations.get("en_US").map(|t| t.text.as_str()) else {
                continue;
            };
            if text_has_canonical_keyword(en, canon) {
                matching_ids.push(entry.id_gd);
            }
        }
        let mut out = RoaringBitmap::new();
        for id_gd in matching_ids {
            if let Some(bmp) = unique.id_gd_whole().get(&id_gd) {
                out |= bmp;
            }
        }
        out
    };

    match mode {
        KeywordMode::Or => {
            let mut u = RoaringBitmap::new();
            for kw in keywords {
                u |= single_kw_bitmap(kw);
            }
            u
        }
        KeywordMode::And => {
            let mut acc: Option<RoaringBitmap> = None;
            for kw in keywords {
                intersect(&mut acc, single_kw_bitmap(kw));
            }
            acc.unwrap_or_default()
        }
    }
}


fn keyword_bitmap(
    map: &std::collections::BTreeMap<String, RoaringBitmap>,
    keywords: &[String],
    mode: KeywordMode,
) -> RoaringBitmap {
    match mode {
        KeywordMode::Or => {
            let mut u = RoaringBitmap::new();
            for kw in keywords {
                if let Some(bmp) = map.get(kw) {
                    u |= bmp;
                }
            }
            u
        }
        KeywordMode::And => {
            let mut acc: Option<RoaringBitmap> = None;
            for kw in keywords {
                let bmp = map.get(kw).cloned().unwrap_or_default();
                intersect(&mut acc, bmp);
            }
            acc.unwrap_or_default()
        }
    }
}

fn intersect(acc: &mut Option<RoaringBitmap>, bitmap: RoaringBitmap) {
    *acc = Some(match acc.take() {
        Some(current) => current & bitmap,
        None => bitmap,
    });
}

fn text_has_canonical_keyword(text: &str, expected_canon: &str) -> bool {
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            break;
        };
        let norm = after[..close].trim().replace(' ', "_");
        if !norm.is_empty()
            && norm
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            if let Some(canon) = canonical_keyword(&norm) {
                if canon == expected_canon {
                    return true;
                }
            }
        }
        rest = &after[close + 1..];
    }
    false
}

fn apply_bool_flag(bitmap: &mut RoaringBitmap, value: bool, flag_bitmap: &RoaringBitmap) {
    if value {
        *bitmap &= flag_bitmap;
    } else {
        *bitmap -= flag_bitmap;
    }
}

fn bool_bitmap(value: bool, flag_bitmap: &RoaringBitmap, total: u32) -> RoaringBitmap {
    if value {
        flag_bitmap.clone()
    } else {
        let mut all = RoaringBitmap::new();
        all.insert_range(0..total);
        all - flag_bitmap
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bracket_keyword_matching_avoids_prose_false_positives() {
        assert!(!super::text_has_canonical_keyword(
            "{D} Boost target.",
            "BOOSTED"
        ));
        assert!(super::text_has_canonical_keyword(
            "[BOOSTED].",
            "BOOSTED"
        ));
        assert!(super::text_has_canonical_keyword(
            "[AFTER_YOU].",
            "AFTER_YOU"
        ));
        assert!(super::text_has_canonical_keyword(
            "[AFTER YOU].",
            "AFTER_YOU"
        ));
        assert!(super::text_has_canonical_keyword(
            "[TOUGH 1].",
            "TOUGH"
        ));
    }
}
