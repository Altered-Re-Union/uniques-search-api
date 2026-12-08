use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::http::api::cards::models::EffectCombineMode;
use crate::http::api::cards::parse::{
    parse_match_count_with_max, parse_query_multimap, QueryMultiMap,
};
use crate::http::api::error::{bad_request, map_query_error, ApiResult};
use crate::http::api::search::{parse_kind, parse_request as parse_search_request};
use crate::http::ServerState;
use crate::index::{search_bitmaps, KindFilter};
use crate::index::unified_effects::{ReachableIdGdQuery, Region};

use super::filtered::{other_two_buckets, parse_editing};
use super::models::EffectsFilteredResponse;

const EFFECTS_CACHE_CONTROL: &str = "public, max-age=300";

/// RFC 9110 §13.1.2 weak entity-tag comparison for `If-None-Match`.
fn if_none_match_matches(headers: &HeaderMap, current_etag: &str) -> bool {
    let target = current_etag.strip_prefix("W/").unwrap_or(current_etag).trim();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|raw| {
            raw.split(',').any(|token| {
                let candidate = token.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate).trim() == target
            })
        })
}

pub async fn get_effects_v2(
    State(server): State<ServerState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> ApiResult<Response> {
    let params = parse_query_multimap(query.as_deref())?;
    let scope = parse_kind(&params)?;
    let snapshot = server.app.snapshot();
    let (body, etag) = match scope {
        KindFilter::UniqueOnly => (
            snapshot.index.effects_body(),
            snapshot.effects.unique_effects_etag(),
        ),
        KindFilter::NonUniqueOnly => (
            snapshot.effects.nonunique_effects_body(),
            snapshot.effects.nonunique_effects_etag(),
        ),
        KindFilter::All => (
            snapshot.effects.effects_body(),
            snapshot.effects.effects_etag(),
        ),
    };

    if if_none_match_matches(&headers, etag) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, EFFECTS_CACHE_CONTROL),
            ],
        )
            .into_response());
    }

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, EFFECTS_CACHE_CONTROL),
        ],
        body.as_ref().clone(),
    )
        .into_response())
}

pub async fn get_effects_filtered(
    State(server): State<ServerState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<EffectsFilteredResponse>> {
    let params = parse_query_multimap(query.as_deref())?;
    respond_effects_filtered(&server, &params)
}

pub async fn post_effects_filtered(
    State(server): State<ServerState>,
    body: String,
) -> ApiResult<Json<EffectsFilteredResponse>> {
    let params = parse_query_multimap(Some(&body))?;
    respond_effects_filtered(&server, &params)
}

fn respond_effects_filtered(
    server: &ServerState,
    params: &QueryMultiMap,
) -> ApiResult<Json<EffectsFilteredResponse>> {
    let snapshot = server.app.snapshot();
    let formats_enabled = server
        .settings
        .formats
        .as_ref()
        .is_some_and(|f| f.is_enabled());

    let editing = params
        .get("editing")
        .and_then(|v| v.first())
        .map(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            bad_request(
                "missing required query parameter 'editing' (format '<part>:<slot>', \
                 e.g. trigger:0 or output:support)"
                    .to_string(),
            )
        })?;

    let (part, region) = parse_editing(editing)?;

    let req = parse_search_request(&params, &snapshot, formats_enabled)?;

    // Co-constraints = the edited group's other two boxes (the edited part is ignored).
    let ((co1, co2), min_matches) = match region {
        Region::Main(n) => {
            let slot = req.effects.iter().find(|s| s.index == n);
            let mc_key = format!("effect[{n}][matchCount]");
            let min_m = match slot {
                Some(s) => s.match_count.max(1) as usize,
                None if params.contains_key(&mc_key) => {
                    parse_match_count_with_max(&params, &mc_key, snapshot.effects.max_main_lines())?
                        .max(1) as usize
                }
                None => 1,
            };
            let buckets = match slot {
                Some(s) => other_two_buckets(part, &s.t, &s.c, &s.o),
                None => (Vec::new(), Vec::new()),
            };
            (buckets, min_m)
        }
        Region::Support => (
            other_two_buckets(part, &req.support_t, &req.support_c, &req.support_o),
            1,
        ),
    };

    // Base = the reduced search space (both unique + non-unique) with the edited group removed.
    // Under `effectMode=or`, main effect slots are unioned rather than intersected, so keeping
    // sibling main slots in `base_req` would erroneously restrict reachable options for slot `n`.
    let mut base_req = req.clone();
    match region {
        Region::Main(_) if req.effect_mode == EffectCombineMode::Or => base_req.effects.clear(),
        Region::Main(n) => base_req.effects.retain(|s| s.index != n),
        Region::Support => {
            base_req.support_t.clear();
            base_req.support_c.clear();
            base_req.support_o.clear();
        }
    }
    let (unique_base, nonunique_base) =
        search_bitmaps(&snapshot, &base_req).map_err(map_query_error)?;

    let id_gds = snapshot.effects.reachable_id_gds(&ReachableIdGdQuery {
        unique: snapshot.index.as_ref(),
        unique_base: &unique_base,
        nonunique_base: &nonunique_base,
        part,
        region,
        co1: &co1,
        co2: &co2,
        min_matches,
    });

    Ok(Json(EffectsFilteredResponse {
        editing: editing.to_string(),
        id_gds,
    }))
}
