# `ALL_SETS` index format specification

This document specifies the on-disk format written by `cli-indexer` for a **merged “all sets” hybrid index** (commonly named `ALL_SETS`), so an external project can load and query both Unique and non-Unique card data without depending on this repository.

The hybrid index is produced from [`CardsData`](https://github.com/Altered-Re-Union/CardsData) CSVs (or legacy Equinox Unique JSON):

```bash
# Unique sets (from CardsData CSVs; or omit `--source cardsdata` for Equinox JSON)
cli-indexer build --source cardsdata --root ../CardsData --set COREKS --out ./build/sets_index
cli-indexer build --source cardsdata --root ../CardsData --set CORE   --out ./build/sets_index
...
cli-indexer merge --index-dir ./build/sets_index --sets COREKS,CORE,... --out ./build/full_index/ALL_SETS

# Non-unique sets (co-located under ALL_SETS/nonunique/ + shared families.json & artist_credits.json)
cli-indexer build-nonunique --root ../CardsData --set CORE,COREKS,ALIZE,... --out ./build/full_index/ALL_SETS
```

The **merged set name** is the final path component of `--out` (e.g. `ALL_SETS`). Unique artifacts and shared catalogs sit directly under `ALL_SETS/`; non-unique artifacts sit under `ALL_SETS/nonunique/`. When packaged as `full_index.tar.zst`, archive entries use paths relative to `ALL_SETS/`.

---

## Core concepts

### Two complementary bit spaces (`card_index` vs `print_index`)

1. **Unique bit space (`ALL_SETS/`, `card_index`)**:
   - **`card_index`**: zero-based `u32` (`0 <= card_index < catalog.total_bit_span`) used in root Roaring bitmaps and 32-byte `cards.bin`.
   - Grouped by positional **family** (`family_id = "{faction}_{family_number}"`, e.g. `AX_04`), aligned on `UniqueID`:
     ```text
     card_index = family.start_bit + (UniqueID - 1)
     ```
   - Each family span has length `max_unique_id`. Missing `UniqueID`s within `1..=max_unique_id` are **padding**: no bitmap contains those bits, and their 32-byte `cards.bin` rows are **all zero bytes**.
2. **Non-unique bit space (`ALL_SETS/nonunique/`, `print_index`)**:
   - **`print_index`**: zero-based `u32` (`0 <= print_index < nonunique_catalog.references.len()`) over a flat list of non-unique prints sorted by `(card_family_id, reference)` with **no padding**.

### Unique merge ordering (why decode needs `source_set`)

The merged unique index interleaves cards to keep shared families adjacent:

- Source indexes are provided in precedence order `--sets SET_A,SET_B,...`.
- Consecutive sets form **overlap groups** whenever they share at least one `family_id` with an earlier set in the group.
- Single-set groups are appended as contiguous blocks; multi-set overlap groups are ordered by:
  ```text
  family_id (sorted by faction order, then family_number numeric)
    then source_set (in the overlap group’s set order)
      then UniqueID (1..=max_unique_id, padding preserved)
  ```
- Merged `catalog.json` stores `source_set` per `FamilyEntry` so decoding a `card_index` reconstructs the exact `ALT_<SET>_B_<faction>_<family_number>_U_<unique_id>` reference.

---

## Directory layout (merged hybrid index)

```text
ALL_SETS/
  catalog.json
  manifest.json
  cards.bin                   # 32 bytes × catalog.total_bit_span (Unique compact records)
  idgd_catalog.json
  id_gd/
    <id_gd>.roar
    <id_gd>_m1.roar
    <id_gd>_m2.roar
    <id_gd>_m3.roar
    <id_gd>_ec.roar
  stats_summary.json
  stats/
    main_cost/
      00.roar .. 15.roar
    recall_cost/
    mountain_power/
    ocean_power/
    forest_power/
  factions_summary.json
  factions/
    AX.roar BR.roar LY.roar MU.roar OR.roar YZ.roar
  status/                     # Sparse boolean flags (omitted per file when empty)
    banned.roar
    errated.roar
    suspended.roar
  extra_catalog.json          # Optional (created by `cli-indexer add-extra-filter`)
  extra/
    <filter-id>.roar
  families.json               # CardsData builds: global CardFamilyId -> {name, card_type, subtypes}
  artist_credits.json         # CardsData builds: printed credit -> searchable artist/studio names
  nonunique/                  # Built via `cli-indexer build-nonunique`
    manifest.json
    catalog.json              # { set, references: [print_index -> reference] }
    cards.bin                 # 9 bytes × card_count (`CompactNonUniqueFields`)
    prints.json               # `NonUniquePrintMeta[]` parallel to `catalog.json`
    card_types.json           # `{ card_type_ref: { locale: name } }`
    subtypes.json             # Optional/sparse `{ subtype_ref: { locale: name } }` (from CardSubTypes.csv; omitted when empty)
    effect_text.json          # `[{ locale: expanded_text }]` parallel to `catalog.json`
    keywords.json             # Optional/sparse `{ keyword_ref: { locale: display_text } }` (omitted when empty)
    idgd_catalog.json         # Optional/sparse `{ entries: NonUniqueIdGdEntry[] }` (omitted when empty)
    id_gd/
      <id_gd>.roar
      <id_gd>_m1.roar .. <id_gd>_mN.roar
      <id_gd>_ec.roar
    serialized.roar           # Sparse (omitted when empty)
    has_no_effect.roar        # Sparse (omitted when empty)
    status/
      banned.roar  errated.roar  suspended.roar
    cost_relations/
      equal.roar  main_higher.roar  recall_higher.roar
    factions/                 # Fixed code space (no `_index.json`)
      AX.roar BR.roar LY.roar MU.roar OR.roar YZ.roar NE.roar
    rarity/                   # Fixed code space (no `_index.json`)
      C.roar R.roar E.roar U.roar
    product/                  # Fixed code space (no `_index.json`)
      B.roar A.roar P.roar
    stats/                    # 00..15 buckets per field (blank stats excluded from 00.roar)
      main_cost/  recall_cost/  mountain_power/  ocean_power/  forest_power/
    set/                      # Open-ended (`_index.json` + `<SET>.roar`)
    type/                     # Open-ended (`_index.json` + `<CARD_TYPE>.roar`)
    subtype/                  # Open-ended (`_index.json` + `<SUBTYPE>.roar`)
    family/                   # Open-ended (`_index.json` + `<CARD_FAMILY_ID>.roar`)
    keywords/                 # Open-ended (`_index.json` + `<KEYWORD>.roar`)
```

All `.roar` files are **serialized Roaring bitmaps** (`roaring::RoaringBitmap::serialize_into`).

---

## `catalog.json` (Unique catalog)

### Purpose

`catalog.json` defines the global unique `card_index` space, maps `card_index <-> (family_id, UniqueID, reference)`, and stores per-family display and cross-reference metadata.

### JSON schema

```json
{
  "set": "ALL_SETS",
  "faction_order": ["AX", "BR", "LY", "MU", "OR", "YZ"],
  "families": [
    {
      "start_bit": 0,
      "faction": "AX",
      "family_number": "04",
      "family_id": "AX_04",
      "source_set": "COREKS",
      "max_unique_id": 5800,
      "card_count": 5798,
      "first_reference": "ALT_COREKS_B_AX_04_U_1",
      "name": {
        "de_DE": "Ogun",
        "en_US": "Ogun",
        "es_ES": "Ogun",
        "fr_FR": "Ogun",
        "it_IT": "Ogun"
      },
      "artist": "Edward Cheekokseang",
      "card_sub_types": [
        {
          "reference": "ENGINEER",
          "name": { "en_US": "Engineer", "fr_FR": "Ingénieur" }
        }
      ],
      "set": {
        "reference": "COREKS",
        "name": "Beyond the Gates - KS Edition",
        "code": "BTG"
      },
      "card_family_id": 12,
      "collector_family_number": "011"
    }
  ],
  "total_bit_span": 5455928
}
```

### Field definitions

- **`set`** (`string`): set or merged set name (folder name).
- **`faction_order`** (`string[]`): fixed order `["AX", "BR", "LY", "MU", "OR", "YZ"]`.
- **`families`** (`FamilyEntry[]`): ordered by increasing `start_bit`.
- **`total_bit_span`** (`u32`): exclusive upper bound for valid `card_index` values.

`FamilyEntry` (`index-core/src/catalog.rs`):

- **`start_bit`** (`u32`): first `card_index` in this family span.
- **`faction`** (`string`): two-letter nominal family faction code.
- **`family_number`** (`string`): zero-padded family number within the faction (2+ digits, e.g. `"04"`, `"106"`).
- **`family_id`** (`string`): `"{faction}_{family_number}"`.
- **`source_set`** (`string`, optional): present on merged indexes; omitted on single-set indexes.
- **`max_unique_id`** (`u32`): bit-span length reserved for this family.
- **`card_count`** (`u32`): number of actual cards indexed in this span (`<= max_unique_id` when gaps exist).
- **`first_reference`** (`string`): `ALT_<set>_B_<faction>_<family_number>_U_1`.
- **`name`** (`BTreeMap<String, String>`): localized card title by locale (`en_US`, `fr_FR`, `de_DE`, `es_ES`, `it_IT`).
- **`artist`** (`string`): printed artist credit (`""` if absent).
- **`card_sub_types`** (`FamilyCardSubType[]`): array of `{ "reference": string, "name": { "<locale>": string } }`.
- **`set`** (`FamilySet`): `{ "reference": string, "name": string, "code"?: string }` (`code` is the short collector prefix such as `"BTG"`, omitted when unknown).
- **`card_family_id`** (`i64`, optional, omitted when `None`): canonical `CardFamilyId` from `CardsData`, linking unique spans to `families.json` and `nonunique/family/`. Absent on `--source json` builds.
- **`collector_family_number`** (`string`, optional, omitted when `None`): family-invariant middle segment of `collectorNumberFormatted` (e.g. `"011"` from `"BTG-011-U-5"`), combined with `set.code` and `UniqueID` to reconstruct `"{code}-{collector_family_number}-U-{unique_id}"`.

### Decoding algorithm

To decode a Reference ID from a `card_index`:

1. Find the last `FamilyEntry` where `start_bit <= card_index`.
2. Compute `unique_id = card_index - start_bit + 1`.
3. Error if `unique_id > max_unique_id` (or if the `cards.bin` row is all zeros — padding slot).
4. Set `set_code = family.source_set.as_deref().unwrap_or(&catalog.set)`.
5. Format `ALT_{set_code}_B_{faction}_{family_number}_U_{unique_id}`.

### Rust example: load + decode

```rust
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct Catalog {
    set: String,
    faction_order: Vec<String>,
    families: Vec<FamilyEntry>,
    total_bit_span: u32,
}

#[derive(Debug, Deserialize)]
struct FamilySet {
    reference: String,
    name: String,
    #[serde(default)]
    code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FamilyCardSubType {
    reference: String,
    name: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct FamilyEntry {
    start_bit: u32,
    faction: String,
    family_number: String,
    family_id: String,
    #[serde(default)]
    source_set: Option<String>,
    max_unique_id: u32,
    card_count: u32,
    first_reference: String,
    name: BTreeMap<String, String>,
    artist: String,
    card_sub_types: Vec<FamilyCardSubType>,
    set: FamilySet,
    #[serde(default)]
    card_family_id: Option<i64>,
    #[serde(default)]
    collector_family_number: Option<String>,
}

fn load_catalog(path: &Path) -> anyhow::Result<Catalog> {
    let text = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn decode_reference(catalog: &Catalog, card_index: u32) -> anyhow::Result<String> {
    anyhow::ensure!(card_index < catalog.total_bit_span, "card_index out of range");

    let family = catalog
        .families
        .iter()
        .rfind(|f| f.start_bit <= card_index)
        .ok_or_else(|| anyhow::anyhow!("card_index below first family"))?;

    let unique_id = card_index - family.start_bit + 1;
    anyhow::ensure!(
        unique_id <= family.max_unique_id,
        "card_index in padding region for {}",
        family.family_id
    );

    let set_code = family.source_set.as_deref().unwrap_or(&catalog.set);
    Ok(format!(
        "ALT_{}_B_{}_{}_U_{}",
        set_code, family.faction, family.family_number, unique_id
    ))
}
```

---

## `cards.bin` (Unique 36-byte records)

### Purpose & file size

`ALL_SETS/cards.bin` is a fixed-width row store keyed by `card_index`, storing playable faction, numeric stats, and compact `idGd` ability slots:

```text
len(cards.bin) == catalog.total_bit_span * 36
```

### Record layout (36 bytes)

All integers are unsigned; `u16` fields are **little-endian**.

Header (6 bytes):

```text
offset  size  name            type   notes
0       1     faction_code    u8     0=unknown/padding, 1..=6 = AX, BR, LY, MU, OR, YZ
1       1     main_cost       u8     0..=15
2       1     recall_cost     u8     0..=15
3       1     mountain_power  u8     0..=15
4       1     ocean_power     u8     0..=15
5       1     forest_power    u8     0..=15
```

Effect `idGd` slots (30 bytes, 15 × `u16` LE, `0` = empty):

```text
idx  offset  meaning
0    6       MAIN_EFFECT group 0: TRIGGER
1    8       MAIN_EFFECT group 0: CONDITION
2    10      MAIN_EFFECT group 0: OUTPUT
3    12      MAIN_EFFECT group 1: TRIGGER
4    14      MAIN_EFFECT group 1: CONDITION
5    16      MAIN_EFFECT group 1: OUTPUT
6    18      MAIN_EFFECT group 2: TRIGGER
7    20      MAIN_EFFECT group 2: CONDITION
8    22      MAIN_EFFECT group 2: OUTPUT
9    24      MAIN_EFFECT group 3: TRIGGER
10   26      MAIN_EFFECT group 3: CONDITION
11   28      MAIN_EFFECT group 3: OUTPUT
12   30      ECHO_EFFECT: TRIGGER
13   32      ECHO_EFFECT: CONDITION
14   34      ECHO_EFFECT: OUTPUT
```

Rows corresponding to padding slots (missing `UniqueID`s) are **all 0 bytes** (`faction_code == 0`).

---

## `id_gd/` bitmaps and `idgd_catalog.json`

### `id_gd/*.roar`

| File | Meaning |
| --- | --- |
| `{id_gd}.roar` | **Whole-card** bitmap: set bit if the unique card contains `id_gd` on any effect line. |
| `{id_gd}_m1.roar` .. `{id_gd}_m4.roar` | **Per-line** bitmaps for `MAIN_EFFECT` lines 1..4 (omitted when empty). |
| `{id_gd}_ec.roar` | **Per-line** bitmap for `ECHO_EFFECT` (omitted when empty). |

### `idgd_catalog.json` schema

```json
{
  "set": "ALL_SETS",
  "entries": [
    {
      "id_gd": 191,
      "card_count": 12345,
      "bitmap_bytes": 9876,
      "bitmap_file": "191.roar",
      "element_type": "CONDITION",
      "translations": {
        "en_US": { "locale": "en_US", "text": "..." },
        "fr_FR": { "locale": "fr_FR", "text": "..." }
      },
      "m1": {
        "card_count": 8000,
        "bitmap_bytes": 4500,
        "bitmap_file": "191_m1.roar"
      },
      "is_main": true,
      "is_echo": false,
      "duplicated_id_gd": [412]
    }
  ]
}
```

`IdGdCatalogEntry` (`index-core/src/idgd_catalog.rs`):

- **`id_gd`** (`u32`): canonical `idGd` identifier.
- **`card_count`** (`u64`): cardinality of `id_gd/<id_gd>.roar`.
- **`bitmap_bytes`** (`u64`): byte size of `id_gd/<id_gd>.roar`.
- **`bitmap_file`** (`string`): filename relative to `id_gd/` (e.g. `"191.roar"`).
- **`element_type`** (`string`): `"TRIGGER"`, `"CONDITION"`, or `"OUTPUT"`.
- **`translations`** (`BTreeMap<String, LocaleText>`): locale key -> `{ "locale": string, "text": string }`.
- **`m1`**, **`m2`**, **`m3`**, **`m4`**, **`ec`** (`BitmapMeta`, optional): `{ card_count, bitmap_bytes, bitmap_file }`, omitted when empty.
- **`is_main`** (`bool`, defaults to `false`): `true` if this `idGd` appeared on a main effect line (`m1`..`m4`) at least once (OR-merged across collapsed aliases and sets).
- **`is_echo`** (`bool`, defaults to `false`): `true` if this `idGd` appeared on the echo effect line (`ec`) at least once (both `is_main` and `is_echo` may be `true`).
- **`duplicated_id_gd`** (`u32[]`, optional, omitted when empty): alias `idGd`s collapsed into this canonical `id_gd` (same `element_type` and whitespace-normalized `en_US` text, preferring NBSP-bearing raw text).

### Rust example: load `idgd_catalog.json`

```rust
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
struct IdGdCatalog {
    set: String,
    entries: Vec<IdGdCatalogEntry>,
}

#[derive(Debug, Deserialize)]
struct BitmapMeta {
    card_count: u64,
    bitmap_bytes: u64,
    bitmap_file: String,
}

#[derive(Debug, Deserialize)]
struct LocaleText {
    locale: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct IdGdCatalogEntry {
    id_gd: u32,
    card_count: u64,
    bitmap_bytes: u64,
    bitmap_file: String,
    element_type: String,
    translations: BTreeMap<String, LocaleText>,
    m1: Option<BitmapMeta>,
    m2: Option<BitmapMeta>,
    m3: Option<BitmapMeta>,
    ec: Option<BitmapMeta>,
    #[serde(default)]
    is_main: bool,
    #[serde(default)]
    is_echo: bool,
    #[serde(default)]
    duplicated_id_gd: Vec<u32>,
}
```

---

## `stats/`, `factions/`, `status/`, `extra_catalog.json`, and `manifest.json`

### `stats/` and `stats_summary.json`

16 bucket bitmaps (`00.roar` .. `15.roar`, omitted when empty) per stat field:
`main_cost` (`MAIN_COST`), `recall_cost` (`RECALL_COST`), `mountain_power` (`MOUNTAIN_POWER`), `ocean_power` (`OCEAN_POWER`), `forest_power` (`FOREST_POWER`).

```json
{
  "version": 1,
  "set": "ALL_SETS",
  "total_cards_indexed": 5455928,
  "fields": [
    {
      "field": "main_cost",
      "element_reference": "MAIN_COST",
      "counts": { "1": 12000, "3": 450000 },
      "bitmap_dir": "stats/main_cost"
    }
  ]
}
```

### `factions/` and `factions_summary.json`

One bitmap per playable faction (`factions/{AX,BR,LY,MU,OR,YZ}.roar`, derived from `mainFaction.reference`):

```json
{
  "version": 1,
  "set": "ALL_SETS",
  "total_cards_indexed": 5455928,
  "source": "mainFaction.reference",
  "factions": [
    { "reference": "AX", "card_count": 910000, "bitmap_file": "factions/AX.roar" }
  ],
  "unknown_count": 0,
  "bitmap_dir": "factions"
}
```

### `status/` (`banned.roar`, `errated.roar`, `suspended.roar`)

Defined in `index-core/src/status_index.rs`. Three independent Roaring bitmaps over `card_index` representing `isBanned`, `isErrated`, and `isSuspended` (preserved across `cli-indexer merge`):

- `status/banned.roar`
- `status/errated.roar`
- `status/suspended.roar`

Sparse: each `.roar` file is written only if at least one card carries that status flag; loaders treat a missing file as an empty bitmap.

### `extra_catalog.json` and `extra/*.roar`

Optional registry of custom reference-list filters registered via `cli-indexer add-extra-filter`:

```json
{
  "version": 1,
  "set": "ALL_SETS",
  "entries": [
    {
      "id": "exclude-banned",
      "type": "property",
      "negated": true,
      "card_count": 1200,
      "bitmap_bytes": 4500,
      "bitmap_file": "extra/exclude-banned.roar"
    }
  ]
}
```

### `manifest.json` (root unique / merged manifest)

```json
{
  "version": 1,
  "set": "ALL_SETS",
  "kind": "merge",
  "built_at_secs": 1710000000,
  "card_count": 5455928,
  "id_gd_count": 712,
  "total_bit_span": 5455928,
  "family_count": 527,
  "merge": {
    "index_dir": "/path/to/sets_index",
    "source_sets": ["COREKS", "CORE", "ALIZE"],
    "source_manifests": [
      { "set": "COREKS", "card_count": 635928, "total_bit_span": 635928 }
    ]
  }
}
```

*(For single-set builds, `"kind"` is omitted — only `"merge"` is written on merged indexes — and `"merge"` is replaced by `"root"` and optional `"file_limit"`.)*

---

## Shared CardsData root catalogs (`families.json` & `artist_credits.json`)

Written to `<set_out>/families.json` and `<set_out>/artist_credits.json` by both `cli-indexer build --source cardsdata` and `cli-indexer build-nonunique` (and preserved by `cli-indexer merge`).

### `families.json` (`index-core/src/family_catalog.rs`)

Global catalog of every `CardFamilyId` from `CardFamilies.csv` joined with `CardFamilySubTypes.csv`, shared across Unique and non-Unique prints:

```json
{
  "families": [
    {
      "id": 302,
      "name": {
        "de_DE": "Kelon-Elementar",
        "en_US": "Kelon Elemental",
        "es_ES": "Elemental de Kelon",
        "fr_FR": "Élémentaire de Kélon",
        "it_IT": "Elementale di Kelon"
      },
      "card_type": "CHARACTER",
      "subtypes": ["ELEMENTAL"]
    }
  ]
}
```

Fields of `FamilyCatalogEntry`:

- **`id`** (`i64`): canonical `CardFamilyId`.
- **`name`** (`BTreeMap<String, String>`): non-empty localized names (`en_US`, `fr_FR`, `es_ES`, `de_DE`, `it_IT`).
- **`card_type`** (`string`): `CardTypeReference` (e.g. `"CHARACTER"`, `"SPELL"`, `"LANDMARK_PERMANENT"`, `"EXPEDITION_PERMANENT"`, `"HERO"`, `"TOKEN"`).
- **`subtypes`** (`string[]`): deduplicated uppercase `CardSubTypeReference` codes in CSV order.

### `artist_credits.json` (`index-core/src/artist_credits.rs`)

Maps each printed artist credit (`Artists.csv` `NickName`) to its sorted list of searchable individual/studio names (`ArtistCreditMembers.csv` members when team-credited, or `[credit]` otherwise):

```json
{
  "version": 1,
  "credits": {
    "Edward Chee - Seok Yeong": ["Edward Cheekokseang", "Gamon Studio", "Seok Yeong"],
    "Zero Wen": ["Zero Wen"]
  }
}
```

---

## Non-unique sub-index (`ALL_SETS/nonunique/`)

Defined in `index-core/src/nonunique.rs` and produced by `cli-indexer build-nonunique`. All bitmaps and parallel arrays under `nonunique/` are indexed by `print_index` (`0 <= print_index < card_count`), ordered by `(card_family_id, reference)`.

### `nonunique/manifest.json` (`NonUniqueManifest`)

```json
{
  "version": 1,
  "set": "ALL_SETS",
  "built_at_secs": 1710000000,
  "card_count": 3463,
  "source_sets": ["CORE", "COREKS", "ALIZE", "BISE"]
}
```

- **`source_sets`** (`string[]`, optional): present when multiple `--set` codes were combined into one non-unique index; omitted for single-set builds.

### `nonunique/catalog.json` (`NonUniqueCatalog`)

Maps `print_index` directly to its card `reference` string (`references[print_index]`):

```json
{
  "set": "ALL_SETS",
  "references": [
    "ALT_CORE_B_AX_01_C",
    "ALT_CORE_B_AX_02_C",
    "ALT_CORE_B_AX_02_R1"
  ]
}
```

### `nonunique/cards.bin` (`CompactNonUniqueFields`, 9 bytes)

Fixed-width binary table of `RECORD_SIZE = 9` bytes per print (`len(nonunique/cards.bin) == card_count * 9`):

```text
offset  size  name            type   notes
0       1     faction_code    u8     0=unknown/NE, 1..=6 = AX, BR, LY, MU, OR, YZ
1       1     rarity_code     u8     0=unknown, 1=C, 2=R, 3=E, 4=U
2       1     product_code    u8     0=unknown, 1=B, 2=A, 3=P
3       1     is_serialized   u8     0=false, 1=true
4       1     main_cost       u8     0..=15 (0 when card type has no main_cost; check prints.json / stats/)
5       1     recall_cost     u8     0..=15 (0 when absent)
6       1     mountain_power  u8     0..=15 (0 when absent)
7       1     ocean_power     u8     0..=15 (0 when absent)
8       1     forest_power    u8     0..=15 (0 when absent)
```

### `nonunique/prints.json` (`NonUniquePrintMeta[]`)

JSON array parallel to `nonunique/catalog.json` (`prints[print_index]`), carrying full per-print metadata for hydrating `CardV2`:

```json
[
  {
    "reference": "ALT_CORE_B_AX_02_R1",
    "card_family_id": 20,
    "set": "CORE",
    "set_name": "Beyond the Gates",
    "set_code": "BTG",
    "faction": "AX",
    "rarity": "R",
    "product": "B",
    "is_serialized": false,
    "is_banned": false,
    "is_errated": true,
    "is_suspended": false,
    "artist": "Alice Artist",
    "collector_number": "BTG-002-R",
    "card_type": "CHARACTER",
    "card_sub_types": ["HUMANKIND"],
    "keywords": ["ECHO", "FLEETING"],
    "main_cost": 2,
    "recall_cost": 2,
    "forest_power": 0,
    "mountain_power": 0,
    "ocean_power": 3,
    "main_effect": { "en_US": "Fleeting.", "fr_FR": "Fugace." },
    "echo_effect": { "en_US": "{D} : Support text.", "fr_FR": "{D} : Texte soutien." },
    "abilities": [
      { "is_echo": false, "line": 1, "output": 101 },
      { "is_echo": true, "line": 1, "output": 102 }
    ]
  }
]
```

Notes on `NonUniquePrintMeta`:

- Nullable stats (`main_cost`, `recall_cost`, `forest_power`, `mountain_power`, `ocean_power`) serialize as `null` when the card type does not carry that stat (e.g. Heroes, Landmarks, Tokens), distinguishing `null` from `0`.
- Optional Hero capacity fields **`permanent`** (`u8`) and **`reserve`** (`u8`) are included when present and omitted (`skip_serializing_if = "Option::is_none"`) otherwise.
- Optional **`set_code`**, **`collector_number`**, and **`abilities`** (`NonUniqueAbilityLine[]`: `{ is_echo: bool, line: u8, trigger?: u32, condition?: u32, output?: u32 }`) are omitted when empty/`None`.

### Auxiliary JSON tables under `nonunique/`

- **`nonunique/card_types.json`**: `BTreeMap<String, BTreeMap<String, String>>` mapping each `CardTypeReference` (e.g. `"CHARACTER"`, `"SPELL"`, `"HERO"`, `"LANDMARK_PERMANENT"`) to its localized display names (`en_US`, `fr_FR`, `es_ES`, `de_DE`, `it_IT`).
- **`nonunique/effect_text.json`**: `Vec<BTreeMap<String, String>>` parallel to `catalog.json` (`effect_text[print_index][locale]`), storing space-joined effect text with `[KEYWORD]` tokens already expanded into localized display text for fast full-text search.
- **`nonunique/keywords.json`**: `BTreeMap<String, BTreeMap<String, String>>` (`keyword_ref -> locale -> display_text` from `Keywords.csv`, excluding empty display tokens like `BB`), also bound onto `UniquesIndex` at load time so unique `effectText`/`q` search expands localized keywords identically.
- **`nonunique/idgd_catalog.json`**: `{ "entries": NonUniqueIdGdEntry[] }` where each entry contains `{ id_gd: u32, element_type: string, translations: { locale: string }, is_main: bool, is_echo: bool, main_lines?: u8[], spell_only?: bool, card_types?: string[] }` (`main_lines`, `spell_only`, and `card_types` are omitted when empty/`false`).

### Roaring bitmaps & the `_index.json` convention under `nonunique/`

All `.roar` files under `nonunique/` are sparse (omitted when empty):

- **Single-flag bitmaps**:
  - `nonunique/serialized.roar` — prints with `is_serialized == true`.
  - `nonunique/has_no_effect.roar` — prints with both `main_effect` and `echo_effect` empty.
  - `nonunique/status/{banned,errated,suspended}.roar` — status flags.
  - `nonunique/cost_relations/{equal,main_higher,recall_higher}.roar` — cost comparisons among prints carrying both `main_cost` and `recall_cost`.
- **Structured ability bitmaps (`nonunique/id_gd/`)**:
  - `<id_gd>.roar` (whole print), `<id_gd>_m1.roar` .. `<id_gd>_mN.roar` (1-based main ability line, `N` discovered from `idgd_catalog.json` `main_lines`), and `<id_gd>_ec.roar` (echo/support ability).
- **Fixed-code directories (probed directly by known code, no `_index.json`)**:
  - `nonunique/factions/{AX,BR,LY,MU,OR,YZ,NE}.roar` (includes neutral `NE` tokens/cards).
  - `nonunique/rarity/{C,R,E,U}.roar`.
  - `nonunique/product/{B,A,P}.roar`.
  - `nonunique/stats/{main_cost,recall_cost,mountain_power,ocean_power,forest_power}/{00..15}.roar` (prints with blank CSV stats are **not** placed in `00.roar`).
- **Open-ended directories with `_index.json`**:
  - `nonunique/set/`, `nonunique/type/`, `nonunique/subtype/`, `nonunique/family/`, and `nonunique/keywords/`.
  - Because `IndexStorage` backends such as `.tar.zst` archives, HTTP URLs, and object stores do not rely on filesystem directory listing, `write_named_bitmaps` writes a **`_index.json`** file in each of these directories containing a JSON string array of every non-empty bitmap name written alongside it (e.g. `["CORE", "COREKS", "ALIZE"]` corresponding to `CORE.roar`, `COREKS.roar`, `ALIZE.roar`). Loaders read `_index.json` first and then load `<name>.roar` for each listed entry.

---

## Reference implementation sources

- `index-core/src/catalog.rs` (`Catalog`, `FamilyEntry` schema + bit/reference resolution)
- `index-core/src/compact.rs` (Unique 32-byte `cards.bin` layout)
- `index-core/src/idgd_catalog.rs` (`IdGdCatalog`, `IdGdCatalogEntry` with `is_main` / `is_echo` / `duplicated_id_gd`)
- `index-core/src/stat_index.rs` (`stats_summary.json` + bucket layout)
- `index-core/src/faction_index.rs` (`factions_summary.json` + faction bitmaps)
- `index-core/src/status_index.rs` (`status/{banned,errated,suspended}.roar`)
- `index-core/src/family_catalog.rs` (`families.json` schema)
- `index-core/src/artist_credits.rs` (`artist_credits.json` schema)
- `index-core/src/nonunique.rs` (`ALL_SETS/nonunique/` 9-byte `cards.bin`, JSON catalogs, bitmaps, `_index.json`)
- `index-core/src/merge.rs` (Unique multi-set merge + overlap-group ordering)
- `index-core/src/query.rs` & `cli-indexer/src/bench_query.rs` (CLI query & benchmark harness)
