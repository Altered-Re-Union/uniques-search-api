use std::collections::BTreeMap;

use roaring::RoaringBitmap;

use index_core::bitmap::EffectLine;
use index_core::catalog::FamilyEntry;
use index_core::faction_index::Faction;
use index_core::family_catalog::FamilyCatalogEntry;
use index_core::stat_index::StatField;

use crate::collections::CollectionStore;
use crate::formats::FormatIndex;
use crate::index::loader::{FamilySpanRange, NonUniqueQueryIndex};
use crate::index::UniquesIndex;

use super::error::{QueryError, QueryResult};
use crate::http::api::cards::models::{
    CardAbilityElementV2, CardAbilityKind, CardAbilityV2, CardFaction, CardRarityV2, CardSetV2,
    CardSubTypeV2, CardTypeV2, CardV2, CardsRequest, CardsSort, CompareOp, CostPredicate,
    CostRelation, EffectCombineMode, FamilyMatchV2, SortDir, SortField,
};

pub(crate) fn build_bitmap(
    state: &UniquesIndex,
    format_index: &FormatIndex,
    _collections: &CollectionStore,
    req: &CardsRequest,
) -> QueryResult<RoaringBitmap> {
    let mut groups = Vec::new();

    // Each effect[N] searches main lines only (M1/M2/M3) with per-line bucket intersection,
    // then combines lines per matchCount (default 1 = OR). Multiple slots combine per effectMode.
    let effect_bitmaps: Vec<RoaringBitmap> = req
        .filters
        .effects
        .iter()
        .filter_map(|slot| {
            effect_slot_bitmap(
                state,
                &slot.t,
                &slot.c,
                &slot.o,
                slot.match_count,
            )
        })
        .collect();
    if let Some(bmp) = combine_effect_bitmaps(&effect_bitmaps, req.filters.effect_mode) {
        groups.push(bmp);
    }

    // support[...] searches echo/support line only (Ec), with per-line bucket intersection.
    let support = bitmap_intersect_buckets_on_line(
        state,
        EffectLine::Ec,
        &req.filters.support_t,
        &req.filters.support_c,
        &req.filters.support_o,
    );
    if let Some(bmp) = support {
        groups.push(bmp);
    }

    if !req.factions.is_empty() {
        let mut bmp = RoaringBitmap::new();
        for faction in &req.factions {
            if let Some(f) = state.factions().get(faction) {
                bmp |= f.clone();
            }
        }
        groups.push(bmp);
    }

    if !req.sets.is_empty() {
        groups.push(state.set_bitmaps().union_requested(&req.sets));
    }

    if !req.refs.is_empty() {
        let normalized: Vec<String> = req
            .refs
            .iter()
            .map(|r| r.trim().to_ascii_uppercase())
            .collect();
        let ref_slices: Vec<&str> = normalized.iter().map(String::as_str).collect();
        groups.push(index_core::build_bitmap_from_ref_strs_lenient(
            state.catalog(),
            &ref_slices,
        ));
    }

    if !req.collector_numbers.is_empty() {
        groups.push(collector_number_bitmap(state, &req.collector_numbers));
    }

    if let Some(pred) = &req.main_cost {
        groups.push(bitmap_for_cost_predicate(state, StatField::MainCost, "mainCost", pred)?);
    }
    if let Some(pred) = &req.recall_cost {
        groups.push(bitmap_for_cost_predicate(
            state,
            StatField::RecallCost,
            "recallCost",
            pred,
        )?);
    }
    if let Some(pred) = &req.forest_power {
        groups.push(bitmap_for_cost_predicate(
            state,
            StatField::ForestPower,
            "forestPower",
            pred,
        )?);
    }
    if let Some(pred) = &req.mountain_power {
        groups.push(bitmap_for_cost_predicate(
            state,
            StatField::MountainPower,
            "mountainPower",
            pred,
        )?);
    }
    if let Some(pred) = &req.ocean_power {
        groups.push(bitmap_for_cost_predicate(
            state,
            StatField::OceanPower,
            "oceanPower",
            pred,
        )?);
    }

    if let Some(name) = &req.name {
        groups.push(state.name_search_index().bitmap_for_contains(state.catalog(), name));
    }

    if let Some(rel) = req.cost_relation {
        let bmp = match rel {
            CostRelation::Equal => &state.cost_relations().equal,
            CostRelation::MainHigher => &state.cost_relations().main_higher,
            CostRelation::RecallHigher => &state.cost_relations().recall_higher,
        };
        groups.push(bmp.clone());
    }

    if !req.sub_types.is_empty() {
        let mut combined = RoaringBitmap::new();
        for st in &req.sub_types {
            if let Some(bmp) = state.subtype_bitmaps().get(st) {
                combined |= bmp;
            }
        }
        groups.push(combined);
    }

    if req.has_zero_power {
        groups.push(zero_power_bitmap(state));
    }

    if !req.artists.is_empty() {
        groups.push(artist_bitmap(state, &req.artists));
    }

    let mut out_of_faction_exclude: Option<RoaringBitmap> = None;
    if let Some(out_of_faction) = req.out_of_faction {
        let bmp = out_of_faction_bitmap(&state.catalog().families, state.factions());
        if out_of_faction {
            groups.push(bmp);
        } else {
            out_of_faction_exclude = Some(bmp);
        }
    }

    let mut no_effect_exclude: Option<&RoaringBitmap> = None;
    if let Some(has_no_effect) = req.has_no_effect {
        if has_no_effect {
            groups.push(state.no_effect_bitmap().clone());
        } else {
            no_effect_exclude = Some(state.no_effect_bitmap());
        }
    }

    if let Some(q) = &req.q {
        groups.push(unified_search_bitmap(state, q));
    }

    if let Some(bitmaps) = &req.collection {
        groups.push(bitmaps.unique.clone());
    }

    let mut it = groups.into_iter();
    let mut out = match it.next() {
        Some(first) => first,
        None => all_cards_bitmap(state),
    };
    for bmp in it {
        out &= bmp;
    }
    out &= state.present_cards();
    if let Some(exclude) = out_of_faction_exclude {
        out -= exclude;
    }
    if let Some(exclude) = no_effect_exclude {
        out -= exclude;
    }
    if let Some(id) = &req.format {
        format_index.apply_to_unique(id, &mut out);
    }
    Ok(out)
}

/// Uniques whose faction isn't the one in their reference (`ALT_EOLE_B_AX_106_U_1086` is a Lyra
/// card): of each faction's cards, those outside the families printed with that faction's code.
fn out_of_faction_bitmap(
    families: &[FamilyEntry],
    factions: &BTreeMap<Faction, RoaringBitmap>,
) -> RoaringBitmap {
    let mut out = RoaringBitmap::new();
    for (faction, cards) in factions {
        let mut strangers = cards.clone();
        for family in families.iter().filter(|f| f.faction == faction.reference()) {
            let end = family.start_bit.saturating_add(family.max_unique_id);
            strangers.remove_range(family.start_bit..end);
        }
        out |= strangers;
    }
    out
}

/// Cards with at least one power (forest, mountain, ocean) at 0.
fn zero_power_bitmap(state: &UniquesIndex) -> RoaringBitmap {
    let mut out = RoaringBitmap::new();
    for field in [StatField::ForestPower, StatField::MountainPower, StatField::OceanPower] {
        if let Some(buckets) = state.stats().get(&field) {
            out |= &buckets[0];
        }
    }
    out
}

/// Cards matching one of `artists` (case-insensitive, trimmed): one of the searchable names of the
/// family's printed credit (its members for a team credit), or the credit itself — same rule as
/// the non-unique `bitmap_for_artists`. The artist is stored per family, so this selects whole
/// family spans (`& present_cards` drops the gaps).
fn artist_bitmap(state: &UniquesIndex, artists: &[String]) -> RoaringBitmap {
    let wanted = index_core::artist_credits::normalize_wanted_artists(artists);
    let mut out = RoaringBitmap::new();
    for family in &state.catalog().families {
        if state.artist_credits.credit_matches(&family.artist, &wanted) {
            let end = family.start_bit.saturating_add(family.max_unique_id);
            out.insert_range(family.start_bit..end);
        }
    }
    out
}

/// Exact-match (4-part `SET-FAM-U-UID` or 2-part `SET-FAM`), lenient like `ref[]`. Uniques only.
fn collector_number_bitmap(state: &UniquesIndex, collector_numbers: &[String]) -> RoaringBitmap {
    let mut out = RoaringBitmap::new();
    for cn in collector_numbers {
        for card_index in state.resolve_card_indices_by_collector_number(cn) {
            out.insert(card_index);
        }
    }
    out
}

/// `q`'s single OR'd group: name substring, exact reference, exact collector number.
fn unified_search_bitmap(state: &UniquesIndex, q: &str) -> RoaringBitmap {
    let mut out = state.name_search_index().bitmap_for_contains(state.catalog(), q);
    let norm_ref = q.trim().to_ascii_uppercase();
    out |= index_core::build_bitmap_from_ref_strs_lenient(state.catalog(), &[norm_ref.as_str()]);
    for card_index in state.resolve_card_indices_by_collector_number(q) {
        out.insert(card_index);
    }
    out
}

fn all_cards_bitmap(state: &UniquesIndex) -> RoaringBitmap {
    state.present_cards().clone()
}

/// Evaluate a cost/power predicate against any 0..=15 bucket provider (unique and non-unique).
pub(crate) fn evaluate_cost_predicate(
    pred: &CostPredicate,
    mut get_bucket: impl FnMut(u8) -> Option<RoaringBitmap>,
) -> RoaringBitmap {
    let mut out = RoaringBitmap::new();
    match pred {
        CostPredicate::Exact(v) => {
            if let Some(bmp) = get_bucket(*v) {
                out |= bmp;
            }
        }
        CostPredicate::AnyOf(values) => {
            for &v in values {
                if let Some(bmp) = get_bucket(v) {
                    out |= bmp;
                }
            }
        }
        CostPredicate::RangeBounds(bounds) => {
            for candidate in 0u8..=15u8 {
                let keep = bounds.iter().all(|(op, value)| match op {
                    CompareOp::Gt => candidate > *value,
                    CompareOp::Gte => candidate >= *value,
                    CompareOp::Lt => candidate < *value,
                    CompareOp::Lte => candidate <= *value,
                });
                if keep {
                    if let Some(bmp) = get_bucket(candidate) {
                        out |= bmp;
                    }
                }
            }
        }
    }
    out
}

