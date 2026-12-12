# HTTP API specification

Base routes served by `uniques-http-api`:

| Method & Path | Summary |
| --- | --- |
| [`GET` / `POST /api/v2/search`](#get--post-apiv2search) | Unified search across **non-Unique** (`COMMON`, `RARE`, `EXALTED`) and **Unique** prints |
| [`GET` / `POST /api/v2/search/facets`](#get--post-apiv2searchfacets) | Subtype facet counts for the active `/api/v2/search` filter state |
| [`GET` / `POST /api/v2/cards`](#get-apiv2cards-parameters) | Unique-only search (with optional `withFamilies` family grouping) |
| [`GET /api/v2/card/{reference}`](#get-apiv2cardreference) | Single-card lookup by reference (**Unique or non-Unique**), returning enriched `CardV2` |
| [`GET /api/v2/family/{id}`](#get-apiv2familyid) | Card family metadata (`CardFamilyId`) + paginated Unique refs + non-Unique refs |
| [`POST /api/v2/collection/{collection_id}`](#post-apiv2collectioncollection_id) | Upload a named list of Unique and/or non-Unique card references into memory |
| [`GET /api/v2/effects`](#get-apiv2effects-response) | Grouped `idGd` ability catalog (`unified` / `all`, `unique`, or `nonunique`) |
| [`GET /api/v2/effects/filtered`](#get-apiv2effectsfiltered) | Reachable `idGd` autocomplete narrowing for the combobox slot being edited |
| [`GET /api/v2/artists`](#get-apiv2artists) | Deduplicated searchable artist and studio names |
| [`GET /healthz`](#get-healthz) | Operational health check |

---

## `GET` / `POST /api/v2/search`

Unified search across both `NonUniqueQueryIndex` (`COMMON`, `RARE`, `EXALTED`, all card types) and `UniquesIndex` (`UNIQUE` `CHARACTER`s).

- **`GET /api/v2/search`**: pass parameters in the query string.
- **`POST /api/v2/search`**: pass the identical `application/x-www-form-urlencoded` parameter string in the request body (useful for large `ref[]` or `collectorNumber[]` lists; body limit controlled by `cards.max_post_payload_bytes`, `0` = Axum's 2 MiB default, `413` if exceeded).

### Branch scoping & exclusion rules

Filters apply across **both** branches whenever meaningful. Requesting a value that cannot exist on a branch excludes that branch automatically (returning 0 results from it rather than ignoring the filter):

- **Non-unique branch excluded** when `kind=unique`, or when `rarity[]` is non-empty and contains only `U` / `UNIQUE`.
- **Unique branch excluded** when:
  - `kind=nonunique`
  - `rarity[]` is non-empty and omits `U` / `UNIQUE`
  - `cardType[]` is non-empty and omits `CHARACTER`
  - `faction[]` is non-empty and contains only `NE`
  - `product[]` is non-empty and omits `B`
  - `variation[]` is non-empty and omits `standard` (`base`)
  - `serialized=true` (`isSerialized=true`)

### Parameters (`GET` & `POST /api/v2/search`)

#### Branch, identity, and text filters

| Parameter | Aliases | Type / Encoding | Example | Meaning |
| --- | --- | --- | --- | --- |
| `kind` | — | enum | `kind=nonunique` | Branch scope: `all` (default, aliases `both`, `unified`), `unique` (`uniques`), or `nonunique` (`non-unique`, `non_unique`, `nonuniques`). |
| `q` | — | string (max 512 chars / 32 terms) | `q=Kelon` | Unified search box (see [Text search](#text-search)): matches if **any** of — every query word/phrase across card name + effect text in **one same locale**, reference (`exact` on Uniques, case-insensitive substring on non-Uniques), or collector number (`exact` 4-segment / 2-segment `SET-FAM` on Uniques, case-insensitive substring on non-Uniques) — succeeds. |
| `name` | — | string (max 512 chars / 32 terms) | `name=Ogun` | Word/phrase search on localized card name (every word in one same locale; on non-uniques also matches reference/collector substrings). |
| `effectText` | `effect_text` | string (max 512 chars / 32 terms) | `effectText=ravitaillez` | Word/phrase search on localized effect text (including localized keyword display expansions such as `[RESUPPLY]` -> `Ravitaillez`), active on **both Uniques and non-Uniques**. |
| `ref[]` | `ref` (CSV) | repeated / CSV | `ref[]=ALT_CORE_B_LY_30_R1` | Explicit list of Unique and/or non-Unique card references (OR within, AND across). Unknown references are silently ignored. |
| `collectorNumber[]` | `collectorNumber` (CSV) | repeated / CSV | `collectorNumber[]=BTG-011` | Collector numbers (case-insensitive, OR within, AND across; unknown values silently ignored). Matches full unique numbers (`BTG-011-U-5`), full or locale-stripped non-unique numbers (`BTG-001-C`, `SDU-001-C-EN`, `SDU-001-C`), **2-segment family prefixes** (`BTG-011`) across both branches, and the code as printed on the card with the faction (`ROC-AX-106-U-5`, `ROC-AX-106-C`, `ROC-AX-106` — restricting Unique matches to that faction; same for `q`). |
| `family` | — | integer (`i64`) | `family=302` | CardsData `CardFamilyId`; matches every Unique and non-Unique print of that family. |
| `artist[]` | `artist` | repeated | `artist[]=Seok%20Yeong` | Filter by searchable artist/studio name or printed credit (case-insensitive, not split on commas; OR within). See [`GET /api/v2/artists`](#get-apiv2artists). |

#### Catalog, variation, status, format, and collection filters

| Parameter | Aliases | Type / Encoding | Example | Meaning |
| --- | --- | --- | --- | --- |
| `faction[]` | `faction`, `factions[]`, `factions` | repeated / CSV | `faction[]=AX&faction[]=NE` | Playable factions (`AX`, `BR`, `LY`, `MU`, `OR`, `YZ`) plus neutral **`NE`** (non-unique tokens/neutral cards). `400` on unknown code. |
| `set[]` | `set`, `cardSet[]`, `cardSet`, `edition[]`, `edition` | repeated / CSV | `edition[]=CORE,ALIZE` | Set reference codes (`CORE`, `COREKS`, `ALIZE`, …) or display codes (`BTG`, `TBF`, `WFM`, …; `BTG` expands to `CORE` + `COREKS`). Unknown codes match 0 cards. |
| `rarity[]` | `rarity` | repeated / CSV | `rarity[]=COMMON,RARE` | `C` / `COMMON`, `R` / `RARE`, `E` / `EXALTED`, `U` / `UNIQUE` (case-insensitive). `400` on unknown rarity. |
| `cardType[]` | `cardType`, `type[]`, `type`, `cardTypes[]` | repeated / CSV | `cardType[]=SPELL` | Card type references (`CHARACTER`, `SPELL`, `LANDMARK_PERMANENT`, `EXPEDITION_PERMANENT`, `HERO`, `TOKEN`, …). Legacy alias `PERMANENT` maps **only** to `LANDMARK_PERMANENT` (preserving historical Set 1 naming aligned with `alteredcore-website`); pass `EXPEDITION_PERMANENT` explicitly to match Expedition Permanents. |
| `subTypes[]` | `subTypes`, `cardSubTypes[]`, `cardSubTypes` | repeated / CSV | `subTypes[]=ELEMENTAL` | Card subtype references, OR-combined across both branches. |
| `product[]` | `product` | repeated / CSV | `product[]=A` | Product letter: `B` (base/booster), `A` (alt-art), `P` (promo). `400` on unknown code. |
| `variation[]` | `variation` | repeated / CSV | `variation[]=alt-art` | `standard` (`base`), `alt-art` (`altart`, `alt_art`, `alt`), `promo`, `serialized` (see [Variations](#variations)). `400` on unknown value. |
| `serialized` | `isSerialized` | boolean | `serialized=true` | `true`/`1` or `false`/`0`. `true` matches serialized non-unique prints only. |
| `banned` | `isBanned` | boolean | `banned=false` | `true`/`1` or `false`/`0` across both branches. |
| `errated` | `isErrated` | boolean | `errated=true` | `true`/`1` or `false`/`0` across both branches. |
| `suspended` | `isSuspended` | boolean | `suspended=false` | `true`/`1` or `false`/`0` across both branches. |
| `format` | — | string | `format=frontier` | Restrict to a configured format (last non-empty value wins; see [Format filters](#format-filters)). |
| `collection` | — | string | `collection=my-deck` | Intersect both branches with a named collection uploaded via `POST /api/v2/collection/{id}` (`422` if not loaded). |

#### Ability, keyword, and numeric stat filters

| Parameter | Aliases | Type / Encoding | Example | Meaning |
| --- | --- | --- | --- | --- |
| `effect[N][t\|c\|o]` | — | int / CSV `u32` (max 32 slots, 256 IDs/bucket) | `effect[0][t]=24&effect[0][o]=42` | Structured main-ability Trigger (`[t]`), Condition (`[c]`), Output (`[o]`) `idGd`s on the **same line**, evaluated across both Uniques (M1..M4) and non-Uniques (`1..=max_main_lines`). |
| `effect[N][matchCount]` | — | `1..=max_main_lines` (at least `4`; higher if non-Uniques exceed 4 main lines) | `effect[0][matchCount]=2` | Require at least `matchCount` distinct main ability lines matching slot `N` (default `1`). Legacy `/api/v2/cards` is capped at `1..=4`. |
| `effectMode` | — | `and` \| `or` | `effectMode=or` | Combine multiple `effect[N]` slots with AND (default) or OR. |
| `support[t\|c\|o]` | — | int / CSV `u32` | `support[o]=90` | Structured echo/support ability `idGd`s on the support line (both branches). |
| `keywords[]` | `keywords`, `keyword[]`, `keyword` | repeated / CSV | `keywords[]=FLEETING,ECHO` | Canonical keyword tokens (e.g. `FLEETING`, `ANCHORED`, `RESUPPLY`, `BOOSTED`, `ECHO` or alias `SUPPORT`) across both branches. |
| `keywordMode` | — | `or` \| `and` | `keywordMode=and` | Combine `keywords[]` with `or` (default) or `and`. |
| `hasNoEffect` | — | boolean | `hasNoEffect=true` | `true`/`1` for vanilla cards with no main or echo effect; `false`/`0` for cards with at least one effect. |
| `mainCost`, `recallCost`, `mountainPower`, `oceanPower`, `forestPower` | `...[]`, `...[gt\|gte\|lt\|lte]` | exact, array/CSV, or range (`0..=15`) | `mainCost[lte]=3` | Numeric stat predicates across both branches (cards lacking a stat, such as Heroes/Spells, never match a numeric filter on that stat). |
| `costRelation` | — | enum | `costRelation=mainHigher` | `equal` (`eq`), `mainHigher` (`main_higher`, `main_gt`), or `recallHigher` (`recall_higher`, `recall_gt`). |
| `hasZeroPower` | — | boolean | `hasZeroPower=true` | `true`/`1`: cards carrying power stats where at least one of forest/mountain/ocean power equals `0`. |
| `outOfFaction` | — | boolean | `outOfFaction=true` | `true`/`1`: only cards whose faction differs from the faction code in their reference (`R2` rares such as `ALT_CORE_B_AX_04_R2` and out-of-faction uniques such as `ALT_EOLE_B_AX_106_U_1086`). `false`/`0`: only in-faction cards. Absent/empty: no filter. Other values: `400`. |

#### Pagination & sorting (`GET` & `POST /api/v2/search`)

| Parameter | Aliases | Type | Example | Meaning |
| --- | --- | --- | --- | --- |
| `limit` | `itemsPerPage` | `1..=200` | `limit=50` | Page size (default `50`, max `200`). |
| `page` | — | `u32 >= 1` | `page=2` | 1-indexed page number (`offset = (page - 1) * limit`), echoed in `iter.page`. Mutually exclusive with `cursor` (`400` if combined). |
| `cursor` | — | `usize >= 0` | `cursor=50` | 0-based offset into the combined result set; `iter.cursor` returns the next offset when more results exist and `page` is omitted. Mutually exclusive with `page`. |
| `sort` | — | `<field>:<asc\|desc>` | `sort=setDate:desc` | Global sort across both branches (see [Sorting](#sorting)). When omitted or `default`, non-Unique matches appear first, followed by Unique matches (`window_across`). |
| `debug_bga_trigram` | — | flag | `debug_bga_trigram` or `debug_bga_trigram=1` | Attach `debug_bga_trigram` on Unique cards when non-empty. Bare key (`?debug_bga_trigram` / `=`) enables it; `false` or `0` disables it (consistent across `/api/v2/search`, `/api/v2/cards`, and `/api/v2/card/{ref}`). |

### Response (`GET` & `POST /api/v2/search`)

Each element of `cards[]` flattens an enriched **`CardV2`** object alongside `"kind": "nonunique" | "unique"`:

```json
{
  "iter": {
    "total": 879,
    "page": 1
  },
  "cards": [
    {
      "kind": "nonunique",
      "reference": "ALT_CORE_B_LY_04_C",
      "name": { "en_US": "Kelon Elemental", "fr_FR": "Élémentaire de Kélon" },
      "artist": "Zero Wen",
      "artists": ["Zero Wen"],
      "set": { "reference": "CORE", "name": "Beyond the Gates", "code": "BTG" },
      "cardSubTypes": [{ "reference": "ELEMENTAL", "name": { "en_US": "Elemental", "fr_FR": "Élémentaire" } }],
      "mainCost": 2,
      "recallCost": 2,
      "forestPower": 2,
      "mountainPower": 2,
      "oceanPower": 2,
      "faction": { "code": "LY", "name": "Lyra" },
      "mainEffect": { "en_US": "...", "fr_FR": "..." },
      "echoEffect": {},
      "collectorNumber": "BTG-064-C",
      "cardType": { "reference": "CHARACTER", "name": { "en_US": "Character", "fr_FR": "Personnage" } },
      "rarity": { "reference": "COMMON", "name": "Common" },
      "product": "B",
      "isSerialized": false,
      "isBanned": false,
      "isErrated": false,
      "isSuspended": false,
      "legalFormats": ["frontier", "living-legend"],
      "abilities": [
        { "kind": "main", "line": 1, "trigger": { "idGd": 24, "text": { "en_US": "{J}" } }, "condition": null, "output": { "idGd": 108, "text": { "en_US": "..." } } }
      ]
    },
    {
      "kind": "unique",
      "reference": "ALT_COREKS_B_AX_05_U_161",
      "name": { "en_US": "Ayxas, Repented Tyrant", "fr_FR": "Ayxas, Tyran Repenti" },
      "rarity": { "reference": "UNIQUE", "name": "Unique" },
      "cardType": { "reference": "CHARACTER", "name": { "en_US": "Character", "fr_FR": "Personnage" } },
      "product": "B",
      "isSerialized": false,
      "isBanned": false,
      "isErrated": false,
      "isSuspended": false,
      "...": "..."
    }
  ]
}
```

*(Note: Hero prints carry `null` for `mainCost`/`recallCost`/powers and include `"permanent": 2, "reserve": 2`; `legalFormats` is included whenever `[formats]` is enabled and at least one format loaded cleanly from `manifest.json` — omitted when `[formats]` is disabled or the manifest is empty / failed to load.)*

*(Wire convention for `mainEffect` / `echoEffect`: **Unique** cards join multiple ability lines with double spaces `"  "` and keep raw bracketed keyword codes such as `[RESUPPLY]` from `idgd_catalog.json`; **non-Unique** prints join ability lines with newlines `"\n"` and expand `[KEYWORD]` tokens to bracketed localized display text such as `[Fugace]` / `[Fleeting]` via `nonunique/keywords.json` — matching `CardApi` `EffectText.Render` and Angular `card-text.ts` bold rendering — with canonical-base target-locale fallback before `en_US` and suffix/parameter fallback for variants like `[TOUGH_PER_P_1]`. Consumers splitting ability lines across both branches should split on `/\r?\n|  /` and rely on `abilities[]` when structured per-line `idGd`s are needed.)*

### Variations

`variation[]` (`standard`, `alt-art`, `promo`, `serialized`; OR between values) is derived from a non-unique print's product letter: `standard` = product `B` (not serialized), `alt-art` = `A`, `promo` = `P`. Uniques are always `standard`.

Exception: cards printed only with a `P` product have no `B` print, so their `P` print is the base version of the card. Those prints are listed in [`index-core/data/variation_overrides.json`](../index-core/data/variation_overrides.json) and count as `standard` (not `alt-art`/`promo`): Kuraokami (`ALT_ALIZE_P_OR_48_C/_R1/_R2`) and Sofia (`ALT_BISE_P_BR_64_C/_R1/_R2`). Their `reference`, `product` field, and `product[]` filter retain `P`.

---

## Shared query rules

### Text search

`name`, `q`, and `effectText` share the same normalization and matching rules across Unique and non-Unique cards:

- Text and query are lowercased, accents stripped, and runs of punctuation/spaces (including NBSP) collapsed to a single space (`gagne 1 boost` matches NBSP, `l adversaire` matches `l'adversaire`).
- Unquoted words must **all** appear (in any order, as prefixes/substrings of words) within **one same locale** (`piochez carte` matches `Piochez une carte.`).
- Double-quoted phrases stay adjacent (`"une carte"`).
- Braced game symbols (`{J}`, `{R}`, `{2}`, `{D}`) tokenize as distinct symbols (`{J}` never matches ordinary words containing `j`).
- On `/api/v2/search`, `q` checks every word across `name + effectText` in one same locale (with localized `[KEYWORD]` tokens expanded via `keywords.json`), OR reference / collector number (**exact** `ref` or exact 4-segment / 2-segment `SET-FAM` collector number on Uniques; case-insensitive **substring** `.contains()` on non-Uniques).
- Punctuation-only queries with no searchable tokens (e.g. `q=---`) act as a no-op and match all cards on both branches. Queries exceeding `512` characters or `32` parsed terms return `400 Bad Request`.

### Sorting

`sort` accepts `default` (unsorted) or `<field>:<asc|desc>` (plus `name:<locale>:<asc|desc>`):

| Canonical field | Accepted aliases | Notes |
| --- | --- | --- |
| `mainCost` | `main_cost`, `mana` | Numeric bucket sort (`0..=15`); cards without `mainCost` sort last (`NULLS LAST`) regardless of `:asc`/`:desc`. |
| `recallCost` | `recall_cost`, `reserve` | Numeric bucket sort (`0..=15`), `NULLS LAST`. |
| `forestPower` | `forest_power`, `forest` | Numeric bucket sort (`0..=15`), `NULLS LAST`. |
| `mountainPower` | `mountain_power`, `mountain` | Numeric bucket sort (`0..=15`), `NULLS LAST`. |
| `oceanPower` | `ocean_power`, `ocean` | Numeric bucket sort (`0..=15`), `NULLS LAST`. |
| `setDate` | `set_date` | Chronological set release order, then faction, collector number, and reference. |
| `collector` | — | Set display code, numeric collector sequence (including 5-segment promo/alt codes), set release rank, and reference. |
| `reference` | `number` | Lexicographical reference order. |
| `name` / `name:<locale>` | — | Normalized localized name (`en` / `en_US` default, `fr` / `fr_FR`, `de` / `de_DE`, `es` / `es_ES`, `it` / `it_IT`). |

### Format filters

When `[formats]` is configured (`type = "disk"` with `path`, or `type = "http"` with `manifest_url`), formats are loaded from `manifest.json`:

```json
[
  { "id": "frontier", "name": "Frontier", "path": "frontier.json", "version": 1 },
  { "id": "living-legend", "name": "Living Legend", "path": "living-legend.json", "version": 1 }
]
```

*(`"name"` is optional display metadata accepted and preserved in `manifest.json`; `"path"` must be a clean relative path under the formats root without `..` traversal or absolute prefixes.)*

Each format file uses **either** include mode **or** exclude mode:

| Mode | JSON fields | Query effect |
| --- | --- | --- |
| Include | `included_refs` (Unique and/or non-Unique references), optional `allow_all_nonuniques` (`bool`), optional `excluded_nonunique_sets` (`forbidden_sets`/`forbiddenSets`), `excluded_nonunique_refs`, `excluded_nonunique_patterns` (`suspended`/`suspended_nonuniques`), `exclude_non_deckable_types` (`bool`, default `true` when `allow_all_nonuniques` is active) | `AND` with matching bitmap. When `allow_all_nonuniques` is `true` (or omitted with a Unique-only `included_refs` list, e.g. `frontier`), non-Unique prints are allowed by default minus `excluded_nonunique_*` and non-deckable types (`TOKEN*`/`FOILER`; legal `HERO`s in allowed sets stay legal). If a sibling `deck-formats.json` or `formats.json` exists alongside `manifest.json` and the format JSON omits explicit `excluded_nonunique_*`, matching `forbiddenSets`/`banned`/`suspended` rules are applied automatically. When `allow_all_nonuniques` is `false`, non-Unique prints are strictly filtered to `included_refs`. |
| Exclude | `excluded_sets` (set codes), `excluded_refs` (card references) | `AND NOT` across **both** Unique and non-Unique branches (`allow_all_nonuniques` and `excluded_nonunique_*` are rejected on Exclude formats). |

Errors: `400` for unknown format ID or when `[formats]` is disabled; `500` if a known format failed to load.

---

## `GET` / `POST /api/v2/search/facets`

Accepts the exact same query string (`GET`) or `application/x-www-form-urlencoded` body (`POST`) as `/api/v2/search` (`sort`, `page`, `cursor`, and `limit` are ignored) and returns per-subtype match counts across Uniques + non-Uniques:

- Computed with every active filter **except** `subTypes[]` so selecting one subtype does not hide sibling options.
- Subtypes with `0` matches are omitted.

```json
{ "subTypes": { "BUREAUCRAT": 12, "ENGINEER": 340, "ROBOT": 98 } }
```

---

## `GET /api/v2/cards` Parameters

Unique-only endpoint (`UniquesIndex`).

### Core, numeric, and effect filters

| Parameter | Aliases | Type / Encoding | Example | Meaning |
| --- | --- | --- | --- | --- |
| `set[]` | `set` (CSV) | repeated / CSV | `set[]=CORE,COREKS` | Source set codes (`400` if a set code is absent from the loaded unique catalog). |
| `faction[]` | `faction` (CSV) | repeated / CSV | `faction[]=AX` | Playable faction codes (`AX`, `BR`, `LY`, `MU`, `OR`, `YZ`; `400` on invalid code). |
| `subTypes[]` | `subTypes`, `cardSubTypes[]`, `cardSubTypes` | repeated / CSV | `subTypes[]=ELEMENTAL` | Card subtype codes (OR within, AND across). |
| `name` | — | string | `name=Kelon` | Word/phrase search on localized character name. |
| `q` | — | string | `q=BTG-011` | Unified search box: OR across localized character name words, exact `ref`, or exact `collectorNumber` (`SET-FAM-U-UID` or 2-segment `SET-FAM`). |
| `ref[]` | `ref` (CSV) | repeated / CSV | `ref[]=ALT_CORE_B_AX_01_U_1` | Ad-hoc list of unique references (unknown/malformed ignored). |
| `collectorNumber[]` | `collectorNumber` (CSV) | repeated / CSV | `collectorNumber[]=BTG-011-U-5` | Unique collector numbers (`SET-FAM-U-UID`) or 2-segment family prefixes (`SET-FAM`, matching all populated prints of that family across `CORE`/`COREKS`). The code as printed on the card with the faction (`SET-FACTION-FAM-U-UID` / `SET-FACTION-FAM`, e.g. `ROC-AX-106-U-5`) is accepted too and only matches that faction; same for `q`. Unknown/malformed values are silently ignored. |
| `artist[]` | `artist` | repeated | `artist[]=Zero%20Wen` | Searchable artist/studio names or printed credits (OR within). |
| `format` | — | string | `format=standard` | Configured format filter (see [Format filters](#format-filters)). |
| `collection` | — | string | `collection=deck1` | Intersect with `.unique` bitmap of a `POST /api/v2/collection/{id}` collection (`422` if not loaded). |
| `mainCost`, `recallCost`, `oceanPower`, `mountainPower`, `forestPower` | `...[]`, `...[gt\|gte\|lt\|lte]` | exact / array / range (`0..=15`) | `mainCost[gte]=3` | Numeric stat filters (do not mix exact, `[]`, and `[gt\|gte\|lt\|lte]` on the same stat). |
| `costRelation` | — | enum | `costRelation=equal` | `equal` (`eq`), `mainHigher` (`main_higher`, `main_gt`), `recallHigher` (`recall_higher`, `recall_gt`). |
| `hasZeroPower` | — | boolean | `hasZeroPower=true` | `true`/`1` for cards with at least one power at `0`; `false`/`0`/empty = no filter. |
| `outOfFaction` | — | boolean | `outOfFaction=true` | `true`/`1`: only out-of-faction uniques (faction differs from reference family); `false`/`0`: only in-faction uniques; absent/empty = no filter; other values: `400`. |
| `effect[N][t\|c\|o]`, `effect[N][matchCount]`, `effectMode`, `support[t\|c\|o]`, `hasNoEffect` | — | ability predicates | `effect[0][t]=24` | Same structured `idGd` ability parameters as `/api/v2/search` across M1..M4 and echo. |

### Response & pagination options (`GET /api/v2/cards`)

| Parameter | Type | Example | Meaning |
| --- | --- | --- | --- |
| `limit` | `1..=200` | `limit=50` | Page size for `cards[]` — or for `families[]` when `withFamilies` is set (default `50`, max `200`). |
| `page` | `u32 >= 1` | `page=2` | 1-indexed direct page access via Roaring bitmap `select` (echoed in `iter.page`; `iter.cursor` omitted). **Mutually exclusive with `cursor`** (`400` if both are passed). |
| `cursor` | `u32` | `cursor=10516` | Without `sort`: resume paging strictly after `card_index` (`< total_bit_span`). With `sort`: 0-based offset into the sorted result set. Mutually exclusive with `page`; when set, `withFamilies` is ignored. |
| `withFamilies` | flag | `withFamilies` | Requires `cursor` omitted. Paginates **matching families** using `page` (default `1`) and `limit`: returns `families[]` (up to `limit` families) and `cards[]` containing one representative `CardV2` per returned family (`families[].reference`, in the same order). |
| `sort` | string | `sort=mainCost:desc` | Single-field sort (see [Sorting](#sorting); ignored when `withFamilies` is active). |
| `debug_bga_trigram` | flag | `debug_bga_trigram` | Include `debug_bga_trigram` on returned `CardV2` objects. |

### `GET /api/v2/cards` Response

#### Default (no `withFamilies`)

```json
{
  "iter": {
    "total": 51513,
    "cursor": 10516
  },
  "cards": [
    {
      "reference": "ALT_COREKS_B_AX_05_U_161",
      "name": { "en_US": "Ayxas, Repented Tyrant", "fr_FR": "Ayxas, Tyran Repenti" },
      "artist": "Artist Name",
      "artists": ["Artist Name"],
      "set": { "reference": "COREKS", "name": "Beyond the Gates - KS Edition", "code": "BTG" },
      "cardSubTypes": [{ "reference": "NOBLE", "name": { "en_US": "Noble", "fr_FR": "Noble" } }],
      "mainCost": 2,
      "recallCost": 3,
      "forestPower": 1,
      "mountainPower": 6,
      "oceanPower": 3,
      "faction": { "code": "AX", "name": "Axiom" },
      "mainEffect": { "en_US": "...", "fr_FR": "..." },
      "echoEffect": { "en_US": "...", "fr_FR": "..." },
      "collectorNumber": "BTG-011-U-161",
      "abilities": [
        {
          "kind": "main",
          "line": 1,
          "trigger": { "idGd": 1, "text": { "en_US": "{R}", "fr_FR": "{R}" } },
          "condition": { "idGd": 191, "text": { "en_US": "..." } },
          "output": { "idGd": 42, "text": { "en_US": "..." } }
        }
      ]
    }
  ]
}
```

`collectorNumber` is reconstructed from `set.code` + `collector_family_number` + `UniqueID` on both `--source cardsdata` and `--source json` builds (omitted only on legacy indexes built without `collector_family_number`).

#### With `withFamilies` (`cursor` omitted)

`families[]` is **paginated** by `page` (default `1`) and `limit` (default `50`, max `200`). `cards[]` contains the representative `CardV2` for each returned `families[]` entry (`families[].reference`) in matching order; `iter.total` reports total matching unique prints across all families.

| `families[]` field | Type | Description |
| --- | --- | --- |
| `familyId` | string | Positional family id (`{faction}_{number}`); adjacent `CORE` + `COREKS` spans are merged. |
| `count` | integer | Total matching unique prints in that family. |
| `reference` | string | First matching unique reference in the family (lowest `card_index`). |
| `name` | object | Localized character name (`locale -> string`). |

### `abilities` (structured effect lines on `CardV2`)

| Field | Type | Description |
| --- | --- | --- |
| `kind` | `"main"` \| `"echo"` | Main effect line or echo (support) line |
| `line` | integer | 1-based line position within `kind` (main: M1..M4 on Uniques, `1..=N` on non-Uniques; echo: always `1`) |
| `trigger` | `{ idGd, text }` \| `null` | `TRIGGER` element (`null` when absent) |
| `condition` | `{ idGd, text }` \| `null` | `CONDITION` element (`null` when absent) |
| `output` | `{ idGd, text }` \| `null` | `OUTPUT` element (`null` when absent) |

Populated with canonical `idGd`s on both Unique and non-Unique cards across `/api/v2/cards`, `/api/v2/search`, and `/api/v2/card/{reference}`; omitted when empty.

## `POST /api/v2/cards`

Identical contract to `GET /api/v2/cards`, reading `application/x-www-form-urlencoded` parameters from the request body instead of the query string (`413` if body exceeds `cards.max_post_payload_bytes`; `0` = 2 MiB default).

---

## `GET /api/v2/card/{reference}`

Look up a single **non-Unique or Unique** card by its exact `reference` (e.g. `ALT_CORE_B_LY_30_R1` or `ALT_COREKS_B_AX_05_U_161`), returning an **enriched `CardV2`** object at the JSON root.

- **Path**: `{reference}` — resolved first against `NonUniqueQueryIndex` (when loaded), then against `UniquesIndex`.
- **Query**: optional `debug_bga_trigram` (applies to Unique cards).
- **Enriched `CardV2` fields**: in addition to base `CardV2` fields (`reference`, `name`, `artist`, `artists`, `set`, `cardSubTypes`, costs/powers, `faction`, `mainEffect`, `echoEffect`, `collectorNumber`, `abilities`), single-card lookup always populates:
  - `rarity`: `{ "reference": "COMMON" | "RARE" | "EXALTED" | "UNIQUE", "name": "..." }`
  - `cardType`: `{ "reference": "CHARACTER" | "SPELL" | ..., "name": { "en_US": "...", ... } }`
  - `product`: `"B"`, `"A"`, or `"P"`
  - `isSerialized`: `boolean`
  - `isBanned`, `isErrated`, `isSuspended`: `boolean`
  - `permanent`, `reserve`: `u8` (present on Hero cards; omitted otherwise)
  - `legalFormats`: `string[]` (sorted IDs of configured `[formats]` where the card is legal; omitted when `[formats]` is disabled or the manifest is empty / failed to load)

| Status | Meaning |
| --- | --- |
| **200** | Enriched `CardV2` JSON object |
| **400** | Reference is not a known non-Unique print and does not match the Unique `ALT_<SET>_B_<faction>_<family>_U_<uid>` pattern |
| **404** | Valid Unique reference shape, but unknown family, `UniqueID` in padding, or unindexed slot |

---

## `GET /api/v2/family/{id}`

Return shared family metadata (`families.json`) together with paginated Unique print references and all non-Unique print references sharing `CardFamilyId = {id}`.

| Parameter | Location | Default / Range | Description |
| --- | --- | --- | --- |
| `id` | path | `i64` | CardsData `CardFamilyId` (e.g. `302`) |
| `page` | query | `1` (`>= 1`) | 1-indexed page number for `uniquePrints` |
| `limit` | query | `100` (`1..=500`) | Page size for `uniquePrints` (`nonUniquePrints` is always returned in full) |

```json
{
  "familyId": 302,
  "name": {
    "en_US": "Kelon Elemental",
    "fr_FR": "Élémentaire de Kélon"
  },
  "cardType": "CHARACTER",
  "subtypes": ["ELEMENTAL"],
  "uniquePrintTotal": 5000,
  "uniquePrints": [
    "ALT_CORE_B_AX_04_U_1",
    "ALT_CORE_B_AX_04_U_2"
  ],
  "nonUniquePrints": [
    "ALT_CORE_B_LY_04_C",
    "ALT_CORE_B_LY_04_R1",
    "ALT_CORE_B_AX_04_R2"
  ]
}
```

| Status | Meaning |
| --- | --- |
| **200** | Family object (`FamilyResponse`) |
| **400** | Non-integer `id`, `page == 0`, or `limit` outside `1..=500` |
| **404** | Family `{id}` not found in `families.json`, Unique catalog, or non-Unique index |

---

## `POST /api/v2/collection/{collection_id}`

Upload a named card collection into the server's in-memory `CollectionStore` (`mini_moka` cache; cleared on index hot-reload) for subsequent `collection=<collection_id>` filtering on `/api/v2/search`, `/api/v2/search/facets`, `/api/v2/cards`, and `/api/v2/effects/filtered`.

- **Path `{collection_id}`**: 4 to 36 ASCII characters (`A-Z`, `a-z`, `0-9`, `_`, `-`).
- **Body** (`text/plain`): newline-separated card references (blank lines and `#` comment lines ignored; must contain at least one reference). Accepts **mixed Unique and non-Unique references** (`ALT_CORE_B_AX_04_U_1` and `ALT_CORE_B_LY_30_R1` in the same list), stored internally as `CollectionBitmaps { unique, nonunique }`.
- **Strict all-or-nothing validation**: if any reference matches neither the Unique `Catalog` nor `NonUniqueCatalog`, the entire request fails with `400`.

Example:

```http
POST /api/v2/collection/player-42-owned
Content-Type: text/plain

# Mixed collection
ALT_CORE_B_AX_04_U_1
ALT_CORE_B_LY_30_R1
```

Response (`200 OK`):

```json
{
  "collection": "player-42-owned",
  "count": 2
}
```

| Status | Meaning |
| --- | --- |
| **200** | `{ collection, count }` (`count` = deduplicated Unique + non-Unique bit cardinality) |
| **400** | Invalid `collection_id`, empty reference list, or unknown/unparseable reference |
| **413** | Body exceeds `collections.max_post_payload_bytes` (`0` = 2 MiB default) |

*(When querying `collection=<id>` on search/cards endpoints, an unknown or evicted ID returns **`422 Unprocessable Entity`** with `{ "error": "collection_not_loaded", "collection": "<id>" }`, signaling the caller to `POST` the collection and retry.)*

---

## `GET /api/v2/artists`

No parameters. Returns all distinct searchable artist and studio names across loaded Unique and non-Unique cards, deduplicated and sorted case-insensitively (team credits are expanded into their individual/studio members via `artist_credits.json` or `artists.cardsdata_csv_dir`):

```json
{ "artists": ["Edward Cheekokseang", "Gamon Studio", "Seok Yeong", "Stephen Yeoh", "Zero Wen"] }
```

Card responses (`CardV2`) keep `artist` as the printed credit string and expose `artists` as its searchable member list (omitted when `artist` is empty).

---

## `GET /api/v2/effects` Response

Accepts optional `?kind=unified` or `?kind=all` (default — unified Unique + non-Unique catalog), `?kind=unique` (Unique-only catalog), or `?kind=nonunique` (non-Unique-only catalog). Pure parenthetical rules-reminder fragments are omitted, and trailing standalone reminders are stripped from `output` labels.

Responses include `Cache-Control: public, max-age=300` and a scope- and snapshot-specific quoted `ETag` (e.g. `"all-<built_at>-<sha256_prefix>"`). Clients sending a matching `If-None-Match` (exact, weak `W/...`, comma-separated list, or `*`) receive **`304 Not Modified`** with an empty body and the same `ETag` / `Cache-Control` headers.

Each item in `triggers`, `conditions`, and `output` includes `idGd`, `text`, `isEcho`, and `isMain`, plus optional fields omitted when `false`/empty: `spellOnly` (`true` when only `SPELL` non-Uniques carry the fragment), `cardTypes` (distinct card type references), and `duplicatedIdGd` (collapsed alias IDs).

```json
{
  "triggers": [
    { "idGd": 1, "text": { "en_US": "{R}", "fr_FR": "{R}" }, "isEcho": false, "isMain": true, "cardTypes": ["CHARACTER"] }
  ],
  "conditions": [
    { "idGd": 166, "text": { "en_US": "If you control two or more Plants other than me:" }, "isEcho": false, "isMain": true, "cardTypes": ["CHARACTER"] }
  ],
  "output": [
    { "idGd": 193, "text": { "en_US": "[AFTER_YOU]." }, "isEcho": false, "isMain": true, "cardTypes": ["CHARACTER"] }
  ]
}
```

---

## `GET` / `POST /api/v2/effects/filtered`

Per-combobox autocomplete narrowing (`POST` reads `application/x-www-form-urlencoded` body under `cards.max_post_payload_bytes`, matching `/api/v2/search`). Given the full active filter state (`/api/v2/search` or `/api/v2/cards` parameters, **including the group being edited**) plus `editing=<part>:<slot>`, returns the canonical `idGd`s for that box that co-occur on the same ability line and yield `>= 1` matching card.

| Parameter | Type / Encoding | Example | Meaning |
| --- | --- | --- | --- |
| `editing` | `<part>:<slot>` | `editing=trigger:0` | `part` is `trigger`, `condition`, or `output`; `slot` is a main-effect slot index (`0`, `1`, …) or `support` for the echo/support slot. |
| `kind` | `all` \| `unified` \| `unique` \| `nonunique` | `kind=unique` | Branch scope (defaults to `all`). |

Response (`200 OK`; `400` on invalid `editing` or wrong-type co-constraint `idGd`):

```json
{
  "editing": "trigger:0",
  "idGds": [1, 5, 24]
}
```

---

## `GET /healthz`

Liveness probe (`200 OK`):

```json
{ "message": "Hello World" }
```

---

## CORS Configuration

By default (`http.cors_allowed_origins = []`), the API responds with permissive CORS headers (`Access-Control-Allow-Origin: *`) for local development and public read compatibility.

To restrict browser origins in production (recommended when exposing `POST /api/v2/collection/{collection_id}`), configure an explicit allowlist via TOML or comma-separated environment variable (`HTTP__CORS_ALLOWED_ORIGINS="https://alteredcore.com,https://www.alteredcore.com"`):

- Origins must be `http://` or `https://` `scheme://host[:port]` values with no trailing slash, path, query, fragment, userinfo, or `*` wildcard (validated at startup).
- Requests from listed origins receive matching `Access-Control-Allow-Origin: <origin>`; non-listed origins omit `Access-Control-Allow-Origin` on both normal requests and `OPTIONS` preflight responses.
