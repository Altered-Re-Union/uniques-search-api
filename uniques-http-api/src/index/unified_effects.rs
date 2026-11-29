//! Deep in-memory unified effect index combining unique `idgd_catalog` with non-unique
//! `NonUniqueQueryIndex` abilities behind one canonical `idGd` seam.
//!
//! Responsibilities owned once at bind time:
//! - Canonical `idGd -> element_type` lookup (eliminates per-request `BTreeMap` rebuilds).
//! - Pre-canonicalized non-unique per-line bitmaps (unions alias `idGd`s onto their canonical ID
//!   once at snapshot assembly, eliminating O(N) `equivalent_ids` scans per query).
//! - Pre-serialized unified `/api/v2/effects` response body.
//! - Filter validation, non-unique slot/support matching, and dual-branch reachability for
//!   `/api/v2/effects/filtered`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::Bytes;
use index_core::bitmap::EffectLine;
use index_core::idgd_collapse::IdGdAliasMap;
use roaring::RoaringBitmap;

use crate::http::api::cards::models::{AbilityFilters, IdGdSelector};
use crate::http::api::effects::list::{
    build_unified_effects_list, is_pure_reminder_translations, serialize_effects_list,
};
use crate::index::loader::NonUniqueEffectLine;
use crate::index::{NonUniqueQueryIndex, UniquesIndex};

pub(crate) const MAIN_LINES: [EffectLine; 3] = [EffectLine::M1, EffectLine::M2, EffectLine::M3];
pub(crate) const SUPPORT_LINES: [EffectLine; 1] = [EffectLine::Ec];

#[derive(Debug, Clone, Copy)]
pub(crate) enum Part {
    Trigger,
    Condition,
    Output,
}

impl Part {
    pub(crate) fn element_type(self) -> &'static str {
        match self {
            Part::Trigger => "TRIGGER",
            Part::Condition => "CONDITION",
            Part::Output => "OUTPUT",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Region {
    /// A main-effect slot (compacted `effect[N]` index). Searches lines M1/M2/M3.
    Main(u32),
    /// The support/echo slot. Searches line Ec.
    Support,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdGdValidationError {
    Unknown {
        key: String,
        id: u32,
    },
    WrongType {
        key: String,
        id: u32,
        actual: String,
        expected: &'static str,
    },
}

impl IdGdValidationError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Unknown { key, id } => {
                format!("{key} contains unknown idGd {id} (not present in idgd_catalog)")
            }
            Self::WrongType {
                key,
                id,
                actual,
                expected,
            } => format!("{key} contains idGd {id} of type {actual}, expected {expected}"),
        }
    }
}

pub(crate) fn validate_ability_filters<'a>(
    filters: &AbilityFilters,
    aliases: &IdGdAliasMap,
    lookup_type: impl Fn(u32) -> Option<&'a str>,
) -> Result<(), IdGdValidationError> {
    for slot in &filters.effects {
        for (key_suffix, selector, ids) in [
            ("[t]", IdGdSelector::T, &slot.t),
            ("[c]", IdGdSelector::C, &slot.c),
            ("[o]", IdGdSelector::O, &slot.o),
        ] {
            let key = format!("effect[{}]{key_suffix}", slot.index);
            validate_bucket(&key, selector, ids, aliases, &lookup_type)?;
        }
    }
    for (key, selector, ids) in [
        ("support[t]", IdGdSelector::T, &filters.support_t),
        ("support[c]", IdGdSelector::C, &filters.support_c),
        ("support[o]", IdGdSelector::O, &filters.support_o),
    ] {
        validate_bucket(key, selector, ids, aliases, &lookup_type)?;
    }
    Ok(())
}

fn validate_bucket<'a>(
    key: &str,
    selector: IdGdSelector,
    ids: &[u32],
    aliases: &IdGdAliasMap,
    lookup_type: &impl Fn(u32) -> Option<&'a str>,
) -> Result<(), IdGdValidationError> {
    let expected = selector.expected_type();
    for &id in ids {
        let resolved = aliases.resolve(id);
        let Some(actual) = lookup_type(resolved) else {
            return Err(IdGdValidationError::Unknown {
                key: key.to_string(),
                id,
            });
        };
        if actual != expected {
            return Err(IdGdValidationError::WrongType {
                key: key.to_string(),
                id,
                actual: actual.to_string(),
                expected,
            });
        }
    }
    Ok(())
}

