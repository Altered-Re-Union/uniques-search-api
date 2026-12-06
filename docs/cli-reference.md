# CLI & server configuration reference

This page documents every command-line interface and runtime configuration surface exposed by this repository.

| Binary | How to run (from repo root) | Interface |
| --- | --- | --- |
| **`cli-indexer`** | `cargo run -p cli-indexer -- …` | Subcommands + flags (`clap`) |
| **`uniques-http-api`** | `cargo run -p uniques-http-api` | Layered TOML config (`config/*.toml`) + `__` env overrides (no CLI flags) |

The repository root [`Cargo.toml`](../Cargo.toml) is a Cargo workspace; all crates share one `Cargo.lock` and build into `target/` at the root.

For architectural context, see [Architecture overview](architecture.md).

---

## `cli-indexer`

Binary crate in [`cli-indexer/`](../cli-indexer/). Builds, merges, inspects, audits, and benchmarks Unique and non-Unique card indexes from [`CardsData`](https://github.com/Altered-Re-Union/CardsData) CSVs or legacy Equinox per-card JSON.

```bash
cargo run -p cli-indexer -- --help
cargo run -p cli-indexer -- <SUBCOMMAND> --help
```

Global options: `-h`, `--help` only.

### Typical workflows

#### CardsData CSV workflow (Unique + non-Unique hybrid index)

```bash
# 1. Build per-set Unique indexes from CardsData CSVs
cargo run -p cli-indexer --release -- build --source cardsdata --root ../CardsData --set COREKS --out ./build/sets_index
cargo run -p cli-indexer --release -- build --source cardsdata --root ../CardsData --set CORE   --out ./build/sets_index
cargo run -p cli-indexer --release -- build --source cardsdata --root ../CardsData --set ALIZE  --out ./build/sets_index

# 2. Merge per-set Unique indexes into ALL_SETS
cargo run -p cli-indexer --release -- merge \
  --index-dir ./build/sets_index \
  --sets COREKS,CORE,ALIZE \
  --out ./build/full_index/ALL_SETS

# 3. Build the co-located non-Unique sub-index (ALL_SETS/nonunique/ + families.json + artist_credits.json)
cargo run -p cli-indexer --release -- build-nonunique \
  --root ../CardsData \
  --set CORE,COREKS,ALIZE \
  --out ./build/full_index/ALL_SETS

# 4. Inspect matches
cargo run -p cli-indexer --release -- query \
  --index-dir ./build/full_index \
  --set ALL_SETS \
  --id-gd 24,191 \
  --list 10
```

#### Legacy Equinox JSON workflow (Unique only)

```bash
cargo run -p cli-indexer --release -- build \
  --source json \
  --root /path/to/equinox-cards/cards-unique-COREKS \
  --set COREKS \
  --out ./build/sets_index
```

---

### `build`

Build a per-set **Unique** index under `<out>/<SET>/` from either Equinox JSON or a `CardsData` CSV checkout.

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--root <PATH>` | yes | — | Dataset root: contains `json/<SET>/...` when `--source json`, or `data/csv/...` (`CardsData` checkout, flat `Unique/<SET>/` or sharded `Unique/<SET>/<FACTION>/`) when `--source cardsdata` |
| `--set <CODE>` | yes | — | Set code (e.g. `COREKS`, `CORE`, `ALIZE`, `BISE`, `CYCLONE`, `DUSTER`, `EOLE`) |
| `--out <PATH>` | yes | — | Parent output directory; writes `<out>/<SET>/...` |
| `--source <json\|cardsdata>` | no | `json` | Input format: `json` (Equinox per-card JSON) or `cardsdata` (`CardsData` CSVs; also writes `<out>/<SET>/families.json` and `artist_credits.json`) |
| `--limit <N>` | no | — | Stop after indexing **N** prints/files (testing / partial builds) |
| `--profile` | no | `false` | Print phase timings (read, parse, process, write) for `--source json` (no effect with `--source cardsdata`; also enabled via `CLI_INDEXER_PROFILE=1` or `true`) |
| `--merge-duplicated-abilities <true\|false>` | no | `true` | Collapse `idGd` entries that share the same element type and whitespace-normalized `en_US` effect text |

On success, prints a summary line with output path, processed count, family count, `idGd` bitmap count, and `total_bit_span`.

---

### `build-nonunique`

Build a **non-Unique** index (`nonunique/` directory + root `families.json` and `artist_credits.json`) directly from a `CardsData` CSV checkout (`data/csv/NonUnique/<SET>/...` + shared referentials).

| Option | Required | Description |
| --- | --- | --- |
| `--root <PATH>` | yes | `CardsData` checkout root containing `data/csv/NonUnique/<SET>/...` |
| `--set <CODES>` | yes | Single set code (`--set CORE`) or comma-separated list (`--set CORE,COREKS,ALIZE,...`) combined into a single flat `print_index` space |
| `--out <PATH>` | yes | Output directory: for a **single** `--set`, writes `<out>/<SET>/nonunique/...` (plus `<out>/<SET>/{families,artist_credits}.json`); for **multiple** sets, writes directly to `<out>/nonunique/...` (plus `<out>/{families,artist_credits}.json`), using `out`'s folder name (e.g. `ALL_SETS`) as the combined set name |

**Examples**

```bash
# Single set -> ./build/sets_index/CORE/nonunique/
cargo run -p cli-indexer -- build-nonunique \
  --root ../CardsData \
  --set CORE \
  --out ./build/sets_index

# Multi-set co-located directly inside ./build/full_index/ALL_SETS/nonunique/
cargo run -p cli-indexer --release -- build-nonunique \
  --root ../CardsData \
  --set CORE,COREKS,ALIZE,BISE,CYCLONE,DUSTER,EOLE \
  --out ./build/full_index/ALL_SETS
```

On success, prints `built <path>: <N> non-unique prints`.

---

### `merge`

Merge two or more **existing** per-set Unique indexes into one global index. Output files are written **directly** under `--out` (not `<out>/<SET>/`), preserving `families.json` and `artist_credits.json` when present on source sets.

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--index-dir <PATH>` | yes | — | Directory containing `<SET>/catalog.json` for each source set |
| `--sets <LIST>` | yes | — | Comma-separated set codes in **precedence order** (used for overlap grouping and tie-breaking) |
| `--out <PATH>` | yes | — | Output folder for the merged index (e.g. `./build/full_index/ALL_SETS`) |
| `--merge-duplicated-abilities <true\|false>` | no | `true` | Collapse `idGd` entries sharing the same element type and whitespace-normalized `en_US` effect text |

See [ALL_SETS index format](ALL_SETS-index-format.md) for merge ordering and on-disk layout.

---

### `decode`

Map a global Unique **`card_index`** (bit position) back to a card reference using `catalog.json`.

| Option | Required | Description |
| --- | --- | --- |
| `--catalog <PATH>` | yes | Path to `catalog.json` (per-set or merged) |
| `--bit <N>` | yes | `card_index` to decode (`u32`) |

---

### `query`

Query an existing Unique index directory. Pass **either** `--id-gd` **or** `--refid` (mutually exclusive).

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--index-dir <PATH>` | yes | — | Parent of set folders (e.g. `./build/sets_index` or `./build/full_index`) |
| `--set <NAME>` | yes | — | Set or merged folder name (e.g. `COREKS`, `ALL_SETS`) |
| `--id-gd <IDS>` | one of | — | Comma-separated `idGd` values (e.g. `24,191,76`) |
| `--refid <REF>` | one of | — | Single unique card reference (e.g. `ALT_COREKS_B_AX_04_U_10`); conflicts with `--id-gd`, `--list`, `--show-effect`, `--whole-card` |
| `--list <N>` | no | — | Decode and print up to **N** matches (`--id-gd` mode only) |
| `--show-effect` | no | `false` | Print translated effect text instead of a stats table |
| `--locale <LOCALE>` | no | `en_US` | Locale for effect text (`en_US`, `fr_FR`, `de_DE`, `es_ES`, `it_IT`) |
| `--whole-card` | no | `false` | Use whole-card bitmaps (`id_gd/<id>.roar`) instead of per-line (`_m1`, `_m2`, `_m3`, `_ec`) |

---

### `dedup-abilities`

Collapse `idGd` entries with identical whitespace-normalized `en_US` effect text in place on an existing Unique index directory (rewrites `idgd_catalog.json`, `id_gd/`, `cards.bin`, and `manifest.json` `id_gd_count`).

| Option | Required | Description |
| --- | --- | --- |
| `--index-dir <PATH>` | yes | Index root containing `manifest.json`, `idgd_catalog.json`, `id_gd/`, and `cards.bin` |

---

### `add-extra-filter`

Register a custom card-list Roaring filter (`extra/<filter-id>.roar` + `extra_catalog.json`) on an existing Unique index from a newline-separated refs file.

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--index-dir <PATH>` | yes | — | Index root with `catalog.json` and `manifest.json` |
| `--filter-id <ID>` | yes | — | Stable filter slug; writes `extra/<filter-id>.roar` |
| `--refs-file <PATH>` | yes | — | One card reference per line; blank lines and `#` comments ignored |
| `--type <format\|property>` | no | — | Optional filter category stored in `extra_catalog.json` |
| `--negated` | no | `false` | Store refs as an exception list (`negated: true`, applied with AND NOT) |
| `--replace` | no | `false` | Overwrite an existing filter with the same `--filter-id` |

---

### `audit-missing`

Report cards allocated in a Unique catalog bit span (`max_unique_id != card_count`) whose `cards.bin` slot is empty/zeroed.

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--index-dir <PATH>` | yes | — | Parent of set folders |
| `--set <NAME>` | yes | — | Set folder to audit |
| `--json` | no | `false` | Emit JSON keyed by `ALT_<SET>_B_<family_id>` with missing reference arrays |

---

### `bench-query`

Benchmark random `idGd` queries against a Unique index with bitmaps and `cards.bin` preloaded into RAM.

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--index-dir <PATH>` | yes | — | Parent of set folders |
| `--set <NAME>` | yes | — | Set or merged folder name |
| `--queries <N>` | no | `5000` | Number of **timed** queries |
| `--warmup <N>` | no | `5` | Warmup iterations (executed, not recorded) |
| `--multi-ids <MIN-MAX>` | no | — | Multi-id mode: sample **K** viable co-occurring ids (`MIN <= K <= MAX`), e.g. `6-12` |
| `--seed <U64>` | no | deterministic default | RNG seed |
| `--json-out <PATH>` | no | — | Write machine-readable benchmark JSON |
| `--print-samples <N>` | no | — | Print first **N** sampled queries |
| `--whole-card` | no | `false` | Use whole-card bitmaps instead of per-line |
| `--roaring-only` | no | `false` | Skip `cards.bin` decode (`first_50` / `offset_10000_50`); still times intersect, count, and window ops |
| `--json-samples` | no | `false` | Include per-query cardinality and timing samples in JSON output |

---

## `uniques-http-api`

HTTP server crate in [`uniques-http-api/`](../uniques-http-api/). It accepts **no CLI flags**; all configuration comes from layered TOML files and environment variables (`uniques-http-api/src/config.rs`).

```bash
cargo run -p uniques-http-api --release
```

### Configuration precedence (lowest to highest)

1. **`<CONFIG_DIR>/default.toml`** — base defaults ([`uniques-http-api/config/default.toml`](../uniques-http-api/config/default.toml); `CONFIG_DIR` defaults to `uniques-http-api/config`).
2. **`<CONFIG_DIR>/{APP_ENV}.toml`** — optional environment overlay (`APP_ENV` defaults to `local`; copy [`local.toml.example`](../uniques-http-api/config/local.toml.example) to `local.toml` for local dev).
3. **Environment variables separated by `__`** — after loading optional `uniques-http-api/.env` and `uniques-http-api/.env.local` (`.env.local` overrides `.env`). Any nested TOML key maps to uppercase segments joined with `__` (e.g. `SERVER__PORT=8234`, `INDEX__SOURCE=http`, `INDEX__HTTP__URL=https://...`, `ARTISTS__CARDSDATA_CSV_DIR=../CardsData/data/csv`).
4. **Deprecated flat legacy environment variables** — still applied last for backward compatibility:
   - `PORT` -> `server.port`
   - `INDEX_PATH` -> `index.path` *(prints deprecation note)*
   - `INDEX_RELOAD_INTERVAL_SECS` -> `index.reload.interval_secs` *(requires `INDEX__RELOAD__ENABLED=true` / `index.reload.enabled = true`, otherwise startup validation fails)*
   - `FORMATS_PATH` -> `formats.source = { type = "disk", path = ... }` *(prints deprecation note)*

### Configuration keys (`Settings`)

| TOML key | Env override (`__`) | Default (`default.toml`) | Description |
| --- | --- | --- | --- |
| `server.port` | `SERVER__PORT` | `8080` (`8234` in `local.toml.example`) | TCP port bound on `0.0.0.0` |
| `http.cors_allowed_origins` | `HTTP__CORS_ALLOWED_ORIGINS` | `[]` | Allowed CORS `Origin` values (`scheme://host[:port]`, no trailing slash or `*`). Accepts a TOML array or comma-separated string env var. Empty = permissive (`*`). |
| `index.source` | `INDEX__SOURCE` | `"disk"` | One of `"disk"`, `"archive"`, `"object_store"`, `"http"` |
| `index.path` | `INDEX__PATH` | `"./build/full_index.tar.zst"` | Local `.tar.zst` archive or unpacked index directory (required for `disk` / `archive`) |
| `index.object_store.url` | `INDEX__OBJECT_STORE__URL` | `""` | Cloud store prefix URL (`gs://...`) holding `version.json` + `full_index.tar.zst` (required for `object_store`; default builds compile only `object_store`'s `"gcp"` feature — authenticated `s3://...` requires enabling `"aws"` in `uniques-http-api/Cargo.toml`, or use `index.source = "http"` for public HTTPS archives) |
| `index.http.url` | `INDEX__HTTP__URL` | `""` | Direct unauthenticated URL to a `full_index.tar.zst` archive (required for `http`) |
| `index.reload.enabled` | `INDEX__RELOAD__ENABLED` | `false` | Enable background index hot-reload (`disk`, `archive`, `object_store`; rejected for `http`) |
| `index.reload.interval_secs` | `INDEX__RELOAD__INTERVAL_SECS` | unset | Poll interval in seconds (required when `index.reload.enabled = true`, forbidden when `false`) |
| `cards.max_post_payload_bytes` | `CARDS__MAX_POST_PAYLOAD_BYTES` | `0` | Max body size for `POST /api/v2/cards`, `/api/v2/search`, `/api/v2/search/facets` (`0` = Axum's 2 MiB default) |
| `collections.max_memory_bytes` | `COLLECTIONS__MAX_MEMORY_BYTES` | `32000000` | Max RAM budget (`> 0`) for the `POST /api/v2/collection/{id}` `mini_moka` cache |
| `collections.time_to_live_secs` | `COLLECTIONS__TIME_TO_LIVE_SECS` | `0` | Evict collections N seconds after creation (`0` = no TTL) |
| `collections.time_to_idle_secs` | `COLLECTIONS__TIME_TO_IDLE_SECS` | `0` | Evict collections N seconds after last read (`0` = no idle timeout) |
| `collections.max_post_payload_bytes` | `COLLECTIONS__MAX_POST_PAYLOAD_BYTES` | `0` | Max body size for `POST /api/v2/collection/{id}` (`0` = 2 MiB default) |
| `artists.cardsdata_csv_dir` | `ARTISTS__CARDSDATA_CSV_DIR` | unset | Optional `CardsData/data/csv` path to build artist credit mappings at load time (overrides `artist_credits.json`) |
| `formats.reload_interval_secs` | `FORMATS__RELOAD_INTERVAL_SECS` | `0` | Poll interval in seconds for `[formats]` manifest hot-reload (`0` or omitted = disabled) |
| `formats.source.type` | `FORMATS__SOURCE__TYPE` | *(disabled)* | `"disk"` or `"http"` |
| `formats.source.path` | `FORMATS__SOURCE__PATH` | unset | Local directory holding `manifest.json` and format JSON files (required when `formats.source.type = "disk"`) |
| `formats.source.manifest_url` | `FORMATS__SOURCE__MANIFEST_URL` | unset | HTTPS URL to `manifest.json`; sibling format files resolve relative to it (required when `formats.source.type = "http"`) |

### Docker / Cloud Run

The repository-root [`Dockerfile`](../Dockerfile) builds a multi-stage `debian:bookworm-slim` runtime image with:

- `APP_ENV=production`
- `CONFIG_DIR=/app/config`
- `PORT=8080`
- `/app/config/default.toml` (from `uniques-http-api/config/default.toml`) + `/app/config/production.toml` (from `./deployment/production.toml`)

The production image **does not embed the card index** at build time. Supply the index source (`index.source = "object_store"` / `"http"`, or a mounted `"disk"` / `"archive"` path) in `deployment/production.toml` or via `INDEX__*` environment variables on Cloud Run / container startup.

For HTTP endpoint contracts, see [HTTP API spec](api-spec.md).

---

## `demo-ui`

The React demo is a standalone npm/Vite project in [`demo-ui/`](../demo-ui/) with no Rust CLI. Configure `VITE_API_BASE_URL` / `VITE_BASE_PATH` via Vite environment variables (see [`demo-ui/README.md`](../demo-ui/README.md)).
