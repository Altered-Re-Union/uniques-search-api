//! Deep in-memory unified effect index combining unique `idgd_catalog` with non-unique
//! `NonUniqueQueryIndex` abilities behind one canonical `idGd` seam.
//!
//! Responsibilities owned once at bind time:
//! - Canonical `idGd -> element_type` lookup (eliminates per-request `BTreeMap` rebuilds).
//! - Pre-canonicalized non-unique per-line bitmaps (unions alias `idGd`s onto their canonical ID
//!   once at snapshot assembly, eliminating O(N) `equivalent_ids` scans per query).
//! - Pre-serialized unified and non-unique `/api/v2/effects` response bodies.
//! - Filter validation, non-unique slot/support matching, and dual-branch reachability for
//!   `/api/v2/effects/filtered`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use axum::body::Bytes;
use index_core::bitmap::EffectLine;
use index_core::effect_text::{is_pure_reminder_translations, EffectElementType};
use index_core::idgd_collapse::IdGdAliasMap;
use roaring::RoaringBitmap;
use sha2::{Digest, Sha256};

use crate::http::api::cards::models::{AbilityFilters, IdGdSelector};
use crate::http::api::effects::list::{
    build_nonunique_effects_list, build_unified_effects_list, serialize_effects_list,
};
use crate::index::loader::NonUniqueEffectLine;
use crate::index::{NonUniqueQueryIndex, UniquesIndex};

pub(crate) const MAIN_LINES: [EffectLine; 4] = [
    EffectLine::M1,
    EffectLine::M2,
    EffectLine::M3,
    EffectLine::M4,
];
pub(crate) const SUPPORT_LINES: [EffectLine; 1] = [EffectLine::Ec];

#[derive(Debug, Clone, Copy)]
pub(crate) enum Region {
    /// A main-effect slot (compacted `effect[N]` index). Searches lines M1/M2/M3/M4.
    Main(u32),
    /// The support/echo slot. Searches line Ec.
    Support,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct AbilityParts<'a> {
    pub(crate) triggers: &'a [u32],
    pub(crate) conditions: &'a [u32],
    pub(crate) outputs: &'a [u32],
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
    pub(crate) part: EffectElementType,
    pub(crate) region: Region,
    pub(crate) co1: &'a [u32],
    pub(crate) co2: &'a [u32],
    pub(crate) min_matches: usize,
}

pub struct UnifiedEffectIndex {
    /// Canonical `idGd` -> `"TRIGGER" | "CONDITION" | "OUTPUT"`.
    id_to_type: BTreeMap<u32, String>,
    /// Unique `idGd`s eligible for `/api/v2/effects/filtered`, excluding pure-reminder entries.
    unique_ids_by_type: BTreeMap<EffectElementType, Vec<u32>>,
    /// Non-unique per-line bitmaps keyed by *canonical* `idGd` (aliases merged at bind time).
    nu_per_line: BTreeMap<(u32, NonUniqueEffectLine), RoaringBitmap>,
    /// Distinct canonical `idGd`s present in the non-unique branch, grouped by element_type.
    nu_ids_by_type: BTreeMap<EffectElementType, Vec<u32>>,
    nu_max_main_lines: u8,
    /// Pre-serialized JSON body for `GET /api/v2/effects` (unified).
    effects_body: Arc<Bytes>,
    /// Pre-serialized JSON body for `GET /api/v2/effects?kind=nonunique`.
    nonunique_effects_body: Arc<Bytes>,
    /// Precomputed quoted strong `ETag` values for `all`, `unique`, and `nonunique` scopes.
    effects_etag: String,
    unique_effects_etag: String,
    nonunique_effects_etag: String,
}

fn compute_effects_etag(scope: &str, built_at_secs: u64, body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("\"{scope}-{built_at_secs}-{hex}\"")
}

