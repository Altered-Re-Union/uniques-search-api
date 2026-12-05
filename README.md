# rust-cards-api

Fast in-memory search over **Altered TCG** cards across **all rarities** (`COMMON`, `RARE`, `EXALTED`, `UNIQUE`) and **all card types** (`CHARACTER`, `SPELL`, `LANDMARK_PERMANENT`, `EXPEDITION_PERMANENT`, `HERO`, `TOKEN`, …): filter by structured abilities (`idGd`), full-text name and effect search, mana/recall costs, powers, faction, subtypes, keywords, formats, and player collections.

## How it works

This repo builds a compact hybrid binary index (~300 MB on disk, or a single `.tar.zst` archive) from [`CardsData`](https://github.com/Altered-Re-Union/CardsData) CSVs or Equinox card JSON, loads it into RAM at startup, and serves queries in milliseconds from a small Rust HTTP API—no external database required. See **[Architecture overview](docs/architecture.md)** for motivation, Roaring bitmap algebra, `cards.bin`, and internal module design.

## Demo

Access the demo UI at https://taum.github.io/rust-cards-api/

## Crates

| Directory | Description |
| --- | --- |
| [index-core/](index-core/) | Shared index library (CSV & JSON ingestion, build, merge, compact records, Roaring bitmaps, catalogs) |
| [cli-indexer/](cli-indexer/) | CLI to build, merge, audit, benchmark, and inspect unique and non-unique indexes |
| [uniques-http-api/](uniques-http-api/) | Axum HTTP server that loads the index into memory and exposes the REST API |
| [demo-ui/](demo-ui/) | Optional React/Vite browser demo UI |

## Documentation

- [Architecture overview](docs/architecture.md)
- [ALL_SETS index format](docs/ALL_SETS-index-format.md)
- [CLI reference](docs/cli-reference.md)
- [HTTP API spec](docs/api-spec.md)

## Getting started

1. **Install Rust**

   Follow instructions at https://rust-lang.org/tools/install/

2. **Install [just](https://github.com/casey/just)** (task runner; optional but recommended)

   ```bash
   cargo install just
   ```

   On Windows you can also use `winget install Casey.Just`.

3. **Prepare local configuration and a pre-built index**

   Download the pre-built index archive from:
   https://storage.googleapis.com/taum-reunion-public/index/full_index.tar.zst

   Save it to `build/full_index.tar.zst` at the repository root (`build/` is gitignored).

   Copy the local API configuration template (gitignored):

   ```bash
   cp uniques-http-api/config/local.toml.example uniques-http-api/config/local.toml
   # Optional — only needed for `just publish-index` / `just docker-push`:
   cp .env.local.template .env.local
   ```

   > Note: `local.toml.example` enables `[formats]` pointing at the checked-in `./formats` directory (`frontier`, `living-legend`). Comment out the `[formats]` section in `uniques-http-api/config/local.toml` if you want to disable format filters locally.

4. **Run from the repository root**

   Common tasks via `just`:

   ```bash
   just              # list available commands
   just api          # build and run uniques-http-api (release)
   just demo-ui      # run the Vite demo UI dev server
   ```

   Equivalent Cargo commands:

   ```bash
   cargo run -p uniques-http-api --release
   cargo run -p cli-indexer -- --help
   ```

   Health check (default local port in [`local.toml.example`](uniques-http-api/config/local.toml.example) is `8234`):

   ```bash
   curl http://127.0.0.1:8234/healthz
   ```

   See [CLI reference](docs/cli-reference.md) for `cli-indexer` build, merge, and query commands.

## Configuring `uniques-http-api`

`uniques-http-api` layers configuration in order (later wins):

1. [`uniques-http-api/config/default.toml`](uniques-http-api/config/default.toml) (checked-in defaults: `server.port = 8080`, `index.source = "disk"`, `index.path = "./build/full_index.tar.zst"`).
2. `uniques-http-api/config/{APP_ENV}.toml` (optional; `APP_ENV` defaults to `local`, `CONFIG_DIR` overrides the config folder). Copy [`local.toml.example`](uniques-http-api/config/local.toml.example) to `local.toml` for local overrides.
3. Environment variables using `__` as nesting separator (after loading optional `uniques-http-api/.env` and `uniques-http-api/.env.local`), e.g.:
   - `SERVER__PORT=8234`
   - `INDEX__SOURCE=disk` / `INDEX__PATH=./build/full_index/ALL_SETS`
   - `INDEX__SOURCE=http` / `INDEX__HTTP__URL=https://.../full_index.tar.zst`
   - `INDEX__SOURCE=object_store` / `INDEX__OBJECT_STORE__URL=gs://bucket/index`
   - `ARTISTS__CARDSDATA_CSV_DIR=../CardsData/data/csv`
4. Legacy flat env overrides (`PORT`, `INDEX_PATH`, `INDEX_RELOAD_INTERVAL_SECS`, `FORMATS_PATH`), still accepted for backward compatibility.

Supported `[index]` sources:

| `index.source` | Required setting | Hot-reload (`[index.reload]`) | Notes |
| --- | --- | --- | --- |
| `"disk"` / `"archive"` | `index.path` | Supported | Accepts either a `.tar.zst` archive or an unpacked index directory (`ALL_SETS`); when reading a `.tar.zst` file, optional sibling `nonunique/`, `families.json`, and `artist_credits.json` in the parent folder are also picked up if absent from the archive. |
| `"object_store"` | `index.object_store.url` | Supported | Reads `<prefix>/version.json` + `<prefix>/full_index.tar.zst` via `object_store` with ETag and optional SHA-256 verification. Default builds enable the `"gcp"` feature (**GCS `gs://...`** only); authenticated `s3://...` requires adding `"aws"` in `uniques-http-api/Cargo.toml` (use `"http"` for public HTTPS archive URLs). |
| `"http"` | `index.http.url` | Not supported | Plain unauthenticated HTTP `GET` of a `.tar.zst` archive (no cloud SDK or credentials). |

See [CLI reference — `uniques-http-api`](docs/cli-reference.md#uniques-http-api) for the full configuration reference (including `[formats]`, `[collections]`, `[cards]`, and `[artists]`).

## Deployment

The root [`Dockerfile`](Dockerfile) builds a multi-stage production container image (`APP_ENV=production`, `CONFIG_DIR=/app/config`, `PORT=8080`).

Unlike earlier setups, the image **does not embed the card index** at build time: it copies `uniques-http-api/config/default.toml` and `./deployment/production.toml` (create an empty `deployment/production.toml` if you rely solely on defaults and `INDEX__*` runtime environment variables) and loads the index from the configured `[index]` source (`object_store`, `http`, or a mounted `disk`/`archive` volume) at startup.
