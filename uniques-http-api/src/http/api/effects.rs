mod filtered;
mod handlers;
pub(crate) mod list;
mod models;

use axum::extract::DefaultBodyLimit;
use axum::{routing::get, Router};

use crate::config::CardsSettings;
use crate::http::ServerState;

pub use list::{build_effects_list, serialize_effects_list};

pub fn router(cards: &CardsSettings) -> Router<ServerState> {
    let filtered_route = Router::new().route(
        "/api/v2/effects/filtered",
        get(handlers::get_effects_filtered).post(handlers::post_effects_filtered),
    );
    let filtered_route = if cards.max_post_payload_bytes > 0 {
        filtered_route.layer(DefaultBodyLimit::max(cards.max_post_payload_bytes as usize))
    } else {
        filtered_route
    };
    Router::new()
        .route("/api/v2/effects", get(handlers::get_effects_v2))
        .merge(filtered_route)
}