pub(crate) fn union_unique_on_line(
    state: &UniquesIndex,
    line: EffectLine,
    ids: &[u32],
) -> RoaringBitmap {
    let mut out = RoaringBitmap::new();
    for &id in ids {
        let resolved = state.resolve_id_gd(id);
        if let Some(bm) = state.id_gd_per_line().get(&(resolved, line)) {
            out |= bm;
        }
    }
    out
}

pub(crate) struct ReachableIdGdQuery<'a> {
    pub(crate) unique: &'a UniquesIndex,
    pub(crate) unique_base: &'a RoaringBitmap,
    pub(crate) nonunique_base: &'a RoaringBitmap,
    pub(crate) part: Part,
    pub(crate) region: Region,
    pub(crate) co1: &'a [u32],
    pub(crate) co2: &'a [u32],
}

pub struct UnifiedEffectIndex {
    /// Canonical `idGd` -> `"TRIGGER" | "CONDITION" | "OUTPUT"`.
    id_to_type: BTreeMap<u32, String>,
    /// Unique `idGd`s eligible for `/api/v2/effects/filtered`, excluding pure-reminder entries.
    unique_ids_by_type: BTreeMap<String, Vec<u32>>,
    /// Non-unique per-line bitmaps keyed by *canonical* `idGd` (aliases merged at bind time).
    nu_per_line: BTreeMap<(u32, NonUniqueEffectLine), RoaringBitmap>,
    /// Distinct canonical `idGd`s present in the non-unique branch, grouped by element_type.
    nu_ids_by_type: BTreeMap<String, Vec<u32>>,
    nu_max_main_lines: u8,
    /// Pre-serialized JSON body for `GET /api/v2/effects`.
    effects_body: Arc<Bytes>,
}

impl UnifiedEffectIndex {
    pub fn build(unique: &UniquesIndex, nonunique: Option<&NonUniqueQueryIndex>) -> Self {
        let mut id_to_type: BTreeMap<u32, String> = BTreeMap::new();
        let mut unique_ids_by_type_set: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for entry in &unique.idgd_catalog().entries {
            id_to_type.insert(entry.id_gd, entry.element_type.clone());
            if !is_pure_reminder_translations(&entry.translations) {
                unique_ids_by_type_set
                    .entry(entry.element_type.clone())
                    .or_default()
                    .insert(entry.id_gd);
            }
        }
        let unique_ids_by_type = unique_ids_by_type_set
            .into_iter()
            .map(|(k, s)| (k, s.into_iter().collect()))
            .collect();

        let mut nu_per_line: BTreeMap<(u32, NonUniqueEffectLine), RoaringBitmap> = BTreeMap::new();
        let mut nu_ids_by_type_set: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        let mut nu_max_main_lines: u8 = 0;

        if let Some(nu) = nonunique {
            nu_max_main_lines = nu.max_main_lines;
            for entry in &nu.idgd_catalog {
                let canon_id = unique.resolve_id_gd(entry.id_gd);
                id_to_type
                    .entry(canon_id)
                    .or_insert_with(|| entry.element_type.clone());
                if !is_pure_reminder_translations(&entry.translations) {
                    nu_ids_by_type_set
                        .entry(entry.element_type.clone())
                        .or_default()
                        .insert(canon_id);
                }
            }
            for (&(raw_id, line), bmp) in &nu.id_gd_per_line {
                let canon_id = unique.resolve_id_gd(raw_id);
                nu_per_line
                    .entry((canon_id, line))
                    .and_modify(|existing| *existing |= bmp)
                    .or_insert_with(|| bmp.clone());
            }
        }

        let nu_ids_by_type = nu_ids_by_type_set
            .into_iter()
            .map(|(k, s)| (k, s.into_iter().collect()))
            .collect();

        let effects_body = match nonunique.filter(|nu| !nu.idgd_catalog.is_empty()) {
            Some(nu) => {
                // Derive card_types per raw non-unique idGd directly from the loaded bitmaps so
                // prebuilt indexes without persisted `card_types` still report exact card types.
                let mut nu_card_types: BTreeMap<u32, Vec<String>> = BTreeMap::new();
                if !nu.card_type.is_empty() {
                    for (&raw_id, id_bmp) in &nu.id_gd_whole {
                        let types: Vec<String> = nu
                            .card_type
                            .iter()
                            .filter(|(_, ct_bmp)| !id_bmp.is_disjoint(ct_bmp))
                            .map(|(ct, _)| ct.clone())
                            .collect();
                        if !types.is_empty() {
                            nu_card_types.insert(raw_id, types);
                        }
                    }
                }
                let list = build_unified_effects_list(
                    unique.idgd_catalog(),
                    Some(&nu.idgd_catalog),
                    Some(&nu_card_types),
                );
                match serialize_effects_list(&list) {
                    Ok(bytes) => Arc::new(bytes),
                    Err(e) => {
                        eprintln!(
                            "failed to serialize unified effects list: {e:#}; falling back to uniques"
                        );
                        Arc::clone(unique.effects_body())
                    }
                }
            }
            None => Arc::clone(unique.effects_body()),
        };

        Self {
            id_to_type,
            unique_ids_by_type,
            nu_per_line,
            nu_ids_by_type,
            nu_max_main_lines,
            effects_body,
        }
    }