fn bitmap_for_cost_predicate(
    state: &UniquesIndex,
    field: StatField,
    label: &str,
    pred: &CostPredicate,
) -> QueryResult<RoaringBitmap> {
    let Some(buckets) = state.stats().get(&field) else {
        return Err(QueryError::invalid(format!("missing stats index for {label}")));
    };
    Ok(evaluate_cost_predicate(pred, |v| buckets.get(v as usize).cloned()))
}

pub(crate) fn combine_effect_bitmaps(
    bitmaps: &[RoaringBitmap],
    mode: EffectCombineMode,
) -> Option<RoaringBitmap> {
    let mut it = bitmaps.iter();
    let first = it.next()?;
    let mut out = first.clone();
    match mode {
        EffectCombineMode::And => {
            for bmp in it {
                out &= bmp;
            }
        }
        EffectCombineMode::Or => {
            for bmp in it {
                out |= bmp;
            }
        }
    }
    Some(out)
}

pub(crate) fn effect_slot_bitmap(
    state: &UniquesIndex,
    triggers: &[u32],
    conditions: &[u32],
    outputs: &[u32],
    match_count: u8,
) -> Option<RoaringBitmap> {
    if triggers.is_empty() && conditions.is_empty() && outputs.is_empty() {
        return None;
    }

    let line_matches = [
        EffectLine::M1,
        EffectLine::M2,
        EffectLine::M3,
        EffectLine::M4,
    ]
    .map(|line| bitmap_intersect_buckets_on_line(state, line, triggers, conditions, outputs));
    Some(combine_line_matches(&line_matches, match_count))
}

fn combine_line_matches(line_matches: &[Option<RoaringBitmap>; 4], match_count: u8) -> RoaringBitmap {
    match match_count {
        1 => line_matches
            .iter()
            .flatten()
            .fold(RoaringBitmap::new(), |acc, bmp| acc | bmp),
        2 => {
            let mut out = RoaringBitmap::new();
            for i in 0..4 {
                for j in i + 1..4 {
                    if let (Some(a), Some(b)) = (&line_matches[i], &line_matches[j]) {
                        out |= &(a & b);
                    }
                }
            }
            out
        }
        3 => {
            let mut out = RoaringBitmap::new();
            for i in 0..4 {
                for j in i + 1..4 {
                    for k in j + 1..4 {
                        if let (Some(a), Some(b), Some(c)) =
                            (&line_matches[i], &line_matches[j], &line_matches[k])
                        {
                            out |= &(a & b & c);
                        }
                    }
                }
            }
            out
        }
        4 => match (
            &line_matches[0],
            &line_matches[1],
            &line_matches[2],
            &line_matches[3],
        ) {
            (Some(a), Some(b), Some(c), Some(d)) => a & b & c & d,
            _ => RoaringBitmap::new(),
        },
        _ => RoaringBitmap::new(),
    }
}

fn bitmap_intersect_buckets_on_line(
    state: &UniquesIndex,
    line: EffectLine,
    triggers: &[u32],
    conditions: &[u32],
    outputs: &[u32],
) -> Option<RoaringBitmap> {
    let mut groups: Vec<RoaringBitmap> = Vec::new();
    if !triggers.is_empty() {
        groups.push(crate::index::unified_effects::union_unique_on_line(
            state, line, triggers,
        ));
    }
    if !conditions.is_empty() {
        groups.push(crate::index::unified_effects::union_unique_on_line(
            state, line, conditions,
        ));
    }
    if !outputs.is_empty() {
        groups.push(crate::index::unified_effects::union_unique_on_line(
            state, line, outputs,
        ));
    }
    let mut it = groups.into_iter();
    let mut bmp = it.next()?;
    for g in it {
        bmp &= g;
    }
    Some(bmp)
}

pub(crate) fn card_v2_from_index(
    state: &UniquesIndex,
    card_index: u32,
    debug_bga_trigram: bool,
) -> QueryResult<CardV2> {
    let reference = state
        .decode_reference(card_index)
        .map_err(|e| QueryError::invalid(format!("failed to decode reference for card_index {card_index}: {e}")))?;

    let view = state
        .card_view(card_index)
        .ok_or_else(|| QueryError::invalid(format!("missing compact record for card_index {card_index}")))?;

    let family = state
        .catalog()
        .family_for_bit(card_index)
        .map_err(|e| QueryError::invalid(format!("family lookup for card_index {card_index}: {e}")))?;

    let faction_code = Faction::from_faction_code(view.faction_code())
        .map(Faction::reference)
        .unwrap_or("UN")
        .to_string();
    let faction_name = index_core::faction_display_name(&faction_code)
        .unwrap_or("")
        .to_string();

    Ok(CardV2 {
        reference,
        name: family.name.clone(),
        artist: family.artist.clone(),
        artists: state.artist_credits.searchable_names(&family.artist),
        set: CardSetV2::from(&family.set),
        card_sub_types: family
            .card_sub_types
            .iter()
            .map(|st| CardSubTypeV2 {
                reference: st.reference.clone(),
                name: st.name.clone(),
            })
            .collect(),
        main_cost: Some(view.main_cost()),
        recall_cost: Some(view.recall_cost()),
        forest_power: Some(view.forest_power()),
        mountain_power: Some(view.mountain_power()),
        ocean_power: Some(view.ocean_power()),
        faction: CardFaction {
            code: faction_code,
            name: faction_name,
        },
        main_effect: build_main_effect_localized(state, &view),
        echo_effect: build_echo_effect_localized(state, &view),
        collector_number: build_collector_number(family, card_index),
        card_type: None,
        rarity: None,
        product: None,
        is_serialized: None,
        is_banned: None,
        is_errated: None,
        is_suspended: None,
        permanent: None,
        reserve: None,
        legal_formats: None,
        has_community_images: false,
        image_version: 0,
        debug_bga_trigram: debug_bga_trigram.then(|| build_debug_bga_trigram(&view)),
        abilities: build_abilities(state, &view),
    })
}

pub fn rarity_v2_from_code(code: &str) -> CardRarityV2 {
    match code {
        "C" | "COMMON" => CardRarityV2 {
            reference: "COMMON".to_string(),
            name: "Common".to_string(),
        },
        "R" | "RARE" => CardRarityV2 {
            reference: "RARE".to_string(),
            name: "Rare".to_string(),
        },
        "E" | "EXALTED" => CardRarityV2 {
            reference: "EXALTED".to_string(),
            name: "Exalted".to_string(),
        },
        "U" | "UNIQUE" => CardRarityV2 {
            reference: "UNIQUE".to_string(),
            name: "Unique".to_string(),
        },
        other => CardRarityV2 {
            reference: other.to_string(),
            name: other.to_string(),
        },
    }
}

/// Populate unified-search metadata (`rarity`, `cardType`, `isBanned`, `isErrated`, `isSuspended`,
/// `legalFormats`) onto a `CardV2` built for a unique card.
pub fn enrich_unique_card_v2(
    card: &mut CardV2,
    card_index: u32,
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    formats: &FormatIndex,
) {
    card.rarity = Some(rarity_v2_from_code("U"));
    let ct_names = nonunique
        .and_then(|nu| nu.card_types_i18n.get("CHARACTER"))
        .cloned()
        .unwrap_or_else(|| {
            let mut m = BTreeMap::new();
            m.insert("en_US".to_string(), "Character".to_string());
            m
        });
    card.card_type = Some(CardTypeV2 {
        reference: "CHARACTER".to_string(),
        name: ct_names,
    });
    card.product = Some("B".to_string());
    card.is_serialized = Some(false);
    card.is_banned = Some(index.banned().contains(card_index));
    card.is_errated = Some(index.errated().contains(card_index));
    card.is_suspended = Some(index.suspended().contains(card_index));
    card.legal_formats = formats.unique_legal_formats(card_index);
}

