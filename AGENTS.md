# AGENTS.md

## Workspace & Rust conventions

Root [`Cargo.toml`](Cargo.toml) workspace (`target/` at repo root): `index-core` (shared ingestion, compact binary records, Roaring bitmaps, catalogs), `cli-indexer` (offline build/merge/query CLI), `uniques-http-api` (in-memory Axum REST server).

Rust modules use the 2018+ layout (`foo.rs` + `foo/`); never create `mod.rs` files.

## Index artifacts (`build/`) & HTTP config

`build/` is gitignored; inspect files inside it by passing explicit paths to file-read or directory-listing tools (glob and ripgrep skip gitignored paths).

- **`build/full_index.tar.zst`**: compressed merged index loaded by default via [`uniques-http-api/config/default.toml`](uniques-http-api/config/default.toml) (`index.source = "disk"`, `index.path = "./build/full_index.tar.zst"`). Local dev overrides live in gitignored `uniques-http-api/config/local.toml` (copied from [`local.toml.example`](uniques-http-api/config/local.toml.example), port `8234`).
- **`build/full_index/ALL_SETS`**: unpacked merged hybrid index (`manifest.json` -> `"kind": "merge"`), combining unique bit-space artifacts at the root with the co-located `ALL_SETS/nonunique/` sub-index, `families.json`, and `artist_credits.json` built from `CardsData` CSVs.
- **`build/sets_index/<SET>`**: per-set unique indexes (`CORE`, `COREKS`, `ALIZE`, `BISE`, `CYCLONE`, `DUSTER`, `EOLE`, …) produced by `cli-indexer build` and merged into `ALL_SETS` by `cli-indexer merge`.

## `total_bit_span` / `card_count` gotcha

In unique `manifest.json` and `catalog.json`, `total_bit_span` (~5,455,928) counts **unique-card bit slots** (`1..=max_unique_id` per family, including zero-byte padding in `cards.bin` for missing `UniqueID`s), whereas distinct unique families (~527) and canonical `idGd` ability fragments (~712 after deduplication) are small. Always intersect unique query results with `present_cards` when excluding padding slots. Non-unique prints (`ALL_SETS/nonunique/`) use a separate, dense, zero-based `print_index` bit space with no padding.

## Documentation pointers

- **Architecture & module seams** ([`docs/architecture.md`](docs/architecture.md)) — read when modifying ingestion pipelines, unique vs `nonunique/` bit spaces, `QuerySnapshot::assemble`, `UnifiedEffectIndex`, `FormatIndex` polarity (`frontier` unique-only include vs exclude), or `uniques-http-api` module boundaries.
- **On-disk index format** ([`docs/ALL_SETS-index-format.md`](docs/ALL_SETS-index-format.md)) — read when changing `catalog.json`, `families.json`, `artist_credits.json`, 32-byte or 9-byte `cards.bin`, `idgd_catalog.json`, `status/*.roar`, or `ALL_SETS/nonunique/` files and `_index.json` directories.
- **CLI & server configuration** ([`docs/cli-reference.md`](docs/cli-reference.md)) — read when adding or invoking `cli-indexer` subcommands (`build --source json|cardsdata`, `build-nonunique`, `merge`, `query`, `bench-query`) or changing `uniques-http-api` TOML / `__` env settings.
- **HTTP API contract** ([`docs/api-spec.md`](docs/api-spec.md)) — read when changing routes, filter/sort/pagination parameters, or `CardV2` payloads (`/api/v2/search`, `/api/v2/cards`, `/api/v2/card/{ref}`, `/api/v2/effects`, `/api/v2/family/{id}`, `/api/v2/collection/{id}`).
