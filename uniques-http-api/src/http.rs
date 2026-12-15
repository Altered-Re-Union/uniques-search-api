pub(crate) mod admin;
pub mod api;
pub mod extract;
pub mod state;

use axum::http::HeaderValue;
use axum::Router;
use tower_http::cors::{AllowOrigin, CorsLayer};

pub use extract::IndexSnapshot;
pub use state::{AppState, QuerySnapshot, ServerState};

fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins: Vec<HeaderValue> = allowed_origins
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter_map(|s| HeaderValue::from_str(s).ok())
        .collect();
    if origins.is_empty() {
        CorsLayer::permissive()
    } else {
        CorsLayer::permissive().allow_origin(AllowOrigin::list(origins))
    }
}

pub fn app(server: ServerState) -> Router {
    let collections = server.settings.collections.clone();
    let cards = server.settings.cards.clone();
    let cors = build_cors_layer(&server.settings.http.cors_allowed_origins);
    Router::new()
        .merge(admin::router())
        .merge(api::router(&collections, &cards))
        .layer(cors)
        .with_state(server)
}