    pub fn effects_body(&self) -> &Arc<Bytes> {
        &self.effects_body
    }

    /// Validate that every `idGd` in `filters` exists in the merged catalog and matches its slot
    /// (`TRIGGER` / `CONDITION` / `OUTPUT`).
    pub(crate) fn validate_filters(
        &self,
        aliases: &IdGdAliasMap,
        filters: &AbilityFilters,
    ) -> Result<(), IdGdValidationError> {
        validate_ability_filters(filters, aliases, |id| {
            self.id_to_type.get(&id).map(String::as_str)
        })
    }

    /// Match one main-effect slot (`t`, `c`, `o`, `match_count`) across all non-unique main lines.
    pub fn match_nonunique_slot(
        &self,
        aliases: &IdGdAliasMap,
        triggers: &[u32],
        conditions: &[u32],
        outputs: &[u32],
        match_count: u8,
    ) -> Option<RoaringBitmap> {
        if triggers.is_empty() && conditions.is_empty() && outputs.is_empty() {
            return None;
        }
        let mut line_matches: Vec<RoaringBitmap> = Vec::new();
        for line in 1..=self.nu_max_main_lines {
            if let Some(bmp) = self
                .nu_intersect_buckets_on_line(
                    aliases,
                    NonUniqueEffectLine::Main(line),
                    triggers,
                    conditions,
                    outputs,
                )
                .filter(|b| !b.is_empty())
            {
                line_matches.push(bmp);
            }
        }
        if match_count <= 1 {
            let mut out = RoaringBitmap::new();
            for bmp in line_matches {
                out |= bmp;
            }
            return Some(out);
        }
        let mut counts: BTreeMap<u32, u8> = BTreeMap::new();
        for bmp in &line_matches {
            for idx in bmp.iter() {
                *counts.entry(idx).or_insert(0) += 1;
            }
        }
        let out: RoaringBitmap = counts
            .into_iter()
            .filter_map(|(idx, cnt)| (cnt >= match_count).then_some(idx))
            .collect();
        Some(out)
    }

    /// Match the echo/support slot across non-unique prints.
    pub fn match_nonunique_support(
        &self,
        aliases: &IdGdAliasMap,
        triggers: &[u32],
        conditions: &[u32],
        outputs: &[u32],
    ) -> Option<RoaringBitmap> {
        self.nu_intersect_buckets_on_line(
            aliases,
            NonUniqueEffectLine::Echo,
            triggers,
            conditions,
            outputs,
        )
    }

