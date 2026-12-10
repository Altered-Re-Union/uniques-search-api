# Architecture overview

This document explains how **rust-cards-api** is designed, from offline index construction (`index-core` / `cli-indexer`) to the in-memory HTTP search service (`uniques-http-api`).

For exact on-disk byte layouts and external consumers, see [ALL_SETS index format](ALL_SETS-index-format.md). For CLI flags and HTTP contracts, see [CLI reference](cli-reference.md) and [HTTP API spec](api-spec.md).

---

## Motivation

[Altered TCG](https://www.altered.gg/) combines millions of **Unique** character prints (randomized abilities and stats per instance within a card family) with thousands of **non-Unique** prints (`COMMON`, `RARE`, `EXALTED`, promo/alt-art/serialized variants across Characters, Spells, Permanents, Heroes, and Tokens). Players and deck builders need sub-second queries combining:

- **Structured abilities (`idGd`)** — e.g. “cards whose main effect has trigger X and output Y on the same ability line, or occurring at least twice”
- **Normalized text & localized keywords** — accent/punctuation-insensitive word and phrase search across card names and effect text in any supported locale
- **Numeric stats & relations** — hand cost, recall cost, mountain/ocean/forest powers, zero-power checks, and `mainCost` vs `recallCost` comparisons
- **Catalog & legality facets** — faction (including neutral `NE`), set/edition, rarity, card type, subtypes, variation/product, status flags (`banned`, `errated`, `suspended`), tournament formats, and player collections

---

## Why not a SQL database?

Loading millions of unique prints and decomposed ability rows into PostgreSQL (or similar) and running `JOIN` / `WHERE` queries works functionally, but tends to be **slow and expensive** for multi-slot ability intersections and facet counts (often 1–3+ seconds on heavy queries, plus always-on managed database cost).

Instead, this project **precomputes** filter membership into compressed **[Roaring bitmaps](https://roaringbitmap.org/)** and fixed-width binary tables offline, loads the artifact into RAM at startup (~300 MB uncompressed, smaller as `full_index.tar.zst`), and answers queries in microseconds to low milliseconds from a single stateless Rust process.

| Benefit | What it means |
| --- | --- |
| **Fast** | Set algebra (`&`, `\|`, `-`) and rank/select pagination on Roaring bitmaps run in microseconds to low milliseconds. |
| **Cheap** | Zero external database; one small binary plus a static index artifact. |
| **Simple ops** | Ship as a stateless container, mount or fetch `full_index.tar.zst` from object storage / HTTP, and hot-reload atomically in memory. |
| **Shared Rust core** | `index-core` owns binary record packing, catalogs, text/keyword normalization, and bitmap I/O used by both `cli-indexer` and `uniques-http-api`. |

---

## High-level pipeline

```mermaid
flowchart LR
  CD["CardsData CSVs\n(Unique + NonUnique + Referentials)"] --> BuildU["cli-indexer build\n--source cardsdata"]
  JSON["Equinox Card JSON\n(legacy Unique source)"] --> BuildJ["cli-indexer build\n--source json"]
  BuildU --> Merge["cli-indexer merge\n(ALL_SETS/)"]
  BuildJ --> Merge
  CD --> BuildNU["cli-indexer build-nonunique\n(ALL_SETS/nonunique/)"]
  Merge --> Bundle["Hybrid index dir\nor full_index.tar.zst"]
  BuildNU --> Bundle
  Bundle --> Load["uniques-http-api\nQuerySnapshot::assemble"]
  Load --> API["REST API\n(/api/v2/search, /cards, /effects, ...)"]
```

### 1. Dual ingestion sources (`cli-indexer` + `index-core`)

`cli-indexer` builds the index from two supported data sources:

- **`CardsData` CSV referential (`build --source cardsdata` + `build-nonunique`)**: reads consolidated CSV tables directly from a [`CardsData`](https://github.com/Altered-Re-Union/CardsData) checkout (`CardFamilies.csv`, `CardFamilySubTypes.csv`, `CardSubTypes.csv`, `CardTypes.csv`, `EffectFragments.csv`, `Keywords.csv`, `Artists.csv`, `ArtistCreditMembers.csv`, `Sets.csv`, `Unique/<SET>/...`, `NonUnique/<SET>/...`). No intermediate per-card JSON files are ever materialized on disk:
  - For **uniques**, `index_core::cardsdata` constructs `CardJson` values in memory (including sharded `Unique/<SET>/<FACTION>/` layouts) and feeds the existing `CatalogBuilder` / `CompactCardFields` pipeline unchanged, then writes shared `families.json` and `artist_credits.json`.
  - For **non-uniques**, `index_core::nonunique` (`cli-indexer build-nonunique`) ingests one or many sets directly into `<out>/nonunique/` (plus root `families.json` and `artist_credits.json`).
- **Equinox per-card JSON (`build --source json`, default)**: crawls legacy `json/<SET>/<faction>/<family>/ALT_*.json` trees (see [`equinox-card-format-json.md`](../cli-indexer/docs/equinox-card-format-json.md)) to produce per-set unique indexes.

Per-set unique indexes under `build/sets_index/<SET>` are combined into a global `ALL_SETS` directory by `cli-indexer merge` (with duplicate ability collapsing via `idgd_collapse`), and optionally packed into `build/full_index.tar.zst`.

### 2. Hybrid index structure (`ALL_SETS/` + `ALL_SETS/nonunique/`)

Every queryable property is split into **membership** (Roaring bitmaps) and **compact payload** (`cards.bin` + JSON metadata catalogs):

- **Unique branch (`ALL_SETS/`)**:
  - `catalog.json`: family spans (`start_bit`, `max_unique_id`, `card_count`, `name`, `artist`, `card_sub_types`, `set`, `card_family_id`, `collector_family_number`) mapping `card_index <-> ALT_<SET>_B_<faction>_<family>_U_<uid>`.
  - `cards.bin`: fixed **36-byte** row per `card_index` (`offset = card_index * 36`) holding faction, 5 stats, and 15 `u16` LE `idGd` slots (4 main groups × T/C/O + 1 echo group × T/C/O).
  - `id_gd/*.roar` & `idgd_catalog.json`: whole-card (`<id>.roar`) and per-line (`_m1`, `_m2`, `_m3`, `_m4`, `_ec`) ability bitmaps and translations.
  - `stats/<field>/<00..15>.roar`, `factions/<FAC>.roar`, `status/{banned,errated,suspended}.roar`, optional `extra/*.roar`.
  - Shared root catalogs (CardsData builds): `families.json` and `artist_credits.json`.
- **Non-unique branch (`ALL_SETS/nonunique/`)**:
  - `catalog.json` & `prints.json`: flat `print_index -> reference` array and rich `NonUniquePrintMeta` per print.
  - `cards.bin`: fixed **9-byte** `CompactNonUniqueFields` row per `print_index` (`faction_code`, `rarity_code`, `product_code`, `is_serialized`, and 5 `u8` stats).
  - `id_gd/*.roar` & `idgd_catalog.json`: positive-`idGd` whole-print and per-line (`_m1.._mN`, `_ec`) bitmaps, `spell_only`, and `card_types`.
  - Categorical & stat bitmaps: `factions/` (incl. `NE.roar`), `rarity/`, `product/`, `set/`, `type/`, `subtype/`, `family/`, `keywords/`, `stats/`, `status/`, `cost_relations/`, `serialized.roar`, `has_no_effect.roar`, plus `effect_text.json`, `card_types.json`, optional `subtypes.json`, and optional `keywords.json`.

---

## Key architectural decisions & invariants

### 1. Separate bit spaces: family bit-spans (Uniques) vs flat `print_index` (Non-Uniques)

Unique cards use **family bit-span addressing** (`card_index = family.start_bit + (UniqueID - 1)`): millions of instances share family-level metadata in `catalog.json` and decode their `ALT_<SET>_B_<faction>_<family>_U_<uid>` reference arithmetically without storing 5.4M strings, leaving zeroed padding slots for missing `UniqueID`s (filtered out at query time via `present_cards`). Merging overlapping sets (`CORE` + `COREKS`) requires overlap-group interleaving in `merge.rs`.

Non-unique cards are distinct prints (rarities, products, promos, alt-arts), not numbered `UniqueID` instances. Addressing them by a **flat sequential `print_index`** (`0..N`) avoids artificial bit-spans and makes multi-set non-unique builds identical to single-set builds: `build-nonunique --set CORE,COREKS,ALIZE,...` simply concatenates CSV rows across sets, sorts by `(card_family_id, reference)`, and writes one `nonunique/` index directly. At query time, `/api/v2/search` evaluates each branch in its own bit space and paginates seamlessly across both (`window_across` for unsorted rank/select, bucketed/two-way merge for sorted queries).

*(Hero-only `PERMANENT` and `RESERVE` capacities are intentionally excluded from `CompactNonUniqueFields` and stat bitmaps since no range search targets them, while still carried on `NonUniquePrintMeta` in `prints.json` so `CardV2` serializes them.)*

### 2. Canonical `CardFamilyId` and shared `families.json`

While unique bit-spans retain positional `family_id` keys (`"AX_04"`) for reference decoding, **CardsData's numeric `CardFamilyId`** is the cross-rarity family key:

- `FamilyEntry.card_family_id` (in `ALL_SETS/catalog.json`) and `nonunique/family/<id>.roar` + `NonUniquePrintMeta.card_family_id` reference the same `CardFamilyId`.
- `index_core::family_catalog` writes `ALL_SETS/families.json` once from `CardFamilies.csv` + `CardFamilySubTypes.csv`, storing localized `name`, `card_type`, and `subtypes` per family.
- This powers both `GET /api/v2/family/{id}` (returning family metadata, paginated unique references, and all non-unique references) and `family=<id>` filtering on `/api/v2/search`.

### 3. `UnifiedEffectIndex` and shared `effect_text` processing

Both unique and non-unique prints decompose abilities into shared positive `idGd` Trigger / Condition / Output fragments:

- **`index_core::effect_text`** provides one canonical implementation for `[KEYWORD]` token extraction and normalization (handling multi-word/numbered tokens like `[AFTER YOU]`, `[TOUGH 1]`, `$[TAG]`), localized keyword display expansion (via `keywords.json`), `"[]"` empty-sentinel stripping, and parenthetical rules-reminder detection/stripping.
- **`UnifiedEffectIndex`** (`uniques-http-api/src/index/unified_effects.rs`) binds unique `idgd_catalog` and non-unique `NonUniqueQueryIndex` abilities once at load time: it resolves collapsed alias `idGd`s onto canonical IDs, pre-canonicalizes non-unique per-line bitmaps (`nu_per_line`), pre-serializes `/api/v2/effects` JSON payloads for `unified` and `nonunique` (while `UniquesIndex::effects_body()` owns the pre-serialized `unique` payload, exposing `spellOnly` and `cardTypes`), validates `effect[N][t|c|o]` / `support[t|c|o]` types, and computes co-occurring reachable `idGd`s across both branches for `/api/v2/effects/filtered`.

### 4. Dual-branch formats (`frontier` unique-only include vs exclude) & collections

`FormatIndex` (`uniques-http-api/src/formats/`) and `CollectionStore` (`uniques-http-api/src/collections/`) each hold **paired `{ unique, nonunique }` Roaring bitmaps**:

- **Exclude formats** (`negated: true`, `excluded_sets` / `excluded_refs`): subtract matching bits from **both** unique and non-unique branches (`*bitmap -= excluded`).
- **Include formats** (`negated: false`, `included_refs`, optional `allow_all_nonuniques`): intersect allowed bits (`*bitmap &= allowed`). Explicit `allow_all_nonuniques: true` leaves non-unique prints unfiltered (and includes that format in non-unique `legalFormats`); `false` strictly filters non-uniques to `included_refs`; when omitted (v1 default), falls back to the legacy heuristic `!negated && nonunique_bitmap.is_empty() && !unique_bitmap.is_empty()` (e.g. `frontier`), checked via `FormatLoadStatus::is_unique_only_include()`.
- **Named collections** (`POST /api/v2/collection/{id}`): `index_core::refs_bitmap::build_bitmaps_from_mixed_ref_strs` resolves mixed unique and non-unique reference lists into `CollectionBitmaps { unique, nonunique }` cached in memory (`mini_moka`), intersecting both branches on `/api/v2/search` and `.unique` on `/api/v2/cards`.

### 5. Single-seam atomic assembly via `QuerySnapshot`

All runtime state in `uniques-http-api` sits behind an `Arc<QuerySnapshot>` inside `AppState` (`RwLock<Arc<QuerySnapshot>>`):

- **`QuerySnapshot::assemble`** (`uniques-http-api/src/index/snapshot.rs`) is the single seam executed on both initial startup and background index hot-reload. It takes a raw `LoadedIndexBundle` and binds `artist_credits`, `families` onto `NonUniqueQueryIndex`, `keywords_i18n` onto `UniquesIndex` (`bind_effect_text_keywords`), `FormatIndex`, `UnifiedEffectIndex`, `subtype_names`, and `CollectionStore` before publishing—making partially-bound snapshots unrepresentable.
- **Race-free hot-reload**: `AppState::commit_assembled_if_newer` swaps the active `Arc<QuerySnapshot>` only when effective `built_at_secs` (`max(unique, nonunique)`) strictly advances, and `AppState::swap_formats_if_same_index` verifies `Arc::ptr_eq` on both `index` and `nonunique` so a concurrent `[formats]` hot-reload never overwrites a freshly reloaded index snapshot.

---

## HTTP server module layout (`uniques-http-api`)

`uniques-http-api` follows the **Rust 2018+ module convention without `mod.rs`**: every module with children lives in `<name>.rs` alongside a `<name>/` directory.

```mermaid
flowchart TB
  main["main.rs"]
  config["config.rs + env.rs"]
  http["http/ (Axum routes & state)"]
  index["index/ (loader, snapshot, unified_effects, query, reload)"]
  formats["formats/ (FormatIndex & hot-reload)"]
  collections["collections/ (CollectionStore)"]
  core["index-core"]

  main --> config
  main --> index
  main --> formats
  main --> http
  http --> index
  http --> formats
  http --> collections
  index --> formats
  index --> collections
  index --> core
  formats --> core
  collections --> core
```

### Source tree (`uniques-http-api/src`)

```text
src/
  lib.rs                    Crate root: public re-exports
  main.rs                   Binary entrypoint (config, load, hot-reload tasks, TcpListener)
  config.rs                 Layered TOML + `__` env + legacy env settings & validation
  env.rs                    Optional `.env` / `.env.local` loading

  index.rs                  Index domain root
  index/
    loader.rs               Bundle loading, derived bitmaps (sets, subtypes, cost relations, collector numbers, artist credits)
    loader/
      storage.rs            IndexStorage trait (`read_bytes`, `has_file`)
      disk.rs               Local directory storage
      archive.rs            In-memory `.tar.zst` archive reader (`TarZstIndexStorage`)
      object_store.rs       Cloud object store client (`version.json` + `full_index.tar.zst`)
      http.rs               Plain HTTP `.tar.zst` archive fetcher (`HttpIndexClient`)
      nonunique.rs          `NonUniqueQueryIndex` loader, collector lookup, sort indexes
    uniques_index.rs        `UniquesIndex` in-memory representation, ref/collector resolution, free-text/effect-text bitmaps
    snapshot.rs             `QuerySnapshot::assemble`, card hydration (`hydrate_unique` / `hydrate_nonunique`), `card_by_reference`, `family_page`
    unified_effects.rs      `UnifiedEffectIndex`: canonical idGd validation, non-unique per-line matching, `/effects/filtered` reachability
    text_search.rs          Unicode normalization, tokenization, quoted phrases, `{SYMBOL}` tokens (`SearchQuery`)
    query.rs                Query submodule root
    query/
      cards.rs              Unique bitmap intersection, `CardV2` assembly/enrichment, `withFamilies`, sorted/rank-select paging
      search.rs             Dual-branch `search_bitmaps` (`SearchRequest`, branch exclusion rules, keyword/variation/status filters)
      error.rs              `QueryError`
    reload.rs               Background index hot-reload task (`disk` & `object_store`)
    reload/
      disk.rs  remote.rs  source.rs  tick.rs

  formats.rs                Tournament format filters root
  formats/
    schema.rs               `manifest.json` & include/exclude format JSON schemas
    source.rs               `Disk` and `Http` format manifest sources
    build.rs                `BuiltFormatBitmaps` across unique + non-unique catalogs
    loader.rs               Parallel format loading & `FormatIndex` legality/filter helpers
    reload.rs               Periodic manifest version polling & `swap_formats_if_same_index`

  collections.rs            Ad-hoc named player collections root
  collections/
    parse.rs                Collection ID validation & newline/comment ref list parser
    build.rs                Mixed unique + non-unique bitmap construction
    store.rs                Weighted `mini_moka` in-memory cache (`CollectionStore`, `CollectionBitmaps`)

  http.rs                   Axum router composition + permissive CORS
  http/
    state.rs                `ServerState` & `AppState` (`RwLock<Arc<QuerySnapshot>>`)
    admin.rs                Operational router (`GET /healthz`)
    admin/handlers.rs
    api.rs                  Merges v2 API routers
    api/
      error.rs              `ApiResult<T>` & JSON error helpers (`bad_request`, `not_found`, `collection_not_loaded`, `map_query_error`, `internal_server_error`)
      cards.rs              `GET` & `POST /api/v2/cards`, `GET /api/v2/card/{reference}`
      cards/
        handlers.rs  models.rs  parse.rs  test_support.rs
      search.rs             `GET` & `POST /api/v2/search`, `GET` & `POST /api/v2/search/facets`
      effects.rs            `GET /api/v2/effects`, `GET /api/v2/effects/filtered`
      effects/
        handlers.rs  models.rs  list.rs  filtered.rs
      artists.rs            `GET /api/v2/artists`
      family.rs             `GET /api/v2/family/{id}`
      collections.rs        `POST /api/v2/collection/{collection_id}`
      collections/handlers.rs
```

### Layer responsibilities

- **`config` / `env`**: Deserializes `config/default.toml` + `config/{APP_ENV}.toml` + `__`-separated environment variables + legacy env overrides into validated `Settings`.
- **`index` / `formats` / `collections` (domain layer)**: Owns all in-memory data structures, Roaring bitmap intersections, text search normalization, format legality rules, and `CardV2` hydration—independent of Axum extractors and HTTP status codes.
- **`http` (transport layer)**: Thin Axum handlers that parse query strings or `application/x-www-form-urlencoded` / plain-text bodies, read a consistent `Arc<QuerySnapshot>` via `server.app.snapshot()`, invoke domain query functions, and serialize JSON responses.

---

## Related documentation

| Topic | Document |
| --- | --- |
| CLI commands, flags & server config | [cli-reference.md](cli-reference.md) |
| On-disk byte layouts & JSON schemas | [ALL_SETS-index-format.md](ALL_SETS-index-format.md) |
| Legacy Equinox card JSON input format | [equinox-card-format-json.md](../cli-indexer/docs/equinox-card-format-json.md) |
| HTTP REST API endpoints & parameters | [api-spec.md](api-spec.md) |
| `alteredcore-website` migration roadmap | [card-api-website-migration-plan.md](card-api-website-migration-plan.md) |
