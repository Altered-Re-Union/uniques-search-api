//! `GET` and `POST /api/v2/search` — unified unique + non-unique search.
//!
//! Combines `UniquesIndex` and `NonUniqueQueryIndex` behind one response shape (`cards[]` items
//! tagged with `"kind": "unique" | "nonunique"` and serialized as rich `CardV2` objects),
//! supporting unified effect/support/text/format filtering across both branches, branch-specific
//! facets (non-Character types, `NE` faction, `COMMON`/`RARE`/`EXALTED` rarities, and non-standard
//! variations apply to non-uniques), and global sorting across both branches without sorting raw
//! card vectors per request.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::BTreeMap;

use axum::extract::{DefaultBodyLimit, RawQuery, State};
use axum::routing::get;
use axum::{Json, Router};
use index_core::effect_text::canonical_keyword;
use index_core::nonunique::NonUniquePrintMeta;
use index_core::stat_index::StatField;
use roaring::RoaringBitmap;
use serde::Serialize;

use crate::config::CardsSettings;
use crate::http::api::cards::models::{AbilityFilters, CardV2, CardsSort, SortDir, SortField};
use crate::http::api::cards::parse::{
    get_first, parse_artists, parse_collection, parse_collector_numbers, parse_cost_predicate,
    parse_cost_relation, parse_debug_bga_trigram, parse_effect_mode, parse_effect_slots_with_max,
    parse_format, parse_has_no_effect, parse_has_zero_power, parse_id_list, parse_name, parse_q,
    parse_query_multimap, parse_refs, parse_sets, parse_sort, parse_sub_types, parse_u32,
    parse_usize, resolve_collection_filter, resolve_format_filter, validate_text_query,
    QueryMultiMap,
};
use crate::http::api::error::{bad_request, map_query_error, ApiResult};
use crate::http::ServerState;
use crate::index::loader::{faction_sort_rank, normalize_name_for_search, set_release_rank};
use crate::index::{
    search_bitmaps, KeywordMode, KindFilter, NonUniqueQueryIndex, QuerySnapshot, SearchRequest,
    UniquesIndex, VariationKind,
};

pub fn router(cards: &CardsSettings) -> Router<ServerState> {
    let route = Router::new()
        .route("/api/v2/search", get(get_search).post(post_search))
        .route("/api/v2/search/facets", get(get_facets).post(post_facets));
    if cards.max_post_payload_bytes > 0 {
        route.layer(DefaultBodyLimit::max(cards.max_post_payload_bytes as usize))
    } else {
        route
    }
}

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

#[derive(Debug, Serialize)]
struct SearchIter {
    total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
}