    /// Compute canonical `idGd`s of `query.part` reachable in `query.region` given the already-
    /// filtered base bitmaps and the edited slot's other two co-constraint buckets (`co1`, `co2`).
    pub(crate) fn reachable_id_gds(&self, query: &ReachableIdGdQuery<'_>) -> Vec<u32> {
        let element_type = query.part.element_type();
        let aliases = query.unique.id_gd_aliases();
        let mut reachable: BTreeSet<u32> = BTreeSet::new();

        if let Some(candidate_ids) = self.unique_ids_by_type.get(element_type) {
            let lines: &[EffectLine] = match query.region {
                Region::Main(_) => &MAIN_LINES,
                Region::Support => &SUPPORT_LINES,
            };
            collect_reachable_on_lines(
                lines.iter().copied(),
                query.unique_base,
                query.co1,
                query.co2,
                candidate_ids,
                &mut reachable,
                |line, ids| union_unique_on_line(query.unique, line, ids),
                |id, line| query.unique.id_gd_per_line().get(&(id, line)),
            );
        }

        if let Some(candidate_ids) = self.nu_ids_by_type.get(element_type) {
            let nu_lines: Vec<NonUniqueEffectLine> = match query.region {
                Region::Main(_) => (1..=self.nu_max_main_lines)
                    .map(NonUniqueEffectLine::Main)
                    .collect(),
                Region::Support => vec![NonUniqueEffectLine::Echo],
            };
            collect_reachable_on_lines(
                nu_lines,
                query.nonunique_base,
                query.co1,
                query.co2,
                candidate_ids,
                &mut reachable,
                |line, ids| self.nu_union_on_line(aliases, line, ids),
                |canon_id, line| self.nu_per_line.get(&(canon_id, line)),
            );
        }

        reachable.into_iter().collect()
    }

    fn nu_union_on_line(
        &self,
        aliases: &IdGdAliasMap,
        line: NonUniqueEffectLine,
        ids: &[u32],
    ) -> RoaringBitmap {
        let mut out = RoaringBitmap::new();
        for &id in ids {
            let canon = aliases.resolve(id);
            if let Some(bmp) = self.nu_per_line.get(&(canon, line)) {
                out |= bmp;
            }
        }
        out
    }

    fn nu_intersect_buckets_on_line(
        &self,
        aliases: &IdGdAliasMap,
        line: NonUniqueEffectLine,
        triggers: &[u32],
        conditions: &[u32],
        outputs: &[u32],
    ) -> Option<RoaringBitmap> {
        let mut groups: Vec<RoaringBitmap> = Vec::new();
        if !triggers.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, triggers));
        }
        if !conditions.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, conditions));
        }
        if !outputs.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, outputs));
        }
        let mut it = groups.into_iter();
        let mut bmp = it.next()?;
        for g in it {
            bmp &= g;
        }
        Some(bmp)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_reachable_on_lines<'a, L: Copy>(
    lines: impl IntoIterator<Item = L>,
    base: &RoaringBitmap,
    co1: &[u32],
    co2: &[u32],
    candidate_ids: &[u32],
    reachable: &mut BTreeSet<u32>,
    union_fn: impl Fn(L, &[u32]) -> RoaringBitmap,
    line_bitmap_fn: impl Fn(u32, L) -> Option<&'a RoaringBitmap>,
) {
    if base.is_empty() {
        return;
    }
    let partials: Vec<(L, RoaringBitmap)> = lines
        .into_iter()
        .filter_map(|line| {
            let mut pl = base.clone();
            if !co1.is_empty() {
                pl &= union_fn(line, co1);
                if pl.is_empty() {
                    return None;
                }
            }
            if !co2.is_empty() {
                pl &= union_fn(line, co2);
                if pl.is_empty() {
                    return None;
                }
            }
            Some((line, pl))
        })
        .collect();
    if partials.is_empty() {
        return;
    }
    for &id in candidate_ids {
        if reachable.contains(&id) {
            continue;
        }
        if partials
            .iter()
            .any(|(line, pl)| line_bitmap_fn(id, *line).is_some_and(|bm| !pl.is_disjoint(bm)))
        {
            reachable.insert(id);
        }
    }
}