impl UnifiedEffectIndex {
    pub fn build(unique: &UniquesIndex, nonunique: Option<&NonUniqueQueryIndex>) -> Self {
        let mut id_to_type: BTreeMap<u32, String> = BTreeMap::new();
        let mut unique_ids_by_type_set: BTreeMap<EffectElementType, BTreeSet<u32>> = BTreeMap::new();
        for entry in &unique.idgd_catalog().entries {
            id_to_type.insert(entry.id_gd, entry.element_type.clone());
            if !is_pure_reminder_translations(&entry.translations) {
                if let Some(kind) = EffectElementType::parse(&entry.element_type) {
                    unique_ids_by_type_set
                        .entry(kind)
                        .or_default()
                        .insert(entry.id_gd);
                }
            }
        }
        let unique_ids_by_type = unique_ids_by_type_set
            .into_iter()
            .map(|(k, s)| (k, s.into_iter().collect()))
            .collect();

        let mut nu_per_line: BTreeMap<(u32, NonUniqueEffectLine), RoaringBitmap> = BTreeMap::new();
        let mut nu_ids_by_type_set: BTreeMap<EffectElementType, BTreeSet<u32>> = BTreeMap::new();
        let mut nu_max_main_lines: u8 = 0;

        if let Some(nu) = nonunique {
            nu_max_main_lines = nu.max_main_lines;
            for entry in &nu.idgd_catalog {
                let canon_id = unique.resolve_id_gd(entry.id_gd);
                let canon_type = id_to_type
                    .entry(canon_id)
                    .or_insert_with(|| entry.element_type.clone());
                if !is_pure_reminder_translations(&entry.translations) {
                    if let Some(kind) = EffectElementType::parse(canon_type) {
                        nu_ids_by_type_set
                            .entry(kind)
                            .or_default()
                            .insert(canon_id);
                    }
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

        let empty_nu_body = || {
            Arc::new(Bytes::from_static(
                b"{\"triggers\":[],\"conditions\":[],\"output\":[]}",
            ))
        };

        let (effects_body, nonunique_effects_body) = match nonunique.filter(|nu| !nu.idgd_catalog.is_empty()) {
            Some(nu) => {
                let nu_card_types = nu.derive_card_types_by_idgd();
                let unified_list = build_unified_effects_list(
                    unique.idgd_catalog(),
                    Some(&nu.idgd_catalog),
                    Some(&nu_card_types),
                );
                let unified_body = match serialize_effects_list(&unified_list) {
                    Ok(bytes) => Arc::new(bytes),
                    Err(e) => {
                        eprintln!(
                            "failed to serialize unified effects list: {e:#}; falling back to uniques"
                        );
                        Arc::clone(unique.effects_body())
                    }
                };
                let nu_list = build_nonunique_effects_list(
                    unique.idgd_catalog(),
                    &nu.idgd_catalog,
                    Some(&nu_card_types),
                );
                let nu_body = match serialize_effects_list(&nu_list) {
                    Ok(bytes) => Arc::new(bytes),
                    Err(e) => {
                        eprintln!("failed to serialize nonunique effects list: {e:#}");
                        empty_nu_body()
                    }
                };
                (unified_body, nu_body)
            }
            None => (Arc::clone(unique.effects_body()), empty_nu_body()),
        };

        let unique_ver = unique.manifest.built_at_secs;
        let nu_ver = nonunique.map_or(0, |nu| nu.built_at_secs);
        let effective_ver = unique_ver.max(nu_ver);
        let effects_etag = compute_effects_etag("all", effective_ver, &effects_body);
        let unique_effects_etag =
            compute_effects_etag("unique", unique_ver, unique.effects_body());
        let nonunique_effects_etag =
            compute_effects_etag("nonunique", nu_ver, &nonunique_effects_body);

        Self {
            id_to_type,
            unique_ids_by_type,
            nu_per_line,
            nu_ids_by_type,
            nu_max_main_lines,
            effects_body,
            nonunique_effects_body,
            effects_etag,
            unique_effects_etag,
            nonunique_effects_etag,
        }
    }

    pub fn effects_body(&self) -> &Arc<Bytes> {
        &self.effects_body
    }

    pub fn nonunique_effects_body(&self) -> &Arc<Bytes> {
        &self.nonunique_effects_body
    }

    pub fn effects_etag(&self) -> &str {
        &self.effects_etag
    }

    pub fn unique_effects_etag(&self) -> &str {
        &self.unique_effects_etag
    }

    pub fn nonunique_effects_etag(&self) -> &str {
        &self.nonunique_effects_etag
    }

    /// Highest 1-based main effect line number supported across unique (`M1..M4`) and non-unique prints.
    pub(crate) fn max_main_lines(&self) -> u8 {
        self.nu_max_main_lines
            .max(index_core::compact::MAIN_EFFECT_COUNT as u8)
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
    pub(crate) fn match_nonunique_slot(
        &self,
        aliases: &IdGdAliasMap,
        parts: AbilityParts<'_>,
        match_count: u8,
    ) -> Option<RoaringBitmap> {
        if parts.triggers.is_empty() && parts.conditions.is_empty() && parts.outputs.is_empty() {
            return None;
        }
        let mut line_matches: Vec<RoaringBitmap> = Vec::new();
        for line in 1..=self.nu_max_main_lines {
            if let Some(bmp) = self
                .nu_intersect_buckets_on_line(aliases, NonUniqueEffectLine::Main(line), parts)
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
    pub(crate) fn match_nonunique_support(
        &self,
        aliases: &IdGdAliasMap,
        parts: AbilityParts<'_>,
    ) -> Option<RoaringBitmap> {
        self.nu_intersect_buckets_on_line(aliases, NonUniqueEffectLine::Echo, parts)
    }

    /// Compute canonical `idGd`s of `query.part` reachable in `query.region` given the already-
    /// filtered base bitmaps and the edited slot's other two co-constraint buckets (`co1`, `co2`).
    pub(crate) fn reachable_id_gds(&self, query: &ReachableIdGdQuery<'_>) -> Vec<u32> {
        let aliases = query.unique.id_gd_aliases();
        let mut reachable: BTreeSet<u32> = BTreeSet::new();

        if let Some(candidate_ids) = self.unique_ids_by_type.get(&query.part) {
            let lines: &[EffectLine] = match query.region {
                Region::Main(_) => &MAIN_LINES,
                Region::Support => &SUPPORT_LINES,
            };
            collect_reachable_on_lines(
                LineReachabilityCtx {
                    lines: lines.iter().copied(),
                    base: query.unique_base,
                    co1: query.co1,
                    co2: query.co2,
                    min_matches: query.min_matches,
                    candidate_ids,
                },
                &mut reachable,
                |line, ids| union_unique_on_line(query.unique, line, ids),
                |id, line| query.unique.id_gd_per_line().get(&(id, line)),
            );
        }

        if let Some(candidate_ids) = self.nu_ids_by_type.get(&query.part) {
            let nu_lines: Vec<NonUniqueEffectLine> = match query.region {
                Region::Main(_) => (1..=self.nu_max_main_lines)
                    .map(NonUniqueEffectLine::Main)
                    .collect(),
                Region::Support => vec![NonUniqueEffectLine::Echo],
            };
            collect_reachable_on_lines(
                LineReachabilityCtx {
                    lines: nu_lines,
                    base: query.nonunique_base,
                    co1: query.co1,
                    co2: query.co2,
                    min_matches: query.min_matches,
                    candidate_ids,
                },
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
        parts: AbilityParts<'_>,
    ) -> Option<RoaringBitmap> {
        let mut groups: Vec<RoaringBitmap> = Vec::new();
        if !parts.triggers.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, parts.triggers));
        }
        if !parts.conditions.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, parts.conditions));
        }
        if !parts.outputs.is_empty() {
            groups.push(self.nu_union_on_line(aliases, line, parts.outputs));
        }
        let mut it = groups.into_iter();
        let mut bmp = it.next()?;
        for g in it {
            bmp &= g;
        }
        Some(bmp)
    }
}

struct LineReachabilityCtx<'a, I> {
    lines: I,
    base: &'a RoaringBitmap,
    co1: &'a [u32],
    co2: &'a [u32],
    min_matches: usize,
    candidate_ids: &'a [u32],
}

fn collect_reachable_on_lines<'a, L: Copy>(
    ctx: LineReachabilityCtx<'a, impl IntoIterator<Item = L>>,
    reachable: &mut BTreeSet<u32>,
    union_fn: impl Fn(L, &[u32]) -> RoaringBitmap,
    line_bitmap_fn: impl Fn(u32, L) -> Option<&'a RoaringBitmap>,
) {
    if ctx.base.is_empty() {
        return;
    }
    let min_matches = ctx.min_matches.max(1);
    let partials: Vec<(L, RoaringBitmap)> = ctx
        .lines
        .into_iter()
        .filter_map(|line| {
            let mut pl = ctx.base.clone();
            if !ctx.co1.is_empty() {
                pl &= union_fn(line, ctx.co1);
                if pl.is_empty() {
                    return None;
                }
            }
            if !ctx.co2.is_empty() {
                pl &= union_fn(line, ctx.co2);
                if pl.is_empty() {
                    return None;
                }
            }
            Some((line, pl))
        })
        .collect();
    if partials.len() < min_matches {
        return;
    }
    for &id in ctx.candidate_ids {
        if reachable.contains(&id) {
            continue;
        }
        if min_matches <= 1 {
            if partials
                .iter()
                .any(|(line, pl)| line_bitmap_fn(id, *line).is_some_and(|bm| !pl.is_disjoint(bm)))
            {
                reachable.insert(id);
            }
            continue;
        }

        // Track cards matching on >= k distinct lines (`1..=min_matches`) when `matchCount > 1`.
        let mut at_least = vec![RoaringBitmap::new(); min_matches + 1];
        for (line, pl) in &partials {
            let Some(bm) = line_bitmap_fn(id, *line) else {
                continue;
            };
            let hit = pl & bm;
            if hit.is_empty() {
                continue;
            }
            for k in (2..=min_matches).rev() {
                let next = &at_least[k - 1] & &hit;
                at_least[k] |= next;
            }
            at_least[1] |= hit;
            if !at_least[min_matches].is_empty() {
                reachable.insert(id);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::http::api::cards::test_support::test_state;

    #[test]
    fn max_main_lines_is_at_least_four_without_nonunique_index() {
        let state = test_state();
        assert_eq!(
            state.snapshot().effects.max_main_lines(),
            index_core::compact::MAIN_EFFECT_COUNT as u8
        );
    }
}