/// Assemble a full `CardV2` for a non-unique print in `NonUniqueQueryIndex`.
pub fn nonunique_card_v2(
    nu: &NonUniqueQueryIndex,
    print_index: u32,
    families: &BTreeMap<i64, FamilyCatalogEntry>,
    subtype_names: &BTreeMap<String, BTreeMap<String, String>>,
    formats: &FormatIndex,
    aliases: &index_core::idgd_collapse::IdGdAliasMap,
) -> Option<CardV2> {
    let reference = nu.reference_for(print_index)?.to_string();
    let legal_formats = formats.nonunique_legal_formats(print_index);
    if let Some(meta) = nu.print_for(print_index) {
        let fam = families.get(&meta.card_family_id);
        let name = fam.map(|f| f.name.clone()).unwrap_or_default();
        let faction_name = index_core::faction_display_name(&meta.faction)
            .unwrap_or("")
            .to_string();
        let card_type_ref = if !meta.card_type.is_empty() {
            meta.card_type.clone()
        } else {
            fam.map(|f| f.card_type.clone()).unwrap_or_default()
        };
        let card_type = if card_type_ref.is_empty() {
            None
        } else {
            let ct_name = nu
                .card_types_i18n
                .get(&card_type_ref)
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = BTreeMap::new();
                    m.insert("en_US".to_string(), card_type_ref.clone());
                    m
                });
            Some(CardTypeV2 {
                reference: card_type_ref,
                name: ct_name,
            })
        };
        let card_sub_types = meta
            .card_sub_types
            .iter()
            .map(|r| CardSubTypeV2 {
                reference: r.clone(),
                name: subtype_names.get(r).cloned().unwrap_or_else(|| {
                    let mut m = BTreeMap::new();
                    m.insert("en_US".to_string(), r.clone());
                    m
                }),
            })
            .collect();
        let abilities = build_nonunique_abilities(nu, &meta.abilities, aliases);

        Some(CardV2 {
            reference,
            name,
            artist: meta.artist.clone(),
            artists: nu.artist_credits.searchable_names(&meta.artist),
            set: CardSetV2 {
                reference: meta.set.clone(),
                name: meta.set_name.clone(),
                code: meta.set_code.clone(),
            },
            card_sub_types,
            main_cost: meta.main_cost,
            recall_cost: meta.recall_cost,
            forest_power: meta.forest_power,
            mountain_power: meta.mountain_power,
            ocean_power: meta.ocean_power,
            faction: CardFaction {
                code: meta.faction.clone(),
                name: faction_name,
            },
            main_effect: meta.main_effect.clone(),
            echo_effect: meta.echo_effect.clone(),
            collector_number: meta.collector_number.clone(),
            card_type,
            rarity: Some(rarity_v2_from_code(&meta.rarity)),
            product: Some(meta.product.clone()),
            is_serialized: Some(meta.is_serialized),
            is_banned: Some(meta.is_banned),
            is_errated: Some(meta.is_errated),
            is_suspended: Some(meta.is_suspended),
            permanent: meta.permanent,
            reserve: meta.reserve,
            legal_formats,
            has_community_images: meta.has_community_images,
            image_version: meta.image_version,
            debug_bga_trigram: None,
            abilities,
        })
    } else {
        // Fallback when legacy index lacks `prints.json`.
        let fields = nu.fields_for(print_index)?;
        let faction_code = nu
            .faction
            .iter()
            .find_map(|(k, b)| b.contains(print_index).then(|| k.clone()))
            .unwrap_or_default();
        let faction_name = index_core::faction_display_name(&faction_code)
            .unwrap_or("")
            .to_string();
        let rarity_code = index_core::nonunique::rarity_reference_from_code(fields.rarity_code)
            .unwrap_or("");
        let product_code = index_core::nonunique::product_reference_from_code(fields.product_code)
            .unwrap_or("");
        let set_ref = nu
            .set
            .iter()
            .find_map(|(k, b)| b.contains(print_index).then(|| k.clone()))
            .unwrap_or_default();
        let fam_id = nu
            .family
            .iter()
            .find_map(|(k, b)| b.contains(print_index).then(|| k.parse::<i64>().ok()).flatten());
        let fam = fam_id.and_then(|id| families.get(&id));
        let card_type_ref = nu
            .card_type
            .iter()
            .find_map(|(k, b)| b.contains(print_index).then(|| k.clone()))
            .or_else(|| fam.map(|f| f.card_type.clone()))
            .unwrap_or_default();
        let card_type = (!card_type_ref.is_empty()).then(|| CardTypeV2 {
            reference: card_type_ref.clone(),
            name: nu
                .card_types_i18n
                .get(&card_type_ref)
                .cloned()
                .unwrap_or_default(),
        });

        Some(CardV2 {
            reference,
            name: fam.map(|f| f.name.clone()).unwrap_or_default(),
            artist: String::new(),
            artists: Vec::new(),
            set: CardSetV2 {
                name: set_ref.clone(),
                code: index_core::set_code(&set_ref).map(str::to_string),
                reference: set_ref,
            },
            card_sub_types: Vec::new(),
            main_cost: Some(fields.main_cost),
            recall_cost: Some(fields.recall_cost),
            forest_power: Some(fields.forest_power),
            mountain_power: Some(fields.mountain_power),
            ocean_power: Some(fields.ocean_power),
            faction: CardFaction {
                code: faction_code,
                name: faction_name,
            },
            main_effect: BTreeMap::new(),
            echo_effect: BTreeMap::new(),
            collector_number: None,
            card_type,
            rarity: (!rarity_code.is_empty()).then(|| rarity_v2_from_code(rarity_code)),
            product: (!product_code.is_empty()).then(|| product_code.to_string()),
            is_serialized: Some(fields.is_serialized),
            is_banned: Some(nu.banned.contains(print_index)),
            is_errated: Some(nu.errated.contains(print_index)),
            is_suspended: Some(nu.suspended.contains(print_index)),
            permanent: None,
            reserve: None,
            legal_formats,
            has_community_images: false,
            image_version: 0,
            debug_bga_trigram: None,
            abilities: Vec::new(),
        })
    }
}

