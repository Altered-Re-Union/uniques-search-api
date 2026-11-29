use axum::extract::{RawQuery, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::http::api::cards::parse::{parse_match_count, parse_query_multimap};
use crate::http::api::error::{bad_request, map_query_error, ApiResult};
use crate::http::api::search::parse_request as parse_search_request;
use crate::http::ServerState;
use crate::index::search_bitmaps;
use crate::index::unified_effects::{ReachableIdGdQuery, Region};

use super::filtered::{other_two_buckets, parse_editing};
use super::models::EffectsFilteredResponse;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectsKind {
    All,
    Unique,
    NonUnique,
}

pub async fn get_effects_v2(
    State(server): State<ServerState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Response> {
    let params = parse_query_multimap(query.as_deref())?;
    let mut scope = EffectsKind::All;
    if let Some(kinds) = params.get("kind") {
        for raw in kinds {
            scope = match raw.trim().to_ascii_lowercase().as_str() {
                "unique" | "uniques" => EffectsKind::Unique,
                "nonunique" | "non-unique" | "non_unique" | "nonuniques" => EffectsKind::NonUnique,
                "all" | "unified" | "" => EffectsKind::All,
                other => return Err(bad_request(format!("unknown kind '{other}'"))),
            };
        }
    }
    let snapshot = server.app.snapshot();
    let body = match scope {
        EffectsKind::Unique => snapshot.index.effects_body().as_ref().clone(),
        EffectsKind::NonUnique => snapshot.effects.nonunique_effects_body().as_ref().clone(),
        EffectsKind::All => snapshot.effects.effects_body().as_ref().clone(),
    };
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response())
}

pub async fn get_effects_filtered(
    State(server): State<ServerState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<EffectsFilteredResponse>> {
    let params = parse_query_multimap(query.as_deref())?;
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
                    parse_match_count(&params, &mc_key)?.max(1) as usize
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
    let mut base_req = req.clone();
    match region {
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
