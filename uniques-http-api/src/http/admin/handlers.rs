use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Serialize;

use crate::http::ServerState;
use crate::index::reload_nonunique_once;

#[derive(Serialize)]
pub struct HelloResponse {
    pub message: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadResponse {
    pub reloaded: bool,
    pub previous_version: u64,
    pub current_version: u64,
}

pub async fn healthz() -> Json<HelloResponse> {
    Json(HelloResponse {
        message: "Hello World",
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub async fn internal_reload(
    State(server): State<ServerState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(expected) = server.settings.reload_api_key() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let provided = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let previous_version = server.app.current_nonunique_version();
    let Some(source) = server.nonunique_source.as_ref() else {
        return (
            StatusCode::OK,
            Json(ReloadResponse {
                reloaded: false,
                previous_version,
                current_version: previous_version,
            }),
        )
            .into_response();
    };

    match reload_nonunique_once(&server.app, &server.settings, source).await {
        Ok(Some((old_v, new_v))) => (
            StatusCode::OK,
            Json(ReloadResponse {
                reloaded: true,
                previous_version: old_v,
                current_version: new_v,
            }),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::OK,
            Json(ReloadResponse {
                reloaded: false,
                previous_version,
                current_version: server.app.current_nonunique_version(),
            }),
        )
            .into_response(),
        Err(err) => {
            eprintln!("internal_reload failed: {err:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("reload failed: {err}")).into_response()
        }
    }
}
