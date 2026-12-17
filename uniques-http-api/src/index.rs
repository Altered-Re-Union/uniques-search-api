pub mod loader;
mod query;
mod reload;
pub mod snapshot;
pub mod text_search;
pub mod unified_effects;
pub mod uniques_index;

pub use loader::{
    load_app_state, load_app_state_from_http, load_app_state_from_object_store, load_index,
    load_index_from_http, load_index_from_object_store, HttpIndexClient, NonUniqueQueryIndex,
    ObjectStoreIndexClient,
};
pub use reload::{
    reload_nonunique_once, spawn_hot_reload, spawn_nonunique_hot_reload, AnyIndexSource,
    DiskIndexSource, NonUniqueOverlaySource, RemoteIndexSource,
};
pub use query::QueryError;
pub(crate) use snapshot::CardLookupError;
pub use snapshot::QuerySnapshot;
pub use unified_effects::UnifiedEffectIndex;
pub use uniques_index::{CardResolveError, UniquesIndex};
pub(crate) use query::{
    build_bitmap, card_v2_from_index, cards_from_indices, combine_effect_bitmaps,
    enrich_unique_card_v2, evaluate_cost_predicate, families_from_bitmap, nonunique_card_v2,
    page_cards_v2_sorted, search_bitmaps, subtype_names_from_index, KeywordMode, KindFilter,
    SearchRequest, VariationKind,
};