fn build_nonunique_abilities(
    nu: &NonUniqueQueryIndex,
    lines: &[index_core::nonunique::NonUniqueAbilityLine],
    aliases: &index_core::idgd_collapse::IdGdAliasMap,
) -> Vec<CardAbilityV2> {
    let element = |id: Option<u32>| -> Option<CardAbilityElementV2> {
        let raw_id = id?;
        let id_gd = aliases.resolve(raw_id);
        let text = nu
            .idgd_by_id
            .get(&raw_id)
            .or_else(|| nu.idgd_by_id.get(&id_gd))
            .and_then(|&idx| nu.idgd_catalog.get(idx))
            .map(|entry| {
                entry
                    .translations
                    .iter()
                    .filter(|(_, v)| {
                        !v.trim().is_empty() && !index_core::effect_text::is_empty_sentinel(v)
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        Some(CardAbilityElementV2 { id_gd, text })
    };
    let mut main_out = Vec::new();
    let mut echo_out = Vec::new();
    for l in lines {
        let trigger = element(l.trigger);
        let condition = element(l.condition);
        let output = element(l.output);
        if trigger.is_none() && condition.is_none() && output.is_none() {
            continue;
        }
        let ab = CardAbilityV2 {
            kind: if l.is_echo {
                CardAbilityKind::Echo
            } else {
                CardAbilityKind::Main
            },
            line: l.line,
            trigger,
            condition,
            output,
        };
        if l.is_echo {
            echo_out.push(ab);
        } else {
            main_out.push(ab);
        }
    }
    main_out.extend(echo_out);
    main_out
}

pub fn subtype_names_from_index(index: &UniquesIndex) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for fam in &index.catalog().families {
        for st in &fam.card_sub_types {
            let key = st.reference.trim().to_ascii_uppercase();
            if !key.is_empty() && !map.contains_key(&key) {
                map.insert(key, st.name.clone());
            }
        }
    }
    map
}

/// `SET-FAMILY-U-UID` (e.g. `BTG-011-U-5`) — `None` if either `set.code` or
/// `collector_family_number` is missing (e.g. legacy indexes built before collector-number
/// ingestion).
fn build_collector_number(family: &index_core::catalog::FamilyEntry, card_index: u32) -> Option<String> {
    let code = family.set.code.as_deref()?;
    let family_collector_number = family.collector_family_number.as_deref()?;
    let unique_id = card_index - family.start_bit + 1;
    Some(format!("{code}-{family_collector_number}-U-{unique_id}"))
}

fn first_match_in_range(bitmap: &RoaringBitmap, start: u32, end: u32) -> Option<u32> {
    bitmap.range(start..end).next()
}

fn family_match_from_index(
    state: &UniquesIndex,
    card_index: u32,
    family_id: &str,
    count: u64,
) -> QueryResult<FamilyMatchV2> {
    let reference = state
        .decode_reference(card_index)
        .map_err(|e| QueryError::invalid(format!("failed to decode reference for card_index {card_index}: {e}")))?;

    let family = state
        .catalog()
        .family_for_bit(card_index)
        .map_err(|e| QueryError::invalid(format!("family lookup for card_index {card_index}: {e}")))?;

    Ok(FamilyMatchV2 {
        family_id: family_id.to_string(),
        count,
        reference,
        name: family.name.clone(),
    })
}

/// `page` is 1-indexed and always applied (defaulting to page 1) so `withFamilies` slices matching
/// families by `page` and `limit` rather than returning an unbounded response.
pub(crate) fn families_from_bitmap(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    page: Option<u32>,
    limit: usize,
) -> QueryResult<(Vec<FamilyMatchV2>, Vec<u32>)> {
    // Matching families are found by walking `family_span_groups()` (bounded by family count,
    // not by how many cards matched), so this pass stays cheap even for a huge bitmap. Only the
    // page we're about to return goes through `family_match_from_index` below, which does real
    // work (catalog/reference lookups).
    let mut matches = Vec::new();
    for group in state.family_span_groups() {
        let count = bitmap.range_cardinality(group.range_start..group.range_end);
        if count == 0 {
            continue;
        }
        let Some(card_index) =
            first_match_in_range(bitmap, group.range_start, group.range_end)
        else {
            continue;
        };
        matches.push((group, count, card_index));
    }

    let start = (page.unwrap_or(1).saturating_sub(1) as usize).saturating_mul(limit);
    let mut families = Vec::new();
    let mut example_indices = Vec::new();
    for (group, count, card_index) in matches.into_iter().skip(start).take(limit) {
        families.push(family_match_from_index(
            state,
            card_index,
            &group.family_id,
            count,
        )?);
        example_indices.push(card_index);
    }
    Ok((families, example_indices))
}

pub(crate) fn cards_from_indices(
    state: &UniquesIndex,
    indices: &[u32],
    debug_bga_trigram: bool,
) -> QueryResult<Vec<CardV2>> {
    indices
        .iter()
        .map(|&card_index| card_v2_from_index(state, card_index, debug_bga_trigram))
        .collect()
}

#[cfg(test)]
pub(crate) fn page_cards_v2(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    cursor: Option<u32>,
    page: Option<u32>,
    limit: usize,
    debug_bga_trigram: bool,
) -> QueryResult<(Vec<CardV2>, Option<u32>)> {
    page_cards_v2_sorted(state, bitmap, cursor, page, limit, None, debug_bga_trigram)
}

pub(crate) fn page_cards_v2_sorted(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    cursor: Option<u32>,
    page: Option<u32>,
    limit: usize,
    sort: Option<&CardsSort>,
    debug_bga_trigram: bool,
) -> QueryResult<(Vec<CardV2>, Option<u32>)> {
    if let Some(sort) = sort {
        let offset = page
            .map(|p| (p.saturating_sub(1) as usize).saturating_mul(limit))
            .unwrap_or_else(|| cursor.unwrap_or(0) as usize);
        let (cards, next_offset_cursor) =
            page_sorted_cards(state, bitmap, offset, limit, sort, debug_bga_trigram)?;
        let next_cursor = if page.is_none() {
            next_offset_cursor
        } else {
            None
        };
        return Ok((cards, next_cursor));
    }

    let indices = window_indices(bitmap, cursor, page, limit);
    let out = cards_from_indices(state, &indices, debug_bga_trigram)?;

    // The "there's more, here's where to resume" cursor only makes sense for the legacy scheme —
    // page-based pagination doesn't need it, the client just requests `page + 1` directly.
    let next_cursor = if page.is_none() && out.len() == limit {
        indices.last().copied()
    } else {
        None
    };

    Ok((out, next_cursor))
}
fn collect_sorted_stat_indices(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    field: StatField,
    dir: SortDir,
    offset: usize,
    limit: usize,
) -> QueryResult<Vec<u32>> {
    let Some(buckets) = state.stats().get(&field) else {
        return Err(QueryError::invalid(format!(
            "missing stats index for {field:?}"
        )));
    };

    let mut remaining_skip = offset as u64;
    let mut out = Vec::with_capacity(limit);
    let bucket_order: [usize; 16] = match dir {
        SortDir::Asc => std::array::from_fn(|i| i),
        SortDir::Desc => std::array::from_fn(|i| 15 - i),
    };

    for val_idx in bucket_order {
        if out.len() >= limit {
            break;
        }
        let sub = bitmap & &buckets[val_idx];
        let count = sub.len();
        if count == 0 {
            continue;
        }
        if remaining_skip >= count {
            remaining_skip -= count;
            continue;
        }
        let need = limit - out.len();
        if remaining_skip == 0 {
            out.extend(sub.iter().take(need));
        } else if let Some(start_bit) = sub.select(remaining_skip as u32) {
            out.extend(sub.range(start_bit..).take(need));
        }
        remaining_skip = 0;
    }

    Ok(out)
}

fn family_ranges_for_sort<'a>(
    state: &'a UniquesIndex,
    field: &SortField,
    dir: SortDir,
) -> (&'a [FamilySpanRange], bool, bool) {
    let fsi = state.family_sort_index();
    match (field, dir) {
        (SortField::SetDate, SortDir::Asc) => (&fsi.set_date_asc, false, false),
        (SortField::SetDate, SortDir::Desc) => (&fsi.set_date_desc, false, false),
        (SortField::Collector, SortDir::Asc) => (&fsi.collector_asc, false, false),
        (SortField::Collector, SortDir::Desc) => (&fsi.collector_asc, true, true),
        (SortField::Reference, SortDir::Asc) => (&fsi.reference_asc, false, false),
        (SortField::Reference, SortDir::Desc) => (&fsi.reference_asc, true, true),
        (SortField::Name(locale), SortDir::Asc) => (
            fsi.name_asc_by_locale
                .get(locale)
                .or_else(|| fsi.name_asc_by_locale.get("en_US"))
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            false,
            false,
        ),
        (SortField::Name(locale), SortDir::Desc) => (
            fsi.name_asc_by_locale
                .get(locale)
                .or_else(|| fsi.name_asc_by_locale.get("en_US"))
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            true,
            true,
        ),
        _ => (&[], false, false),
    }
}

fn collect_sorted_family_indices(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    field: &SortField,
    dir: SortDir,
    offset: usize,
    limit: usize,
) -> Vec<u32> {
    let (ranges, reverse_ranges, reverse_within_family) =
        family_ranges_for_sort(state, field, dir);
    let mut remaining_skip = offset as u64;
    let mut out = Vec::with_capacity(limit);

    let iter: Box<dyn Iterator<Item = &FamilySpanRange>> = if reverse_ranges {
        Box::new(ranges.iter().rev())
    } else {
        Box::new(ranges.iter())
    };

    for range in iter {
        if out.len() >= limit {
            break;
        }
        let count = bitmap.range_cardinality(range.start..range.end);
        if count == 0 {
            continue;
        }
        if remaining_skip >= count {
            remaining_skip -= count;
            continue;
        }
        let need = limit - out.len();
        let skip = remaining_skip as usize;
        remaining_skip = 0;
        if reverse_within_family {
            out.extend(bitmap.range(range.start..range.end).rev().skip(skip).take(need));
        } else {
            out.extend(bitmap.range(range.start..range.end).skip(skip).take(need));
        }
    }

    out
}

fn page_sorted_cards(
    state: &UniquesIndex,
    bitmap: &RoaringBitmap,
    offset: usize,
    limit: usize,
    sort: &CardsSort,
    debug_bga_trigram: bool,
) -> QueryResult<(Vec<CardV2>, Option<u32>)> {
    let total = bitmap.len();
    if (offset as u64) >= total || limit == 0 {
        return Ok((Vec::new(), None));
    }

    let indices = match &sort.field {
        SortField::MainCost => {
            collect_sorted_stat_indices(state, bitmap, StatField::MainCost, sort.dir, offset, limit)?
        }
        SortField::RecallCost => {
            collect_sorted_stat_indices(state, bitmap, StatField::RecallCost, sort.dir, offset, limit)?
        }
        SortField::ForestPower => {
            collect_sorted_stat_indices(state, bitmap, StatField::ForestPower, sort.dir, offset, limit)?
        }
        SortField::MountainPower => {
            collect_sorted_stat_indices(state, bitmap, StatField::MountainPower, sort.dir, offset, limit)?
        }
        SortField::OceanPower => {
            collect_sorted_stat_indices(state, bitmap, StatField::OceanPower, sort.dir, offset, limit)?
        }
        SortField::SetDate | SortField::Collector | SortField::Reference | SortField::Name(_) => {
            collect_sorted_family_indices(state, bitmap, &sort.field, sort.dir, offset, limit)
        }
    };

    let cards = cards_from_indices(state, &indices, debug_bga_trigram)?;
    let next_offset = offset + indices.len();
    let next_cursor = if !indices.is_empty() && (next_offset as u64) < total {
        Some(next_offset as u32)
    } else {
        None
    };

    Ok((cards, next_cursor))
}

/// `limit` elements from `bitmap`, starting either:
/// - at `page` (1-indexed) via `select` — direct access to any page's rank, no need to have seen
///   previous pages (this is what lets a client jump straight to page 12); or
/// - strictly after `cursor` via `advance_to` — legacy resume-by-last-index, still avoiding a scan
///   from the start even though the caller must already hold that cursor; or
/// - from the very first element when neither is given.
///
/// `page` and `cursor` are mutually exclusive (rejected at parse time); `page` wins here if both
/// somehow reach this function.
fn window_indices(
    bitmap: &RoaringBitmap,
    cursor: Option<u32>,
    page: Option<u32>,
    limit: usize,
) -> Vec<u32> {
    if let Some(page) = page {
        let start_rank = page.saturating_sub(1).saturating_mul(limit as u32);
        return match bitmap.select(start_rank) {
            Some(first) => {
                let mut it = bitmap.iter();
                it.advance_to(first);
                it.take(limit).collect()
            }
            None => Vec::new(),
        };
    }

    let mut it = bitmap.iter();
    if let Some(c) = cursor {
        it.advance_to(c.saturating_add(1));
    }
    it.take(limit).collect()
}

fn build_debug_bga_trigram(view: &index_core::compact::CompactCardView<'_>) -> String {
    let mut triplets: Vec<String> = Vec::new();
    for g in 0..index_core::compact::MAIN_EFFECT_COUNT {
        if let Some(triplet) = format_tco_triplet(view.main_effect_group(g)) {
            triplets.push(triplet);
        }
    }
    if let Some(triplet) = format_tco_triplet(view.echo_effect()) {
        triplets.push(triplet);
    }
    triplets.join(";")
}

fn format_tco_triplet([t, c, o]: [u16; 3]) -> Option<String> {
    if t == 0 && c == 0 && o == 0 {
        return None;
    }
    Some(format!("{t}/{c}/{o}"))
}

fn build_main_effect_localized(
    state: &UniquesIndex,
    view: &index_core::compact::CompactCardView<'_>,
) -> BTreeMap<String, String> {
    let groups: [[u16; 3]; index_core::compact::MAIN_EFFECT_COUNT] = [
        view.main_effect_group(0),
        view.main_effect_group(1),
        view.main_effect_group(2),
        view.main_effect_group(3),
    ];

    let mut locales: BTreeMap<String, ()> = BTreeMap::new();
    locales.insert("en_US".to_string(), ());
    for [t, c, o] in groups {
        for id in [t, c, o] {
            if id == 0 {
                continue;
            }
            if let Some(entry) = state.idgd_entry(state.resolve_id_gd(id as u32)) {
                for k in entry.translations.keys() {
                    locales.insert(k.clone(), ());
                }
            }
        }
    }

    let mut out = BTreeMap::new();
    for locale in locales.keys() {
        let mut lines: Vec<String> = Vec::new();
        for [t, c, o] in groups {
            if let Some(line) = build_effect_line_localized(state, [t, c, o], locale) {
                lines.push(line);
            }
        }
        if !lines.is_empty() {
            out.insert(locale.clone(), lines.join("  "));
        }
    }
    out
}

fn build_echo_effect_localized(
    state: &UniquesIndex,
    view: &index_core::compact::CompactCardView<'_>,
) -> BTreeMap<String, String> {
    let [t, c, o] = view.echo_effect();

    let mut locales: BTreeMap<String, ()> = BTreeMap::new();
    locales.insert("en_US".to_string(), ());
    for id in [t, c, o] {
        if id == 0 {
            continue;
        }
        if let Some(entry) = state.idgd_entry(state.resolve_id_gd(id as u32)) {
            for k in entry.translations.keys() {
                locales.insert(k.clone(), ());
            }
        }
    }

    let mut out = BTreeMap::new();
    for locale in locales.keys() {
        if let Some(line) = build_effect_line_localized(state, [t, c, o], locale) {
            out.insert(locale.clone(), line);
        }
    }
    out
}

fn build_effect_line_localized(
    state: &UniquesIndex,
    [t, c, o]: [u16; 3],
    locale: &str,
) -> Option<String> {
    if t == 0 && c == 0 && o == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for id in [t, c, o] {
        if id == 0 {
            continue;
        }
        let text = state
            .idgd_entry(state.resolve_id_gd(id as u32))
            .map(|entry| pick_translation(&entry.translations, locale))
            .unwrap_or_default();
        if !text.is_empty() && !index_core::effect_text::is_empty_sentinel(&text) {
            parts.push(text);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn pick_translation(map: &BTreeMap<String, index_core::card::LocaleText>, locale: &str) -> String {
    if let Some(t) = map.get(locale) {
        return t.text.clone();
    }
    if let Some(t) = map.get("en_US") {
        return t.text.clone();
    }
    map.values().next().map(|t| t.text.clone()).unwrap_or_default()
}

/// Structured abilities of a unique: one entry per non-empty `[T, C, O]` group of the compact
/// record (main M1..M3, then echo). Slots are positional (see `compact::set_group_from_effect`),
/// so the element kind comes from the slot, not from a catalog lookup. Ids are resolved through
/// the alias map so they match `/api/v2/effects` and the `effect[N][t|c|o]` filters.
fn build_abilities(
    state: &UniquesIndex,
    view: &index_core::compact::CompactCardView<'_>,
) -> Vec<CardAbilityV2> {
    let element = |id: u16| -> Option<CardAbilityElementV2> {
        if id == 0 {
            return None;
        }
        let id_gd = state.resolve_id_gd(id as u32);
        let text = state
            .idgd_entry(id_gd)
            .map(|entry| {
                entry
                    .translations
                    .iter()
                    .filter(|(_, t)| {
                        !t.text.is_empty() && !index_core::effect_text::is_empty_sentinel(&t.text)
                    })
                    .map(|(locale, t)| (locale.clone(), t.text.clone()))
                    .collect()
            })
            .unwrap_or_default();
        Some(CardAbilityElementV2 { id_gd, text })
    };
    let ability = |kind: CardAbilityKind, line: u8, [t, c, o]: [u16; 3]| -> Option<CardAbilityV2> {
        if t == 0 && c == 0 && o == 0 {
            return None;
        }
        Some(CardAbilityV2 {
            kind,
            line,
            trigger: element(t),
            condition: element(c),
            output: element(o),
        })
    };

    let mut out: Vec<CardAbilityV2> = (0..index_core::compact::MAIN_EFFECT_COUNT as u8)
        .filter_map(|g| ability(CardAbilityKind::Main, g + 1, view.main_effect_group(g as usize)))
        .collect();
    out.extend(ability(CardAbilityKind::Echo, 1, view.echo_effect()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::api::cards::parse::{parse_request, QueryMultiMap};
    use crate::http::api::cards::test_support::{test_state, test_state_with_sets};
    use crate::index::loader::{SET_CORE, SET_COREKS};
    use crate::http::api::cards::models::EffectCombineMode;
    use std::collections::HashMap;
    #[test]
    fn empty_name_treated_as_no_filter() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["   ".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        assert!(req.name.is_none());
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), state.index().manifest().total_bit_span as u64);
    }

    #[test]
    fn families_from_bitmap_merges_core_coreks_span() {
        let state = test_state_with_sets();
        let index = state.index();
        let groups = index.family_span_groups();
        assert_eq!(groups.len(), 2);
        let ax01 = groups.iter().find(|g| g.family_id == "AX_01").unwrap();
        assert_eq!(ax01.range_start, 0);
        assert_eq!(ax01.range_end, 10);

        let mut bmp = RoaringBitmap::new();
        bmp.insert(1);
        bmp.insert(6);

        let (families, ensure) = families_from_bitmap(state.index().as_ref(), &bmp, None, 50).unwrap();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].family_id, "AX_01");
        assert_eq!(families[0].count, 2);
        assert_eq!(families[0].reference, "ALT_CORE_B_AX_01_U_2");
        assert_eq!(
            families[0].name.get("en_US").map(String::as_str),
            Some("Kelon Elemental")
        );

        let cards = cards_from_indices(state.index().as_ref(), &ensure, false).unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].reference, families[0].reference);
    }


    #[test]
    fn cards_from_indices_matches_families_only() {
        let state = test_state_with_sets();
        let mut bmp = RoaringBitmap::new();
        for i in 0..15 {
            bmp.insert(i);
        }
        let (families, ensure) = families_from_bitmap(state.index().as_ref(), &bmp, None, 50).unwrap();
        assert_eq!(families.len(), 2);

        let cards = cards_from_indices(state.index().as_ref(), &ensure, false).unwrap();
        assert_eq!(cards.len(), families.len());
        for (card, fam) in cards.iter().zip(&families) {
            assert_eq!(card.reference, fam.reference);
        }
    }


    #[test]
    fn effect0_matches_any_main_line() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.contains(2));
        assert!(bmp.contains(5));
        assert_eq!(bmp.len(), 2);
    }


    #[test]
    fn effect0_intersects_across_selectors_on_same_line() {
        let state = test_state();
        // trigger 24 exists on M2 for {2,5}; output 42 exists only on Ec for {5}.
        // Since effect[0] searches M1/M2/M3 and requires same-line intersection, there are no matches.
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("effect[0][o]".to_string(), vec!["42".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.is_empty());
    }


    #[test]
    fn effect_and_support_intersect() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("support[o]".to_string(), vec!["42".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(!bmp.contains(2));
        assert!(bmp.contains(5));
        assert_eq!(bmp.len(), 1);
    }


    #[test]
    fn card_v2_includes_family_metadata() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("limit".to_string(), vec!["1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        let (page, _) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, false).unwrap();
        let card = &page[0];
        assert_eq!(card.name.get("en_US").map(String::as_str), Some("Test Card"));
        assert_eq!(card.artist, "Test Artist");
        assert_eq!(card.set.code.as_deref(), Some("BTG"));
        assert_eq!(card.faction.code, "AX");
        assert_eq!(card.faction.name, "Axiom");
        assert_eq!(card.card_sub_types[0].reference, "ENGINEER");
    }


    #[test]
    fn paging_uses_raw_card_index_cursor() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("limit".to_string(), vec!["1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();

        let (page1, cur1) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, false).unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(page1[0].reference, "ALT_TEST_B_AX_01_U_3"); // card_index 2 => unique_id 3
        assert_eq!(cur1, Some(2));

        let (page2, cur2) = page_cards_v2(state.index().as_ref(), &bmp, cur1, None, 1, false).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].reference, "ALT_TEST_B_AX_01_U_6"); // card_index 5 => unique_id 6
        assert_eq!(cur2, Some(5));

        let (page3, cur3) = page_cards_v2(state.index().as_ref(), &bmp, cur2, None, 1, false).unwrap();
        assert!(page3.is_empty());
        assert_eq!(cur3, None);
    }

    #[test]
    fn page_param_matches_sequential_cursor_paging() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("limit".to_string(), vec!["1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();

        // Same two-card result set as `paging_uses_raw_card_index_cursor`, but accessed directly
        // by page (rank/select) instead of by walking cursors sequentially.
        let (page1, cur1) = page_cards_v2(state.index().as_ref(), &bmp, None, Some(1), 1, false).unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(page1[0].reference, "ALT_TEST_B_AX_01_U_3");
        assert_eq!(cur1, None, "page-based pagination doesn't need a cursor");

        let (page2, _) = page_cards_v2(state.index().as_ref(), &bmp, None, Some(2), 1, false).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].reference, "ALT_TEST_B_AX_01_U_6");

        // Page 3 doesn't exist for a 2-element bitmap at limit=1 — empty, not an error.
        let (page3, _) = page_cards_v2(state.index().as_ref(), &bmp, None, Some(3), 1, false).unwrap();
        assert!(page3.is_empty());
    }

    #[test]
    fn families_from_bitmap_paginates() {
        let state = test_state_with_sets();
        let mut bmp = RoaringBitmap::new();
        for i in 0..15 {
            bmp.insert(i);
        }

        let (all, _) = families_from_bitmap(state.index().as_ref(), &bmp, None, 50).unwrap();
        assert_eq!(all.len(), 2, "sanity: two families match in this fixture");

        let (page1, _) = families_from_bitmap(state.index().as_ref(), &bmp, Some(1), 1).unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(page1[0].family_id, all[0].family_id);

        let (page2, _) = families_from_bitmap(state.index().as_ref(), &bmp, Some(2), 1).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].family_id, all[1].family_id);

        let (page3, _) = families_from_bitmap(state.index().as_ref(), &bmp, Some(3), 1).unwrap();
        assert!(page3.is_empty());
    }

    #[test]
    fn set_filter_uses_combined_core_coreks_bitmap() {
        let state = test_state_with_sets();
        let index = state.index();
        let bitmaps = index.set_bitmaps();

        let manual = bitmaps.by_set[SET_CORE].clone() | bitmaps.by_set[SET_COREKS].clone();
        let combined = bitmaps.core_and_coreks.as_ref().unwrap();
        assert_eq!(manual, *combined);

        let mut params: QueryMultiMap = HashMap::new();
        params.insert("set[]".to_string(), vec!["CORE".to_string(), "COREKS".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp, *combined);
        assert_eq!(bmp.len(), 10);

        let mut single: QueryMultiMap = HashMap::new();
        single.insert("set[]".to_string(), vec!["CORE".to_string()]);
        let req_single = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &single).unwrap();
        let bmp_single = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req_single).unwrap();
        assert_eq!(bmp_single.len(), 5);
        assert!(bmp_single.contains(0));
        assert!(!bmp_single.contains(5));

        let mut three: QueryMultiMap = HashMap::new();
        three.insert(
            "set[]".to_string(),
            vec!["CORE".to_string(), "COREKS".to_string(), "ALIZE".to_string()],
        );
        let req_three = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &three).unwrap();
        let bmp_three = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req_three).unwrap();
        assert_eq!(bmp_three.len(), 15);
    }


    #[test]
    fn set_only_query_without_other_filters() {
        let state = test_state_with_sets();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("set[]".to_string(), vec!["ALIZE".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 5);
        for i in 10..15 {
            assert!(bmp.contains(i));
        }
    }


    #[test]
    fn name_contains_case_insensitive() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["test card".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 10);
    }


    #[test]
    fn name_matches_any_locale() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["kelon".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 10);
    }


    #[test]
    fn name_folds_unicode_diacritics() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["elementaire".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(
            bmp.len(),
            10,
            "elementaire should match fr_FR Élémentaire de Kélon"
        );
    }


    #[test]
    fn name_no_match_returns_empty_bitmap() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["zzzzz".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.is_empty());
    }


    #[test]
    fn name_only_query_without_other_filters() {
        let state = test_state_with_sets();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["Kelon".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 10);
        for i in 0..10 {
            assert!(bmp.contains(i));
        }
        assert!(!bmp.contains(10));
    }


    #[test]
    fn name_combined_with_set_filter() {
        let state = test_state_with_sets();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("name".to_string(), vec!["Kelon".to_string()]);
        params.insert("set[]".to_string(), vec!["CORE".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 5);
        for i in 0..5 {
            assert!(bmp.contains(i));
        }
        assert!(!bmp.contains(5));
    }


    #[test]
    fn no_filters_returns_all_cards() {
        let state = test_state();
        let params: QueryMultiMap = HashMap::new();
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), state.index().manifest().total_bit_span as u64);
        for i in 0..state.index().manifest().total_bit_span {
            assert!(bmp.contains(i));
        }
    }


    #[test]
    fn match_count_two_requires_two_lines() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["25".to_string()]);
        params.insert("effect[0][c]".to_string(), vec!["192".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.contains(7));
        assert!(bmp.contains(8));
        assert_eq!(bmp.len(), 2);

        let mut params2: QueryMultiMap = HashMap::new();
        params2.insert("effect[0][t]".to_string(), vec!["25".to_string()]);
        params2.insert("effect[0][c]".to_string(), vec!["192".to_string()]);
        params2.insert("effect[0][matchCount]".to_string(), vec!["2".to_string()]);
        let req2 = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params2).unwrap();
        let bmp2 = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req2).unwrap();
        assert!(bmp2.contains(7));
        assert!(!bmp2.contains(8));
        assert_eq!(bmp2.len(), 1);
    }

    #[test]
    fn match_count_three_requires_all_main_lines() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["25".to_string()]);
        params.insert("effect[0][c]".to_string(), vec!["192".to_string()]);
        params.insert("effect[0][matchCount]".to_string(), vec!["3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.is_empty());
    }

    #[test]
    fn multiple_effect_slots_combine_with_effect_mode() {
        let state = test_state();
        // slot 0: trigger 24 on M2 -> {2,5}; slot 1: output 90 on M1 -> {2}
        let mut and_params: QueryMultiMap = HashMap::new();
        and_params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        and_params.insert("effect[1][o]".to_string(), vec!["90".to_string()]);
        and_params.insert("effectMode".to_string(), vec!["and".to_string()]);
        let and_req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &and_params).unwrap();
        let and_bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &and_req).unwrap();
        assert!(and_bmp.contains(2));
        assert!(!and_bmp.contains(5));
        assert_eq!(and_bmp.len(), 1);

        let mut or_params: QueryMultiMap = HashMap::new();
        or_params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        or_params.insert("effect[1][o]".to_string(), vec!["90".to_string()]);
        or_params.insert("effectMode".to_string(), vec!["or".to_string()]);
        let or_req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &or_params).unwrap();
        let or_bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &or_req).unwrap();
        assert!(or_bmp.contains(2));
        assert!(or_bmp.contains(5));
        assert_eq!(or_bmp.len(), 2);

        // default effectMode is and
        let mut default_params: QueryMultiMap = HashMap::new();
        default_params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        default_params.insert("effect[1][o]".to_string(), vec!["90".to_string()]);
        let default_req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &default_params).unwrap();
        assert_eq!(default_req.filters.effect_mode, EffectCombineMode::And);
        let default_bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &default_req).unwrap();
        assert_eq!(default_bmp.len(), 1);
        assert!(default_bmp.contains(2));
    }


    #[test]
    fn bitmap_intersects_with_faction_and_cost() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        // base ability query matches {2,5}
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        // faction AX is {2,5}
        params.insert("faction[]".to_string(), vec!["AX".to_string()]);
        // recallCost==3 is {5}
        params.insert("recallCost".to_string(), vec!["3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(5));
    }


    #[test]
    fn forest_power_range_filters_bitmap() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("forestPower[gte]".to_string(), vec!["2".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(5));
    }

    #[test]
    fn mountain_power_exact_filters_bitmap() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("mountainPower".to_string(), vec!["2".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 2);
        assert!(bmp.contains(2));
        assert!(bmp.contains(5));
    }

    #[test]
    fn ocean_power_anyof_filters_bitmap() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("oceanPower[]".to_string(), vec!["0".to_string(), "1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 2);
        assert!(bmp.contains(2));
        assert!(bmp.contains(5));
    }

    #[test]
    fn debug_bga_trigram_includes_main_and_echo_tcos() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("limit".to_string(), vec!["1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        let (page, _) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, true).unwrap();
        assert_eq!(page[0].debug_bga_trigram.as_deref(), Some("24/191/90;24/0/42"));

        let (page, _) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, false).unwrap();
        assert!(page[0].debug_bga_trigram.is_none());
    }


    #[test]
    fn debug_bga_trigram_serializes_on_card() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("effect[0][t]".to_string(), vec!["24".to_string()]);
        params.insert("limit".to_string(), vec!["1".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        let (page, _) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, true).unwrap();
        let json = serde_json::to_value(&page[0]).unwrap();
        assert_eq!(json["debug_bga_trigram"], "24/191/90;24/0/42");
    }

    use crate::formats::{FormatIndex, FormatLoadStatus, LoadedFormat};

    #[test]
    fn format_include_ands_with_other_filters() {
        let state = test_state();
        let mut formats = FormatIndex::empty();
        let mut allowed = RoaringBitmap::new();
        allowed.insert_range(0..5);
        formats.by_id.insert(
            "std".into(),
            LoadedFormat {
                id: "std".into(),
                status: FormatLoadStatus::Ready {
                    negated: false,
                    bitmap: allowed,
                    nonunique_bitmap: RoaringBitmap::new(),
                    allow_all_nonuniques: true,
                    nonunique_excluded: RoaringBitmap::new(),
                },
            },
        );
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("format".to_string(), vec!["std".to_string()]);
        params.insert("faction[]".to_string(), vec!["AX".to_string()]);
        let req = parse_request(
            state.index().as_ref(),
            &formats,
            true,
            &state.snapshot().collections,
            &params,
        )
        .unwrap();
        let bmp = build_bitmap(
            state.index().as_ref(),
            &formats,
            &state.snapshot().collections,
            &req,
        )
        .unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(2));
    }

    #[test]
    fn format_exclude_subtracts_from_result() {
        let state = test_state();
        let mut formats = FormatIndex::empty();
        let mut excluded = RoaringBitmap::new();
        excluded.insert(2);
        formats.by_id.insert(
            "ban".into(),
            LoadedFormat {
                id: "ban".into(),
                status: FormatLoadStatus::Ready {
                    negated: true,
                    bitmap: excluded,
                    nonunique_bitmap: RoaringBitmap::new(),
                    allow_all_nonuniques: false,
                    nonunique_excluded: RoaringBitmap::new(),
                },
            },
        );
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("format".to_string(), vec!["ban".to_string()]);
        let req = parse_request(
            state.index().as_ref(),
            &formats,
            true,
            &state.snapshot().collections,
            &params,
        )
        .unwrap();
        let bmp = build_bitmap(
            state.index().as_ref(),
            &formats,
            &state.snapshot().collections,
            &req,
        )
        .unwrap();
        assert!(!bmp.contains(2));
        assert_eq!(bmp.len(), 9);
    }

    #[test]
    fn ref_filter_matches_explicit_references() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert(
            "ref".to_string(),
            vec!["ALT_TEST_B_AX_01_U_3,ALT_TEST_B_AX_01_U_6".to_string()],
        );
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.contains(2));
        assert!(bmp.contains(5));
        assert_eq!(bmp.len(), 2);
    }

    #[test]
    fn ref_filter_ignores_unknown_and_malformed_references() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert(
            "ref".to_string(),
            vec!["ALT_TEST_B_AX_01_U_3,ALT_BOGUS_B_ZZ_99_U_1,not-a-reference".to_string()],
        );
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert!(bmp.contains(2));
        assert_eq!(bmp.len(), 1);
    }

    #[test]
    fn ref_filter_combines_with_format_via_and() {
        let state = test_state();
        let mut formats = FormatIndex::empty();
        let mut allowed = RoaringBitmap::new();
        allowed.insert_range(0..5); // 0,1,2,3,4 -- excludes card_index 5
        formats.by_id.insert(
            "std".into(),
            LoadedFormat {
                id: "std".into(),
                status: FormatLoadStatus::Ready {
                    negated: false,
                    bitmap: allowed,
                    nonunique_bitmap: RoaringBitmap::new(),
                    allow_all_nonuniques: true,
                    nonunique_excluded: RoaringBitmap::new(),
                },
            },
        );

        let mut params: QueryMultiMap = HashMap::new();
        params.insert("format".to_string(), vec!["std".to_string()]);
        params.insert(
            "ref".to_string(),
            vec!["ALT_TEST_B_AX_01_U_3,ALT_TEST_B_AX_01_U_6".to_string()], // card_index 2, 5
        );
        let req = parse_request(
            state.index().as_ref(),
            &formats,
            true,
            &state.snapshot().collections,
            &params,
        )
        .unwrap();
        let bmp = build_bitmap(
            state.index().as_ref(),
            &formats,
            &state.snapshot().collections,
            &req,
        )
        .unwrap();
        // card_index 5 is requested via ref but excluded by the format's allowed range.
        assert!(bmp.contains(2));
        assert!(!bmp.contains(5));
        assert_eq!(bmp.len(), 1);
    }

    #[test]
    fn ref_filter_absent_does_not_restrict_results() {
        let state = test_state();
        let params: QueryMultiMap = HashMap::new();
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        assert!(req.refs.is_empty());
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), state.index().manifest().total_bit_span as u64);
    }

    #[test]
    fn sorted_stat_pagination_orders_buckets_and_paginates_across_pages() {
        let state = test_state();
        // stats[ForestPower] buckets in test_state: index 2 => 1, index 5 => 4.
        let mut bmp = RoaringBitmap::new();
        bmp.insert(2);
        bmp.insert(5);

        let desc = CardsSort {
            field: SortField::ForestPower,
            dir: SortDir::Desc,
        };
        let (p1, c1) = page_cards_v2_sorted(state.index().as_ref(), &bmp, None, None, 1, Some(&desc), false).unwrap();
        assert_eq!(p1.iter().map(|c| c.reference.as_str()).collect::<Vec<_>>(), vec!["ALT_TEST_B_AX_01_U_6"]);
        assert_eq!(c1, Some(1));

        let (p2, c2) = page_cards_v2_sorted(state.index().as_ref(), &bmp, c1, None, 1, Some(&desc), false).unwrap();
        assert_eq!(p2.iter().map(|c| c.reference.as_str()).collect::<Vec<_>>(), vec!["ALT_TEST_B_AX_01_U_3"]);
        assert_eq!(c2, None);

        let asc = CardsSort {
            field: SortField::ForestPower,
            dir: SortDir::Asc,
        };
        let (pa, ca) = page_cards_v2_sorted(state.index().as_ref(), &bmp, None, None, 2, Some(&asc), false).unwrap();
        assert_eq!(
            pa.iter().map(|c| c.reference.as_str()).collect::<Vec<_>>(),
            vec!["ALT_TEST_B_AX_01_U_3", "ALT_TEST_B_AX_01_U_6"]
        );
        assert_eq!(ca, None);
    }

    #[test]
    fn sorted_family_pagination_supports_set_date_name_and_reference() {
        let state = test_state_with_sets();
        let mut bmp = RoaringBitmap::new();
        bmp.insert(0);  // CORE family 01 ("Kelon Elemental")
        bmp.insert(5);  // COREKS family 01 ("Kelon Elemental")
        bmp.insert(10); // ALIZE family 02 ("Other Character")
        bmp.insert(11); // ALIZE family 02 ("Other Character")

        let set_desc = CardsSort {
            field: SortField::SetDate,
            dir: SortDir::Desc,
        };
        let (p1, cur1) = page_cards_v2_sorted(state.index().as_ref(), &bmp, None, None, 2, Some(&set_desc), false).unwrap();
        assert_eq!(p1[0].set.reference, "ALIZE");
        assert_eq!(p1[1].set.reference, "ALIZE");
        assert_eq!(cur1, Some(2));

        let (p2, cur2) = page_cards_v2_sorted(state.index().as_ref(), &bmp, cur1, None, 2, Some(&set_desc), false).unwrap();
        assert_eq!(
            p2.iter().map(|c| c.set.reference.as_str()).collect::<Vec<_>>(),
            vec!["COREKS", "CORE"]
        );
        assert_eq!(cur2, None);

        let name_desc = CardsSort {
            field: SortField::Name("en_US".to_string()),
            dir: SortDir::Desc,
        };
        let (pn, _) = page_cards_v2_sorted(state.index().as_ref(), &bmp, None, None, 4, Some(&name_desc), false).unwrap();
        assert_eq!(pn[0].name.get("en_US").map(String::as_str), Some("Other Character"));
        assert_eq!(pn[2].name.get("en_US").map(String::as_str), Some("Kelon Elemental"));

        let ref_desc = CardsSort {
            field: SortField::Reference,
            dir: SortDir::Desc,
        };
        let (pr, _) = page_cards_v2_sorted(state.index().as_ref(), &bmp, None, None, 2, Some(&ref_desc), false).unwrap();
        // Lexicographical reference order: ASCII '_' (95) > 'K' (75), so `ALT_CORE_...` sorts
        // after `ALT_COREKS_...` in asc and first in desc (matching non-unique reference sort).
        assert_eq!(pr[0].reference, "ALT_CORE_B_AX_01_U_1");
        assert_eq!(pr[1].reference, "ALT_COREKS_B_AX_01_U_1");
    }

    #[test]
    fn build_bitmap_supports_cost_relation_sub_types_has_no_effect_and_multi_range() {
        let state = test_state();

        // costRelation=recallHigher: in test_state, idx 5 has MainCost=2, RecallCost=3.
        let mut p_recall = HashMap::new();
        p_recall.insert("costRelation".to_string(), vec!["recallHigher".to_string()]);
        let req_recall = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_recall,
        )
        .unwrap();
        let bmp_recall = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_recall,
        )
        .unwrap();
        assert_eq!(bmp_recall.iter().collect::<Vec<_>>(), vec![5]);

        // subTypes[]=engineer matches catalog family 0..10; unknown subtype returns empty (not 400).
        let mut p_sub = HashMap::new();
        p_sub.insert("subTypes[]".to_string(), vec!["engineer".to_string()]);
        let req_sub = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_sub,
        )
        .unwrap();
        let bmp_sub = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_sub,
        )
        .unwrap();
        assert_eq!(bmp_sub.len(), 10);

        let mut p_unknown_sub = HashMap::new();
        p_unknown_sub.insert("subTypes[]".to_string(), vec!["SONG".to_string()]);
        let req_unknown_sub = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_unknown_sub,
        )
        .unwrap();
        let bmp_unknown_sub = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_unknown_sub,
        )
        .unwrap();
        assert!(bmp_unknown_sub.is_empty());

        // Multi-bound range on forestPower: in test_state, idx 2 => 1, idx 5 => 4.
        let mut p_range = HashMap::new();
        p_range.insert("forestPower[gte]".to_string(), vec!["2".to_string()]);
        p_range.insert("forestPower[lte]".to_string(), vec!["4".to_string()]);
        let req_range = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_range,
        )
        .unwrap();
        let bmp_range = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_range,
        )
        .unwrap();
        assert_eq!(bmp_range.iter().collect::<Vec<_>>(), vec![5]);

        // hasNoEffect=true / hasNoEffect=false: in test_state, idx 2, 5, 7 have effects; others do not.
        let mut p_no_fx = HashMap::new();
        p_no_fx.insert("hasNoEffect".to_string(), vec!["true".to_string()]);
        let req_no_fx = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_no_fx,
        )
        .unwrap();
        let bmp_no_fx = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_no_fx,
        )
        .unwrap();
        assert!(!bmp_no_fx.contains(2));
        assert!(!bmp_no_fx.contains(5));
        assert!(!bmp_no_fx.contains(7));
        assert!(bmp_no_fx.contains(0));

        let mut p_has_fx = HashMap::new();
        p_has_fx.insert("hasNoEffect".to_string(), vec!["false".to_string()]);
        let req_has_fx = parse_request(
            state.index().as_ref(),
            state.formats().as_ref(),
            false,
            &state.snapshot().collections,
            &p_has_fx,
        )
        .unwrap();
        let bmp_has_fx = build_bitmap(
            state.index().as_ref(),
            state.formats().as_ref(),
            &state.snapshot().collections,
            &req_has_fx,
        )
        .unwrap();
        assert!(bmp_has_fx.contains(2));
        assert!(bmp_has_fx.contains(5));
        assert!(bmp_has_fx.contains(7));
        assert!(!bmp_has_fx.contains(0));
    }

    #[test]
    fn out_of_faction_compares_the_card_faction_with_its_reference() {
        let state = test_state();
        let ax = state.index().catalog().families[0].clone();
        let mut br = ax.clone();
        br.faction = "BR".to_string();
        br.start_bit = ax.start_bit + ax.max_unique_id;
        // AX family: bits 0..10, BR family: 10..20. Card 3 (AX reference) is Bravos, card 12 (BR) is Axiom.
        let factions = BTreeMap::from([
            (Faction::Ax, RoaringBitmap::from_iter([0, 1, 12])),
            (Faction::Br, RoaringBitmap::from_iter([3, 10, 11])),
        ]);
        let out = out_of_faction_bitmap(&[ax, br], &factions);
        assert_eq!(out.iter().collect::<Vec<_>>(), vec![3, 12]);
    }

    #[test]
    fn build_bitmap_supports_has_zero_power_and_artist() {
        let state = test_state();
        let bitmap_for = |pairs: &[(&str, &[&str])]| {
            let mut params: QueryMultiMap = HashMap::new();
            for (key, values) in pairs {
                params.insert(
                    key.to_string(),
                    values.iter().map(|v| v.to_string()).collect(),
                );
            }
            let req = parse_request(
                state.index().as_ref(),
                state.formats().as_ref(),
                false,
                &state.snapshot().collections,
                &params,
            )
            .unwrap();
            build_bitmap(
                state.index().as_ref(),
                state.formats().as_ref(),
                &state.snapshot().collections,
                &req,
            )
            .unwrap()
        };

        // hasZeroPower=true: in test_state, idx 2 and 5 have oceanPower 0 (other powers > 0).
        let zero = bitmap_for(&[("hasZeroPower", &["true"])]);
        assert_eq!(zero.iter().collect::<Vec<_>>(), vec![2, 5]);
        // false = no filter; AND with the other filters.
        assert_eq!(bitmap_for(&[("hasZeroPower", &["false"])]).len(), 10);
        let zero_and_cost = bitmap_for(&[("hasZeroPower", &["1"]), ("recallCost", &["3"])]);
        assert_eq!(zero_and_cost.iter().collect::<Vec<_>>(), vec![5]);

        // artist[]: whole field, case-insensitive, OR between values.
        assert_eq!(bitmap_for(&[("artist[]", &["test artist"])]).len(), 10);
        assert_eq!(bitmap_for(&[("artist[]", &["Nobody", "TEST ARTIST"])]).len(), 10);
        assert!(bitmap_for(&[("artist[]", &["Test"])]).is_empty());
        assert!(bitmap_for(&[("artist[]", &["Nobody"])]).is_empty());
        let artist_and_zero =
            bitmap_for(&[("artist", &["Test Artist"]), ("hasZeroPower", &["true"])]);
        assert_eq!(artist_and_zero.iter().collect::<Vec<_>>(), vec![2, 5]);
    }

    #[test]
    fn collector_number_filter_matches_and_ignores_unknown() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert(
            "collectorNumber".to_string(),
            // BTG-011-U-3 -> unique_id 3 -> card_index 2 (fixture family: start_bit 0, set code BTG,
            // collector_family_number "011"); BTG-011-U-99 falls beyond max_unique_id (padding);
            // "not-a-collector-number" doesn't parse.
            vec!["BTG-011-U-3,BTG-011-U-99,not-a-collector-number".to_string()],
        );
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(2));
    }

    #[test]
    fn collector_number_field_round_trips_on_card_v2() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("ref".to_string(), vec!["ALT_TEST_B_AX_01_U_3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        let (page, _) = page_cards_v2(state.index().as_ref(), &bmp, None, None, 1, false).unwrap();
        assert_eq!(page[0].collector_number.as_deref(), Some("BTG-011-U-3"));
    }

    #[test]
    fn q_matches_via_name_substring_only() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("q".to_string(), vec!["test card".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 10, "matches the whole family by name substring");
    }

    #[test]
    fn q_matches_via_exact_reference_only() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("q".to_string(), vec!["ALT_TEST_B_AX_01_U_3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(2));
    }

    #[test]
    fn q_matches_via_exact_collector_number_only() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("q".to_string(), vec!["BTG-011-U-6".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(5));
    }

    #[test]
    fn q_matches_printed_collector_code_with_faction() {
        let state = test_state();
        // Fixture family is AX: the code printed on the card is `BTG-AX-011-U-6`.
        for (q, expected) in [("BTG-AX-011-U-6", 1), ("btg-ax-011-u-6", 1), ("BTG-BR-011-U-6", 0)] {
            let mut params: QueryMultiMap = HashMap::new();
            params.insert("q".to_string(), vec![q.to_string()]);
            let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
            let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
            assert_eq!(bmp.len(), expected, "{q}");
            if expected == 1 {
                assert!(bmp.contains(5), "{q}");
            }
        }
    }

    #[test]
    fn collector_number_filter_accepts_printed_code_with_faction() {
        let state = test_state();
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("collectorNumber[]".to_string(), vec!["BTG-AX-011-U-3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.iter().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn q_combines_with_other_filters_via_and() {
        let state = test_state();
        // "test card" alone matches all 10 (name substring); AND'd with recallCost==3 (only
        // card_index 5 in the fixture) narrows to just that one card.
        let mut params: QueryMultiMap = HashMap::new();
        params.insert("q".to_string(), vec!["test card".to_string()]);
        params.insert("recallCost".to_string(), vec!["3".to_string()]);
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), 1);
        assert!(bmp.contains(5));
    }

    #[test]
    fn q_absent_does_not_restrict_results() {
        let state = test_state();
        let params: QueryMultiMap = HashMap::new();
        let req = parse_request(state.index().as_ref(), state.formats().as_ref(), false, &state.snapshot().collections, &params).unwrap();
        assert!(req.q.is_none());
        let bmp = build_bitmap(state.index().as_ref(), state.formats().as_ref(), &state.snapshot().collections, &req).unwrap();
        assert_eq!(bmp.len(), state.index().manifest().total_bit_span as u64);
    }

    fn idgd_text_entry(
        id_gd: u32,
        element_type: &str,
        texts: &[(&str, &str)],
    ) -> index_core::idgd_catalog::IdGdCatalogEntry {
        index_core::idgd_catalog::IdGdCatalogEntry {
            id_gd,
            card_count: 1,
            bitmap_bytes: 0,
            bitmap_file: format!("{id_gd}.roar"),
            element_type: element_type.to_string(),
            translations: texts
                .iter()
                .map(|(locale, text)| {
                    (
                        locale.to_string(),
                        index_core::card::LocaleText {
                            locale: locale.to_string(),
                            text: text.to_string(),
                        },
                    )
                })
                .collect(),
            m1: None,
            m2: None,
            m3: None,
            m4: None,
            ec: None,
            is_main: true,
            is_echo: false,
            duplicated_id_gd: Vec::new(),
        }
    }

    #[test]
    fn abilities_serialized_per_line_with_tco_elements() {
        let state = test_state();
        let index = state.index();
        drop(state);
        let mut index = std::sync::Arc::try_unwrap(index)
            .ok()
            .expect("fresh test index");
        // Fixture card 5: main M1 = [24 T, 191 C, 90 O], echo = [24 T, -, 42 O].
        for entry in [
            idgd_text_entry(24, "TRIGGER", &[("en_US", "{J}"), ("fr_FR", "{J}")]),
            idgd_text_entry(191, "CONDITION", &[("en_US", "If you have a Plant:"), ("fr_FR", "")]),
            idgd_text_entry(90, "OUTPUT", &[("en_US", "Draw a card.")]),
        ] {
            let id_gd = entry.id_gd;
            if let Some(&pos) = index.idgd_by_id.get(&id_gd) {
                index.idgd_catalog.entries[pos] = entry;
            } else {
                let pos = index.idgd_catalog.entries.len();
                index.idgd_catalog.entries.push(entry);
                index.idgd_by_id.insert(id_gd, pos);
            }
        }

        let card = card_v2_from_index(&index, 5, false).unwrap();
        let json = serde_json::to_value(&card).unwrap();
        assert_eq!(
            json["abilities"],
            serde_json::json!([
                {
                    "kind": "main",
                    "line": 1,
                    "trigger": { "idGd": 24, "text": { "en_US": "{J}", "fr_FR": "{J}" } },
                    "condition": { "idGd": 191, "text": { "en_US": "If you have a Plant:" } },
                    "output": { "idGd": 90, "text": { "en_US": "Draw a card." } }
                },
                {
                    "kind": "echo",
                    "line": 1,
                    "trigger": { "idGd": 24, "text": { "en_US": "{J}", "fr_FR": "{J}" } },
                    "condition": null,
                    "output": { "idGd": 42, "text": {} }
                }
            ])
        );
        // The pre-existing text fields are untouched.
        assert_eq!(
            json["mainEffect"]["en_US"],
            "{J} If you have a Plant: Draw a card."
        );
    }

    #[test]
    fn abilities_absent_when_card_has_no_effect_ids() {
        let state = test_state();
        let index = state.index();
        // Fixture card 7 has an all-zero compact record.
        let card = card_v2_from_index(index.as_ref(), 7, false).unwrap();
        assert!(card.abilities.is_empty());
        let json = serde_json::to_value(&card).unwrap();
        assert!(json.get("abilities").is_none());
    }

    #[test]
    fn main_and_echo_effect_resolve_aliased_id_gd() {
        use index_core::card::LocaleText;
        use index_core::catalog::{Catalog, FamilyEntry, FamilySet};
        use index_core::compact::{encode_record, CompactCardFields};
        use index_core::idgd_catalog::{IdGdCatalog, IdGdCatalogEntry};
        use index_core::idgd_collapse::IdGdAliasMap;

        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec!["AX".to_string()],
            families: vec![FamilyEntry {
                start_bit: 0,
                faction: "AX".to_string(),
                family_number: "01".to_string(),
                family_id: "AX_01".to_string(),
                source_set: None,
                max_unique_id: 1,
                card_count: 1,
                first_reference: "ALT_TEST_B_AX_01_U_1".to_string(),
                name: BTreeMap::from([("en_US".to_string(), "Alias Test".to_string())]),
                artist: String::new(),
                card_sub_types: vec![],
                set: FamilySet {
                    reference: "TEST".to_string(),
                    name: "Test".to_string(),
                    code: Some("TST".to_string()),
                },
                card_family_id: None,
                collector_family_number: Some("001".to_string()),
            }],
            total_bit_span: 1,
        };
        let mut index = UniquesIndex::minimal_for_test(catalog, 1);
        index.idgd_catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![IdGdCatalogEntry {
                id_gd: 214,
                card_count: 1,
                bitmap_bytes: 1,
                bitmap_file: "214.roar".to_string(),
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([
                    (
                        "en_US".to_string(),
                        LocaleText {
                            locale: "en_US".to_string(),
                            text: "Draw a card.".to_string(),
                        },
                    ),
                    (
                        "fr_FR".to_string(),
                        LocaleText {
                            locale: "fr_FR".to_string(),
                            text: "Piochez une carte.".to_string(),
                        },
                    ),
                ]),
                m1: None,
                m2: None,
                m3: None,
                m4: None,
                ec: None,
                is_main: true,
                is_echo: true,
                duplicated_id_gd: vec![95],
            }],
        };
        index.idgd_by_id = HashMap::from([(214, 0)]);
        index.id_gd_aliases = IdGdAliasMap::from_catalog(&index.idgd_catalog);
        // Unremapped compact record stores collapsed alias ID 95 -> canonical 214.
        let fields = CompactCardFields {
            faction_code: 1,
            main_cost: 2,
            recall_cost: 2,
            mountain_power: 1,
            ocean_power: 1,
            forest_power: 1,
            main_effect: [[0, 0, 95], [0, 0, 0], [0, 0, 0], [0, 0, 0]],
            echo_effect: [0, 0, 95],
        };
        index.cards = encode_record(&fields).to_vec();
        index.present_cards.insert(0);

        let card = card_v2_from_index(&index, 0, false).unwrap();
        assert_eq!(card.main_effect.get("en_US").map(String::as_str), Some("Draw a card."));
        assert_eq!(card.main_effect.get("fr_FR").map(String::as_str), Some("Piochez une carte."));
        assert_eq!(card.echo_effect.get("en_US").map(String::as_str), Some("Draw a card."));
        assert_eq!(card.echo_effect.get("fr_FR").map(String::as_str), Some("Piochez une carte."));
    }
}
