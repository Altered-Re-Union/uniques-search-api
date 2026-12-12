pub mod artists;
pub mod cards;
pub mod collections;
pub(crate) mod error;
pub mod effects;
pub mod family;
pub mod search;

use axum::Router;

use crate::config::{CardsSettings, CollectionsSettings};
use crate::http::ServerState;

pub fn router(collections: &CollectionsSettings, cards: &CardsSettings) -> Router<ServerState> {
    Router::new()
        .merge(artists::router())
        .merge(cards::router(cards))
        .merge(collections::router(collections))
        .merge(effects::router(cards))
        .merge(family::router())
        .merge(search::router(cards))
}
