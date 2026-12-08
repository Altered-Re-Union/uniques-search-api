use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use serde::Serialize;

use crate::collections::{build_collection_bitmaps, parse_refs_body, validate_collection_id};
use crate::http::api::error::{bad_request, internal_server_error, ApiResult};
use crate::http::ServerState;

#[derive(Debug, Serialize)]
pub struct PostCollectionResponse {
    pub collection: String,
    pub count: u64,
}

pub async fn post_collection(
    State(server): State<ServerState>,
    Path(collection_id): Path<String>,
    body: String,
) -> ApiResult<Json<PostCollectionResponse>> {
    validate_collection_id(&collection_id).map_err(bad_request)?;

    let snapshot = server.app.snapshot();
    let snap_for_build = Arc::clone(&snapshot);
    let build_res = tokio::task::spawn_blocking(move || {
        let refs = parse_refs_body(&body);
        if refs.is_empty() {
            return Err("collection must contain at least one reference".to_string());
        }
        build_collection_bitmaps(
            snap_for_build.index.as_ref(),
            snap_for_build.nonunique.as_deref(),
            &refs,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| internal_server_error(format!("collection build task failed: {e}")))?;

    let (count, bitmaps) = build_res.map_err(bad_request)?;

    snapshot
        .collections
        .insert(&collection_id, Arc::new(bitmaps));

    Ok(Json(PostCollectionResponse {
        collection: collection_id,
        count,
    }))
}
