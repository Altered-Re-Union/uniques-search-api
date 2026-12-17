mod handlers;

use axum::{
    routing::{get, post},
    Router,
};

use crate::http::ServerState;

pub fn router() -> Router<ServerState> {
    Router::new()
        .route("/healthz", get(handlers::healthz))
        .route("/internal/reload", post(handlers::internal_reload))
}