#[derive(Debug, Serialize)]
struct SearchResponse {
    iter: SearchIter,
    cards: Vec<SearchCard>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind")]
enum SearchCard {
    #[serde(rename = "nonunique")]
    NonUnique {
        #[serde(flatten)]
        card: CardV2,
    },
    #[serde(rename = "unique")]
    Unique {
        #[serde(flatten)]
        card: CardV2,
    },
}

async fn get_search(
    State(server): State<ServerState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<SearchResponse>> {
    let params = parse_query_multimap(query.as_deref())?;
    respond_search(&server, &params)
}

async fn post_search(
    State(server): State<ServerState>,
    body: String,
) -> ApiResult<Json<SearchResponse>> {
    let params = parse_query_multimap(Some(&body))?;
    respond_search(&server, &params)
}

fn respond_search(server: &ServerState, params: &QueryMultiMap) -> ApiResult<Json<SearchResponse>> {
    let snapshot = server.app.snapshot();
    let formats_enabled = server
        .settings
        .formats
        .as_ref()
        .is_some_and(|f| f.is_enabled());
    let req = parse_request(params, &snapshot, formats_enabled)?;

    let unique = snapshot.index.as_ref();
    let nonunique = snapshot.nonunique.as_deref();
    let (unique_bitmap, nonunique_bitmap) =
        search_bitmaps(&snapshot, &req).map_err(map_query_error)?;

    let nu_total = nonunique_bitmap.len();
    let u_total = unique_bitmap.len();
    let total = nu_total + u_total;

    let offset = match (req.page, req.offset) {
        (Some(p), None) => (p as usize).saturating_sub(1).saturating_mul(req.limit),
        (None, Some(o)) => o,
        (None, None) => 0,
        (Some(_), Some(_)) => {
            return Err(bad_request("cannot combine 'page' and 'cursor'"));
        }
    };

    let picked = select_page(
        unique,
        nonunique,
        &unique_bitmap,
        &nonunique_bitmap,
        &req.sort,
        offset,
        req.limit,
    );

    let picked_len = picked.len();
    let mut cards = Vec::with_capacity(picked_len);
    for item in picked {
        match item {
            PickedCard::NonUnique(print_index) => {
                if let Some(card) = snapshot.hydrate_nonunique(print_index) {
                    cards.push(SearchCard::NonUnique { card });
                }
            }
            PickedCard::Unique(card_index) => {
                let card = snapshot
                    .hydrate_unique(card_index, req.debug_bga_trigram)
                    .map_err(map_query_error)?;
                cards.push(SearchCard::Unique { card });
            }
        }
    }

    // Advance cursor by `picked_len` (not `cards.len()`) so a skipped hydration entry can never
    // stall cursor pagination on the same offset.
    let next_cursor = compute_next_cursor(req.page, offset, picked_len, total);

    Ok(Json(SearchResponse {
        iter: SearchIter {
            total,
            cursor: next_cursor,
            page: req.page,
        },
        cards,
    }))
}

/// `GET` / `POST /api/v2/search/facets`: for the same filters as `/api/v2/search`, how many cards
/// each value of a facet would keep. Lets a UI only offer the options that still lead somewhere.
#[derive(Debug, Serialize)]
struct FacetsResponse {
    /// Subtype reference -> number of matching cards (uniques + non-uniques) carrying it. Counted
    /// with every filter **except** `subTypes[]` itself, so that picking one subtype doesn't hide
    /// the others (`subTypes[]` values are OR'd). Subtypes with no matching card are omitted.
    #[serde(rename = "subTypes")]
    sub_types: BTreeMap<String, u64>,
}

async fn get_facets(
    State(server): State<ServerState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<FacetsResponse>> {
    let params = parse_query_multimap(query.as_deref())?;
    respond_facets(&server, &params)
}

async fn post_facets(
    State(server): State<ServerState>,
    body: String,
) -> ApiResult<Json<FacetsResponse>> {
    let params = parse_query_multimap(Some(&body))?;
    respond_facets(&server, &params)
}

fn respond_facets(server: &ServerState, params: &QueryMultiMap) -> ApiResult<Json<FacetsResponse>> {
    let snapshot = server.app.snapshot();
    let formats_enabled = server
        .settings
        .formats
        .as_ref()
        .is_some_and(|f| f.is_enabled());
    let mut req = parse_request(params, &snapshot, formats_enabled)?;
    req.sub_types.clear();

    let (unique_bitmap, nonunique_bitmap) =
        search_bitmaps(&snapshot, &req).map_err(map_query_error)?;
    let nonunique_subtypes = snapshot.nonunique.as_deref().map(|nu| &nu.subtype);
    Ok(Json(FacetsResponse {
        sub_types: count_by_value(
            [
                (&unique_bitmap, Some(snapshot.index.subtype_bitmaps())),
                (&nonunique_bitmap, nonunique_subtypes),
            ],
        ),
    }))
}

/// For each value, the number of cards of `matches` that carry it, summed over both branches
/// (each branch pairs its matching cards with its own per-value bitmaps). Zero counts are omitted.
fn count_by_value(
    branches: [(&RoaringBitmap, Option<&BTreeMap<String, RoaringBitmap>>); 2],
) -> BTreeMap<String, u64> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for (matches, by_value) in branches {
        if matches.is_empty() {
            continue;
        }
        for (value, bitmap) in by_value.into_iter().flatten() {
            let n = matches.intersection_len(bitmap);
            if n > 0 {
                *counts.entry(value.clone()).or_default() += n;
            }
        }
    }
    counts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickedCard {
    NonUnique(u32),
    Unique(u32),
}

fn select_page(
    unique: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    u_bitmap: &RoaringBitmap,
    nu_bitmap: &RoaringBitmap,
    sort: &Option<CardsSort>,
    offset: usize,
    limit: usize,
) -> Vec<PickedCard> {
    if limit == 0 || (u_bitmap.is_empty() && nu_bitmap.is_empty()) {
        return Vec::new();
    }
    let Some(sort) = sort else {
        let (nu_indices, u_indices) = window_across(nu_bitmap, u_bitmap, offset as u64, limit);
        let mut out = Vec::with_capacity(nu_indices.len() + u_indices.len());
        out.extend(nu_indices.into_iter().map(PickedCard::NonUnique));
        out.extend(u_indices.into_iter().map(PickedCard::Unique));
        return out;
    };

    match sort.field {
        SortField::MainCost => page_by_stat(
            unique,
            nonunique,
            u_bitmap,
            nu_bitmap,
            StatField::MainCost,
            "main_cost",
            sort.dir,
            offset,
            limit,
        ),
        SortField::RecallCost => page_by_stat(
            unique,
            nonunique,
            u_bitmap,
            nu_bitmap,
            StatField::RecallCost,
            "recall_cost",
            sort.dir,
            offset,
            limit,
        ),
        SortField::ForestPower => page_by_stat(
            unique,
            nonunique,
            u_bitmap,
            nu_bitmap,
            StatField::ForestPower,
            "forest_power",
            sort.dir,
            offset,
            limit,
        ),
        SortField::MountainPower => page_by_stat(
            unique,
            nonunique,
            u_bitmap,
            nu_bitmap,
            StatField::MountainPower,
            "mountain_power",
            sort.dir,
            offset,
            limit,
        ),
        SortField::OceanPower => page_by_stat(
            unique,
            nonunique,
            u_bitmap,
            nu_bitmap,
            StatField::OceanPower,
            "ocean_power",
            sort.dir,
            offset,
            limit,
        ),
        SortField::SetDate | SortField::Collector | SortField::Reference | SortField::Name(_) => {
            page_by_family_sort(unique, nonunique, u_bitmap, nu_bitmap, sort, offset, limit)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn page_by_stat(
    unique: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    u_bitmap: &RoaringBitmap,
    nu_bitmap: &RoaringBitmap,
    u_stat: StatField,
    nu_stat: &str,
    dir: SortDir,
    offset: usize,
    limit: usize,
) -> Vec<PickedCard> {
    let mut out = Vec::with_capacity(limit);
    let mut remaining_skip = offset as u64;
    let u_buckets = unique.stats().get(&u_stat);
    let nu_buckets = nonunique.and_then(|nu| nu.stats.get(nu_stat));

    let push_slice = |out: &mut Vec<PickedCard>,
                      remaining_skip: &mut u64,
                      sub: &RoaringBitmap,
                      wrap: fn(u32) -> PickedCard| {
        if out.len() >= limit || sub.is_empty() {
            return;
        }
        let count = sub.len();
        if *remaining_skip >= count {
            *remaining_skip -= count;
            return;
        }
        let need = limit - out.len();
        if *remaining_skip == 0 {
            out.extend(sub.iter().take(need).map(wrap));
        } else if let Some(start_bit) = sub.select(*remaining_skip as u32) {
            out.extend(sub.range(start_bit..).take(need).map(wrap));
        }
        *remaining_skip = 0;
    };

    let bucket_iter: Vec<u8> = match dir {
        SortDir::Asc => (0u8..16).collect(),
        SortDir::Desc => (0u8..16).rev().collect(),
    };

    for value in bucket_iter {
        if out.len() >= limit {
            break;
        }
        if !nu_bitmap.is_empty() {
            if let Some(nu_sub) = nu_buckets.and_then(|b| b.get(&value)) {
                let matched = nu_bitmap & nu_sub;
                push_slice(&mut out, &mut remaining_skip, &matched, PickedCard::NonUnique);
            }
        }
        if !u_bitmap.is_empty() && out.len() < limit {
            if let Some(u_sub) = u_buckets.and_then(|b| b.get(value as usize)) {
                let matched = u_bitmap & u_sub;
                push_slice(&mut out, &mut remaining_skip, &matched, PickedCard::Unique);
            }
        }
    }

    // NULLS LAST: Heroes, Spells, Landmarks, Tokens without this stat always come after 0..=15.
    if out.len() < limit && !nu_bitmap.is_empty() {
        if let Some(missing) = nonunique.and_then(|nu| nu.stat_missing.get(nu_stat)) {
            let matched = nu_bitmap & missing;
            push_slice(&mut out, &mut remaining_skip, &matched, PickedCard::NonUnique);
        }
    }

    out
}

fn page_by_family_sort(
    unique: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    u_bitmap: &RoaringBitmap,
    nu_bitmap: &RoaringBitmap,
    sort: &CardsSort,
    offset: usize,
    limit: usize,
) -> Vec<PickedCard> {
    let fsi = unique.family_sort_index();

    let nu_ordered: Vec<u32> = if let (Some(nu), false) = (nonunique, nu_bitmap.is_empty()) {
        let base: Vec<u32> = match (&sort.field, sort.dir) {
            (SortField::SetDate, SortDir::Asc) => nu
                .sort_index
                .set_date_asc
                .iter()
                .copied()
                .filter(|&i| nu_bitmap.contains(i))
                .collect(),
            (SortField::SetDate, SortDir::Desc) => nu
                .sort_index
                .set_date_desc
                .iter()
                .copied()
                .filter(|&i| nu_bitmap.contains(i))
                .collect(),
            (SortField::Collector, dir) => {
                let mut v: Vec<u32> = nu
                    .sort_index
                    .collector_asc
                    .iter()
                    .copied()
                    .filter(|&i| nu_bitmap.contains(i))
                    .collect();
                if dir == SortDir::Desc {
                    v.reverse();
                }
                v
            }
            (SortField::Reference, dir) => {
                let mut v: Vec<u32> = nu
                    .sort_index
                    .reference_asc
                    .iter()
                    .copied()
                    .filter(|&i| nu_bitmap.contains(i))
                    .collect();
                if dir == SortDir::Desc {
                    v.reverse();
                }
                v
            }
            (SortField::Name(locale), dir) => {
                let src = nu
                    .sort_index
                    .name_asc_by_locale
                    .get(locale.as_str())
                    .or_else(|| nu.sort_index.name_asc_by_locale.get("en_US"))
                    .unwrap_or(&nu.sort_index.reference_asc);
                let mut v: Vec<u32> = src.iter().copied().filter(|&i| nu_bitmap.contains(i)).collect();
                if dir == SortDir::Desc {
                    v.reverse();
                }
                v
            }
            _ => Vec::new(),
        };
        base
    } else {
        Vec::new()
    };

    // Fast path: nonunique-only (the primary "Toutes les cartes" browsing case!).
    if u_bitmap.is_empty() {
        return nu_ordered
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(PickedCard::NonUnique)
            .collect();
    }

    let (u_ranges, reverse_ranges, reverse_within): (&[_], bool, bool) = match (&sort.field, sort.dir) {
        (SortField::SetDate, SortDir::Asc) => (&fsi.set_date_asc, false, false),
        (SortField::SetDate, SortDir::Desc) => (&fsi.set_date_desc, false, false),
        (SortField::Collector, SortDir::Asc) => (&fsi.collector_asc, false, false),
        (SortField::Collector, SortDir::Desc) => (&fsi.collector_asc, true, true),
        (SortField::Reference, SortDir::Asc) => (&fsi.reference_asc, false, false),
        (SortField::Reference, SortDir::Desc) => (&fsi.reference_asc, true, true),
        (SortField::Name(locale), SortDir::Asc) => (
            fsi.name_asc_by_locale
                .get(locale.as_str())
                .or_else(|| fsi.name_asc_by_locale.get("en_US"))
                .unwrap_or(&fsi.reference_asc),
            false,
            false,
        ),
        (SortField::Name(locale), SortDir::Desc) => (
            fsi.name_asc_by_locale
                .get(locale.as_str())
                .or_else(|| fsi.name_asc_by_locale.get("en_US"))
                .unwrap_or(&fsi.reference_asc),
            true,
            true,
        ),
        _ => return Vec::new(),
    };

    // Fast path: unique-only.
    if nu_ordered.is_empty() {
        let mut out = Vec::with_capacity(limit);
        let mut remaining_skip = offset as u64;
        let iter: Box<dyn Iterator<Item = &_>> = if reverse_ranges {
            Box::new(u_ranges.iter().rev())
        } else {
            Box::new(u_ranges.iter())
        };
        for range in iter {
            if out.len() >= limit {
                break;
            }
            let count = u_bitmap.range_cardinality(range.start..range.end);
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
            if reverse_within {
                out.extend(
                    u_bitmap
                        .range(range.start..range.end)
                        .rev()
                        .skip(skip)
                        .take(need)
                        .map(PickedCard::Unique),
                );
            } else {
                out.extend(
                    u_bitmap
                        .range(range.start..range.end)
                        .skip(skip)
                        .take(need)
                        .map(PickedCard::Unique),
                );
            }
        }
        return out;
    }

    // Two-way merge when BOTH nonunique and unique results are non-empty under family sort.
    let nu_ref = nonunique.expect("nu_ordered non-empty implies nonunique is Some");
    let mut nu_pos = 0usize;
    let mut u_range_pos = 0usize;
    let u_len = u_ranges.len();

    let mut current_u: Option<(crate::index::loader::FamilySpanRange, u64, usize)> = None;
    let mut remaining_skip = offset as u64;
    let mut out = Vec::with_capacity(limit);

    let catalog = unique.catalog();

    while out.len() < limit {
        // Advance `current_u` to next non-empty family span if needed.
        if current_u.is_none() {
            while u_range_pos < u_len {
                let r = if reverse_ranges {
                    u_ranges[u_len - 1 - u_range_pos]
                } else {
                    u_ranges[u_range_pos]
                };
                u_range_pos += 1;
                let cnt = u_bitmap.range_cardinality(r.start..r.end);
                if cnt > 0 {
                    current_u = Some((r, cnt, 0));
                    break;
                }
            }
        }

        let Some(&nu_idx) = nu_ordered.get(nu_pos) else {
            // Drain remaining unique ranges.
            if let Some((r, cnt, consumed)) = current_u.take() {
                let avail = cnt - (consumed as u64);
                if remaining_skip >= avail {
                    remaining_skip -= avail;
                } else {
                    let skip = consumed + (remaining_skip as usize);
                    remaining_skip = 0;
                    let need = limit - out.len();
                    if reverse_within {
                        out.extend(
                            u_bitmap
                                .range(r.start..r.end)
                                .rev()
                                .skip(skip)
                                .take(need)
                                .map(PickedCard::Unique),
                        );
                    } else {
                        out.extend(
                            u_bitmap
                                .range(r.start..r.end)
                                .skip(skip)
                                .take(need)
                                .map(PickedCard::Unique),
                        );
                    }
                }
                continue;
            }
            break;
        };

        let Some((u_range, u_cnt, u_consumed)) = current_u else {
            // Drain remaining non-uniques.
            let skip = (remaining_skip as usize).min(nu_ordered.len() - nu_pos);
            let need = limit - out.len();
            out.extend(
                nu_ordered[nu_pos + skip..]
                    .iter()
                    .take(need)
                    .copied()
                    .map(PickedCard::NonUnique),
            );
            break;
        };

        let ord = match catalog.family_index_for_bit(u_range.start) {
            Ok(fam_idx) => compare_nu_vs_family(nu_ref, nu_idx, unique, fam_idx, &sort.field, sort.dir),
            Err(_) => Ordering::Less,
        };

        if ord != Ordering::Greater {
            nu_pos += 1;
            if remaining_skip > 0 {
                remaining_skip -= 1;
            } else {
                out.push(PickedCard::NonUnique(nu_idx));
            }
        } else {
            let avail = u_cnt - (u_consumed as u64);
            if remaining_skip >= avail {
                remaining_skip -= avail;
                current_u = None;
            } else {
                let skip = u_consumed + (remaining_skip as usize);
                remaining_skip = 0;
                let need = limit - out.len();
                let taken: Vec<u32> = if reverse_within {
                    u_bitmap
                        .range(u_range.start..u_range.end)
                        .rev()
                        .skip(skip)
                        .take(need)
                        .collect()
                } else {
                    u_bitmap
                        .range(u_range.start..u_range.end)
                        .skip(skip)
                        .take(need)
                        .collect()
                };
                let new_consumed = skip + taken.len();
                out.extend(taken.into_iter().map(PickedCard::Unique));
                if (new_consumed as u64) >= u_cnt {
                    current_u = None;
                } else {
                    current_u = Some((u_range, u_cnt, new_consumed));
                }
            }
        }
    }

    out
}

fn compare_nu_vs_family(
    nu: &NonUniqueQueryIndex,
    nu_idx: u32,
    unique: &UniquesIndex,
    fam_idx: usize,
    field: &SortField,
    dir: SortDir,
) -> Ordering {
    let catalog = unique.catalog();
    let fam = &catalog.families[fam_idx];
    let nu_ref = nu.catalog.reference_for_index(nu_idx).unwrap_or("");
    let nu_meta: Option<&NonUniquePrintMeta> = nu.print_for(nu_idx);
    let nu_set = nu_meta.map(|m| m.set.as_str()).unwrap_or("");
    let nu_faction = nu_meta.map(|m| m.faction.as_str()).unwrap_or("");
    let u_set = fam.source_set.as_deref().unwrap_or(&catalog.set);

    let nu_num = nu_meta
        .and_then(|m| m.collector_number.as_deref())
        .and_then(|s| s.split('-').nth(1))
        .and_then(|seg| seg.parse::<u32>().ok())
        .unwrap_or(u32::MAX);
    let u_col_str = fam
        .collector_family_number
        .as_deref()
        .unwrap_or(&fam.family_number);
    let u_num = u_col_str.parse::<u32>().unwrap_or(u32::MAX);

    match field {
        SortField::SetDate => {
            if dir == SortDir::Desc {
                (
                    Reverse(set_release_rank(nu_set)),
                    faction_sort_rank(nu_faction),
                    nu_num,
                    nu_ref,
                )
                    .cmp(&(
                        Reverse(set_release_rank(u_set)),
                        faction_sort_rank(&fam.faction),
                        u_num,
                        fam.first_reference.as_str(),
                    ))
            } else {
                (
                    set_release_rank(nu_set),
                    faction_sort_rank(nu_faction),
                    nu_num,
                    nu_ref,
                )
                    .cmp(&(
                        set_release_rank(u_set),
                        faction_sort_rank(&fam.faction),
                        u_num,
                        fam.first_reference.as_str(),
                    ))
            }
        }
        SortField::Collector => {
            let nu_code = nu_meta
                .and_then(|m| m.set_code.as_deref())
                .unwrap_or(nu_set);
            let u_code = fam.set.code.as_deref().unwrap_or(u_set);
            let ord = (
                nu_code,
                faction_sort_rank(nu_faction),
                nu_num,
                set_release_rank(nu_set),
                nu_ref,
            )
                .cmp(&(
                    u_code,
                    faction_sort_rank(&fam.faction),
                    u_num,
                    set_release_rank(u_set),
                    fam.first_reference.as_str(),
                ));
            if dir == SortDir::Desc {
                ord.reverse()
            } else {
                ord
            }
        }
        SortField::Reference => {
            let ord = nu_ref.cmp(&fam.first_reference);
            if dir == SortDir::Desc {
                ord.reverse()
            } else {
                ord
            }
        }
        SortField::Name(locale) => {
            let nu_name = nu
                .normalized_names
                .get(nu_idx as usize)
                .and_then(|m| {
                    m.get(locale.as_str())
                        .or_else(|| m.get("en_US"))
                        .or_else(|| m.values().next())
                })
                .map(String::as_str)
                .unwrap_or(nu_ref);
            let u_name: Cow<'_, str> = match unique
                .family_sort_index()
                .normalized_name(locale.as_str(), fam_idx)
            {
                Some(cached) => Cow::Borrowed(cached),
                None => {
                    let u_raw = fam
                        .name
                        .get(locale.as_str())
                        .or_else(|| fam.name.get("en_US"))
                        .or_else(|| fam.name.values().next())
                        .map(String::as_str)
                        .unwrap_or("");
                    Cow::Owned(normalize_name_for_search(u_raw))
                }
            };
            let ord = (nu_name, set_release_rank(nu_set), nu_ref).cmp(&(
                u_name.as_ref(),
                set_release_rank(u_set),
                fam.first_reference.as_str(),
            ));
            if dir == SortDir::Desc {
                ord.reverse()
            } else {
                ord
            }
        }
        _ => Ordering::Equal,
    }
}

/// Rank-based window spanning `first` (`0..first.len()`) followed by `second`
/// (`first.len()..total`), pulling `[offset .. offset + limit)` into `(picked_first, picked_second)`
/// via `select` + bounded range iteration.
fn window_across(
    first: &RoaringBitmap,
    second: &RoaringBitmap,
    offset: u64,
    limit: usize,
) -> (Vec<u32>, Vec<u32>) {
    if limit == 0 {
        return (Vec::new(), Vec::new());
    }
    let first_len = first.len();
    let mut picked_first = Vec::new();
    let mut picked_second = Vec::new();

    if offset < first_len {
        if let Some(start) = first.select(offset as u32) {
            picked_first.extend(first.range(start..).take(limit));
        }
    }

    let remaining = limit - picked_first.len();
    if remaining > 0 {
        let second_offset = offset.saturating_sub(first_len);
        if let Some(start) = u32::try_from(second_offset)
            .ok()
            .and_then(|rank| second.select(rank))
        {
            picked_second.extend(second.range(start..).take(remaining));
        }
    }

    (picked_first, picked_second)
}

pub(crate) fn parse_request(
    params: &QueryMultiMap,
    snapshot: &QuerySnapshot,
    formats_enabled: bool,
) -> ApiResult<SearchRequest> {
    let index = snapshot.index.as_ref();
    let format_index = snapshot.formats.as_ref();
    let collections = &snapshot.collections;
    let q = parse_q(params)?;
    let name = parse_name(params)?;
    let effect_text = parse_nonempty_param(params, &["effectText", "effect_text"]);
    if let Some(ref et) = effect_text {
        validate_text_query("effectText", et)?;
    }
    let effects = parse_effect_slots_with_max(params, snapshot.effects.max_main_lines())?;
    let effect_mode = parse_effect_mode(params)?;
    let support_t = parse_id_list(params, "support[t]")?;
    let support_c = parse_id_list(params, "support[c]")?;
    let support_o = parse_id_list(params, "support[o]")?;
    if !effects.is_empty() || !support_t.is_empty() || !support_c.is_empty() || !support_o.is_empty()
    {
        let ability_filters = AbilityFilters {
            effects: effects.clone(),
            effect_mode,
            support_t: support_t.clone(),
            support_c: support_c.clone(),
            support_o: support_o.clone(),
        };
        snapshot
            .effects
            .validate_filters(index.id_gd_aliases(), &ability_filters)
            .map_err(|e| bad_request(e.message()))?;
    }

    let factions = parse_factions_str(params)?;
    let sets = parse_all_sets(params)?;
    let rarities = parse_rarities(params)?;
    let card_types = parse_card_types(params);
    let sub_types = parse_sub_types(params);
    let keywords = parse_keywords(params);
    let keyword_mode = parse_keyword_mode(params)?;
    let products = parse_products(params)?;
    let variations = parse_variations(params)?;
    let serialized = parse_opt_bool_any(params, &["serialized", "isSerialized"])?;
    let family = match get_first(params, "family") {
        Some(raw) if !raw.trim().is_empty() => Some(
            raw.trim()
                .parse::<i64>()
                .map_err(|_| bad_request(format!("invalid 'family': '{raw}'")))?,
        ),
        _ => None,
    };
    let banned = parse_opt_bool_any(params, &["banned", "isBanned"])?;
    let errated = parse_opt_bool_any(params, &["errated", "isErrated"])?;
    let suspended = parse_opt_bool_any(params, &["suspended", "isSuspended"])?;

    let main_cost = parse_cost_predicate(params, "mainCost")?;
    let recall_cost = parse_cost_predicate(params, "recallCost")?;
    let mountain_power = parse_cost_predicate(params, "mountainPower")?;
    let ocean_power = parse_cost_predicate(params, "oceanPower")?;
    let forest_power = parse_cost_predicate(params, "forestPower")?;
    let cost_relation = parse_cost_relation(params)?;
    let has_no_effect = parse_has_no_effect(params)?;
    let has_zero_power = parse_has_zero_power(params)?;
    let artists = parse_artists(params);
    let refs = parse_refs(params);
    let collector_numbers = parse_collector_numbers(params);

    let format = resolve_format_filter(parse_format(params), formats_enabled, format_index)?;
    let collection = resolve_collection_filter(parse_collection(params), collections)?;
    let kind = parse_kind(params)?;
    let sort = parse_sort(params)?;

    let limit = match get_first(params, "limit").or_else(|| get_first(params, "itemsPerPage")) {
        Some(s) => {
            let n = parse_usize("limit", s)?;
            if n == 0 || n > MAX_LIMIT {
                return Err(bad_request(format!(
                    "'limit' must be between 1 and {MAX_LIMIT}, got {n}"
                )));
            }
            n
        }
        None => DEFAULT_LIMIT,
    };

    let page = match get_first(params, "page") {
        Some(s) if !s.trim().is_empty() => {
            let n = parse_u32("page", s.trim())?;
            if n == 0 {
                return Err(bad_request("'page' must be >= 1"));
            }
            Some(n)
        }
        _ => None,
    };
    let offset = match get_first(params, "cursor") {
        Some(s) if !s.trim().is_empty() => Some(parse_usize("cursor", s.trim())?),
        _ => None,
    };
    if page.is_some() && offset.is_some() {
        return Err(bad_request("cannot combine 'page' and 'cursor'"));
    }

    let debug_bga_trigram = parse_debug_bga_trigram(params);

    Ok(SearchRequest {
        q,
        name,
        effect_text,
        effects,
        effect_mode,
        support_t,
        support_c,
        support_o,
        factions,
        sets,
        rarities,
        card_types,
        sub_types,
        keywords,
        keyword_mode,
        products,
        variations,
        serialized,
        family,
        banned,
        errated,
        suspended,
        main_cost,
        recall_cost,
        mountain_power,
        ocean_power,
        forest_power,
        cost_relation,
        has_no_effect,
        has_zero_power,
        artists,
        refs,
        collector_numbers,
        format,
        collection,
        kind,
        sort,
        page,
        offset,
        limit,
        debug_bga_trigram,
    })
}

fn parse_nonempty_param(params: &QueryMultiMap, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(raw) = get_first(params, k) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_opt_bool_any(params: &QueryMultiMap, keys: &[&str]) -> ApiResult<Option<bool>> {
    for k in keys {
        if let Some(raw) = get_first(params, k) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            return match trimmed.to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Some(true)),
                "false" | "0" => Ok(Some(false)),
                _ => Err(bad_request(format!(
                    "invalid '{k}': expected true/false, got '{raw}'"
                ))),
            };
        }
    }
    Ok(None)
}

fn collect_multi_values(params: &QueryMultiMap, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for key in keys {
        if let Some(values) = params.get(*key) {
            for raw in values {
                for part in raw.split(',') {
                    let s = part.trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
    out
}

fn parse_factions_str(params: &QueryMultiMap) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for v in collect_multi_values(params, &["faction[]", "faction", "factions[]", "factions"]) {
        let upper = v.to_ascii_uppercase();
        if !matches!(upper.as_str(), "AX" | "BR" | "LY" | "MU" | "OR" | "YZ" | "NE") {
            return Err(bad_request(format!("unknown faction '{v}'")));
        }
        if !out.contains(&upper) {
            out.push(upper);
        }
    }
    Ok(out)
}

fn parse_all_sets(params: &QueryMultiMap) -> ApiResult<Vec<String>> {
    let mut out = parse_sets(params)?;
    for s in collect_multi_values(params, &["cardSet[]", "cardSet", "edition[]", "edition"]) {
        let upper = s.trim().to_ascii_uppercase();
        if !upper.is_empty() && !out.iter().any(|existing| existing.eq_ignore_ascii_case(&upper)) {
            out.push(upper);
        }
    }
    Ok(out)
}

fn parse_rarities(params: &QueryMultiMap) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for v in collect_multi_values(params, &["rarity[]", "rarity"]) {
        let code = match v.to_ascii_uppercase().as_str() {
            "C" | "COMMON" => "C",
            "R" | "RARE" => "R",
            "E" | "EXALTED" => "E",
            "U" | "UNIQUE" => "U",
            _ => return Err(bad_request(format!("unknown rarity '{v}'"))),
        }
        .to_string();
        if !out.contains(&code) {
            out.push(code);
        }
    }
    Ok(out)
}

fn compute_next_cursor(
    page: Option<u32>,
    offset: usize,
    picked_len: usize,
    total: u64,
) -> Option<u64> {
    if page.is_some() || picked_len == 0 {
        return None;
    }
    let next = (offset as u64).saturating_add(picked_len as u64);
    (next < total).then_some(next)
}

/// Parse `cardType[]` / `type[]` values into canonical uppercase type codes.
///
/// Legacy `PERMANENT` maps strictly to `LANDMARK_PERMANENT` (matching Altered Set 1 naming and
/// `alteredcore-website`'s `card-filters.ts` / `altered.json` contract); callers wanting
/// Expedition Permanents pass `EXPEDITION_PERMANENT` explicitly.
fn parse_card_types(params: &QueryMultiMap) -> Vec<String> {
    let mut out = Vec::new();
    for v in collect_multi_values(
        params,
        &["cardType[]", "cardType", "type[]", "type", "cardTypes[]"],
    ) {
        let upper = match v.to_ascii_uppercase().as_str() {
            "PERMANENT" => "LANDMARK_PERMANENT".to_string(),
            other => other.to_string(),
        };
        if !out.contains(&upper) {
            out.push(upper);
        }
    }
    out
}

fn parse_keywords(params: &QueryMultiMap) -> Vec<String> {
    let mut out = Vec::new();
    for v in collect_multi_values(params, &["keywords[]", "keywords", "keyword[]", "keyword"]) {
        let upper = v.to_ascii_uppercase();
        let mapped = match upper.as_str() {
            "SUPPORT" => Some("ECHO".to_string()),
            _ => canonical_keyword(&upper),
        };
        if let Some(canon) = mapped {
            if !out.contains(&canon) {
                out.push(canon);
            }
        }
    }
    out
}

fn parse_keyword_mode(params: &QueryMultiMap) -> ApiResult<KeywordMode> {
    match get_first(params, "keywordMode") {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
            "or" => Ok(KeywordMode::Or),
            "and" => Ok(KeywordMode::And),
            _ => Err(bad_request(format!(
                "invalid 'keywordMode': expected or|and, got '{raw}'"
            ))),
        },
        _ => Ok(KeywordMode::Or),
    }
}

fn parse_products(params: &QueryMultiMap) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for v in collect_multi_values(params, &["product[]", "product"]) {
        let upper = v.to_ascii_uppercase();
        if !matches!(upper.as_str(), "B" | "A" | "P") {
            return Err(bad_request(format!("unknown product '{v}'")));
        }
        if !out.contains(&upper) {
            out.push(upper);
        }
    }
    Ok(out)
}

fn parse_variations(params: &QueryMultiMap) -> ApiResult<Vec<VariationKind>> {
    let mut out = Vec::new();
    for v in collect_multi_values(params, &["variation[]", "variation"]) {
        let kind = match v.to_ascii_lowercase().as_str() {
            "standard" | "base" => VariationKind::Standard,
            "altart" | "alt_art" | "alt-art" | "alt" => VariationKind::AltArt,
            "promo" => VariationKind::Promo,
            "serialized" => VariationKind::Serialized,
            _ => return Err(bad_request(format!("unknown variation '{v}'"))),
        };
        if !out.contains(&kind) {
            out.push(kind);
        }
    }
    Ok(out)
}

pub(crate) fn parse_kind(params: &QueryMultiMap) -> ApiResult<KindFilter> {
    match get_first(params, "kind") {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
            "all" | "both" | "unified" => Ok(KindFilter::All),
            "unique" | "uniques" => Ok(KindFilter::UniqueOnly),
            "nonunique" | "non-unique" | "non_unique" | "nonuniques" => {
                Ok(KindFilter::NonUniqueOnly)
            }
            _ => Err(bad_request(format!(
                "invalid 'kind': expected all|unified|unique|nonunique, got '{raw}'"
            ))),
        },
        _ => Ok(KindFilter::All),
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_next_cursor, parse_card_types, window_across, QueryMultiMap};
    use roaring::RoaringBitmap;

    fn bitmap(values: impl IntoIterator<Item = u32>) -> RoaringBitmap {
        values.into_iter().collect()
    }

    #[test]
    fn entirely_within_first() {
        let first = bitmap(0..30);
        let second = bitmap(100..200);
        let (a, b) = window_across(&first, &second, 0, 10);
        assert_eq!(a, (0..10).collect::<Vec<_>>());
        assert!(b.is_empty());
    }

    #[test]
    fn straddles_the_boundary() {
        let first = bitmap(0..30);
        let second = bitmap(1000..1100);
        let (a, b) = window_across(&first, &second, 20, 20);
        assert_eq!(a, (20..30).collect::<Vec<_>>());
        assert_eq!(b, (1000..1010).collect::<Vec<_>>());
    }

    #[test]
    fn entirely_within_second() {
        let first = bitmap(0..30);
        let second = bitmap(1000..1100);
        let (a, b) = window_across(&first, &second, 30, 10);
        assert!(a.is_empty());
        assert_eq!(b, (1000..1010).collect::<Vec<_>>());
    }

    #[test]
    fn beyond_both_returns_empty() {
        let first = bitmap(0..30);
        let second = bitmap(1000..1100);
        let (a, b) = window_across(&first, &second, 1000, 10);
        assert!(a.is_empty());
        assert!(b.is_empty());
    }

    #[test]
    fn page_one_matches_no_page_default() {
        let first = bitmap(0..30);
        let second = bitmap(1000..1100);
        let default = window_across(&first, &second, 0, 10);
        let page_one = window_across(&first, &second, (1u32.saturating_sub(1) as u64) * 10, 10);
        assert_eq!(default, page_one);
    }

    #[test]
    fn permanent_alias_maps_only_to_landmark_permanent_and_deduplicates() {
        let mut params = QueryMultiMap::new();
        params.insert(
            "cardType[]".to_string(),
            vec!["permanent".to_string(), "LANDMARK_PERMANENT".to_string()],
        );
        assert_eq!(
            parse_card_types(&params),
            vec!["LANDMARK_PERMANENT".to_string()]
        );

        params.insert(
            "type[]".to_string(),
            vec!["EXPEDITION_PERMANENT".to_string()],
        );
        let types = parse_card_types(&params);
        assert!(types.contains(&"LANDMARK_PERMANENT".to_string()));
        assert!(types.contains(&"EXPEDITION_PERMANENT".to_string()));
        assert_eq!(types.len(), 2);
    }

    #[test]
    fn compute_next_cursor_advances_by_picked_len_and_stops_at_total() {
        // Even if a picked non-unique failed hydration (cards.len() < picked_len), advancing by
        // picked_len guarantees pagination progresses past the skipped offset.
        assert_eq!(compute_next_cursor(None, 0, 10, 25), Some(10));
        assert_eq!(compute_next_cursor(None, 10, 10, 25), Some(20));
        assert_eq!(compute_next_cursor(None, 20, 5, 25), None);
        assert_eq!(compute_next_cursor(None, 0, 0, 25), None);
        assert_eq!(compute_next_cursor(Some(1), 0, 10, 25), None);
    }
}
