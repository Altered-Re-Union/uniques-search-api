# Card API × alteredcore-website migration — plan et journal de décisions

**Status:** Phase 1 partiellement implémentée côté `uniques-search-api` (Actions 1 et 3 terminées ; Action 2 `LoreStories.csv` / `loreEntries` restante) ; Phases 2–7 d'intégration côté `alteredcore-website` à réaliser.

Contexte : remplacer partout l'usage de `cards.alteredcore.org` dans `alteredcore-website` par cette API de recherche (`uniques-search-api`). Chantier découpé en 7 priorités ; ce document couvre en détail la phase 1 et rappelle les phases suivantes.

## Roadmap complète, dans l'ordre de priorité donné

1. **Contenu de la réponse par carte** — ce que l'API doit renvoyer pour qu'un client (le renderer en particulier) n'ait plus besoin d'appeler `cards.alteredcore.org/api/cards/batch`. **→ Actions 1 (`status` + `legalFormats` sur les deux branches) et 3 (parité `CardV2` complète sur `SearchCard::NonUnique` et `GET /api/v2/card/{reference}`) implémentées ; reste uniquement l'Action 2 (`loreEntries` depuis `LoreStories.csv`).**
2. **À faire (côté `alteredcore-website`)** — Refondre la recherche d'**uniques** sur alteredcore-website pour utiliser la nouvelle API, adapter les filtres de l'interface aux nouvelles fonctionnalités, donner au renderer les infos en direct (pas de round-trip supplémentaire).
3. **À faire** — **Déployer** ce premier niveau — stocker la base de cartes (artefacts d'index) sur Scaleway, et automatiser un minimum leur production, pour pouvoir livrer au fur et à mesure.
4. **À faire (côté `alteredcore-website` / ownership)** — Alléger l'**API ownership** de sa logique de recherche (uniques possédées, alt-arts, filtres de collection) en la déléguant à cette API : transmettre la recherche avec un id de collection contenant l'id de version de la collection du joueur (ex. id du dernier event) ; créer un id de collection dédié pour la liste des alt-arts de base dédupliquées ; si la collection n'existe pas côté API de recherche, la créer puis relancer la recherche.
5. **À faire (côté `alteredcore-website`)** — Faire la même chose côté **recherche principale** (`cards.alteredcore.org` / "all cards").
6. **À faire (côté `alteredcore-website`)** — **Fusionner** les recherches digitale / all cards / uniques pour permettre des recherches croisées.
7. **À faire (côté `alteredcore-website`)** — Remplacer les **autres endroits** de l'appli où la recherche est utilisée.

## Findings — phase 1 (contenu de la réponse par carte)

### Le renderer supporte déjà l'injection de données — découverte clé
`altered-card-renderer-minified.js` (vendorisé dans
[`demo-ui/src/altered-card-renderer-minified.js`](../demo-ui/src/altered-card-renderer-minified.js),
et chargé en CDN **non versionné** (`@main`) depuis `PolluxTroy0/Altered-Card-Renderer` sur
alteredcore-website) est **la même librairie** dans les deux cas, avec deux modes d'usage :

- `<altered-card ref locale>` (custom element déclaratif, utilisé aujourd'hui partout sur le site) :
  auto-fetch par défaut via `cardApiUrl` (template pointant sur `cards.alteredcore.org`), overridable
  (`embeddedConfig.cardApiUrl`, attribut `data-proxy`).
- `window.AlteredRender.mountFromApi(el, json, fieldMap?)` (impératif, déjà utilisé par demo-ui,
  voir [`AlteredCardSlot.tsx`](../demo-ui/src/components/AlteredCardSlot.tsx) /
  [`cardToAlteredApiJson.ts`](../demo-ui/src/api/cardToAlteredApiJson.ts)) : zéro fetch caché, on lui
  donne le JSON directement.

**Décision retenue** : migrer tous les points d'affichage du site vers `mountFromApi` avec les
données déjà en main depuis la recherche — élimine `/api/cards/batch` complètement (et l'auto-fetch
caché du custom element), pas juste un contournement de config.

### Champs réellement lus par le renderer (tous types de carte)
Désobfusqué depuis le minifié : `reference`, `name`, `forge.lang`/`forge.collection`,
`cardRarity.reference` (fallback `rarity.reference` puis `cardGroup.rarity.reference`),
`cardType.reference` (choix du gabarit : TOKEN/HERO/PERMANENT/EXPEDITION_PERMANENT/SPELL/
CHARACTER...), `cardSubTypes[].reference`, `set.reference`/`set.code`,
`mainCost`/`recallCost`/3 powers, `mainEffect`/`echoEffect` (présence + longueur du texte influence
le gabarit), `artists[0].name`, `collectorNumberFormatedId`. Comme `mountFromApi` accepte un
`fieldMap`, pas obligé de matcher ces noms exacts.

### `/api/cards/batch` sur alteredcore-website — 2 appelants seulement
Champs réellement lus en aval, tous appelants confondus : `reference, name, faction.code,
rarity.reference, set.reference`. Rien d'autre n'est jamais lu (favoris, noms de decks tournoi).
`CardV2` couvre déjà largement ce besoin.

### État des écarts identifiés sur `CardV2`
- `rarity` / `cardType` / `product` / `isSerialized` : **implémenté** (`enrich_unique_card_v2` et `nonunique_card_v2` dans [`uniques-http-api/src/index/query/cards.rs`](../uniques-http-api/src/index/query/cards.rs) renseignent explicitement ces champs sur `GET /api/v2/card/{reference}` et `GET`/`POST /api/v2/search`).
- `isBanned` / `isErrated` / `isSuspended` : **implémenté** (indexés dans `status/{banned,errated,suspended}.roar` pour les deux branches et sérialisés dans [`CardV2`](../uniques-http-api/src/http/api/cards/models.rs)).
- `cardRulings` : **aucune donnée nulle part dans CardsData** (aucun CSV, aucune colonne). Reste hors scope tant qu'aucune source n'apparaît ; dégrade déjà gracieusement côté site (`adaptUniqueCard()` laisse le champ absent, le rendu le tolère).
- `loreEntries` : **restant à implémenter** — donnée réelle disponible dans `CardsData` (`data/csv/LoreStories.csv`, 1038 lignes) :
  - **un-à-plusieurs par famille** (jusqu'à 9 entrées pour une même `CardFamilyId`) → un tableau, pas un objet.
  - texte **en/fr uniquement** (`FlavorText_en/fr`, `Inspiration_en/fr`, `Story_en/fr`, `Narrator`, `Name`, `Date`) — pas le pattern 5-locales (`en_US`/`fr_FR`/`de_DE`/`es_ES`/`it_IT`) utilisé ailleurs dans l'index.
  - 985/1038 lignes liées via `CardFamilyId` directement ; 53 lignes restantes n'ont qu'un `UnresolvedCardReference` au format non standard (ne matche pas `index_core::path::parse_card_reference`) — à ignorer silencieusement en v1.

### Légalité de formats ("legal in / not legal in")
Site actuel (`plugins/core-altered-cards/pages/card.php` sur alteredcore-website) : deux mécanismes distincts.
- **Formats "statiques"** : calculés côté client depuis `isBanned`/`isSuspended`/rareté/`isUnique` (`isFormatStaticLegal()`).
- **Formats "dynamiques"** (allowlist/exclude-list arbitraire, ex. `frontier` ou [`formats/living-legend.json`](../formats/living-legend.json)) : résolus directement côté serveur par [`FormatIndex`](../uniques-http-api/src/formats/loader.rs).

**Implémenté côté API** (voir [`docs/architecture.md`](architecture.md)) :
- `FormatIndex` couvre désormais **les deux branches** (unique et non-unique), y compris la sémantique d'allowlist unique-only pour `frontier` (`is_unique_only_include()`).
- `isBanned` / `isErrated` / `isSuspended` et `legalFormats: string[]` (omis si `[formats]` n'est pas configuré) sont exposés sur `GET /api/v2/card/{reference}` (uniques et non-uniques) ainsi que sur `/api/v2/search` (`hydrate_unique` / `hydrate_nonunique`).

### Parité non-unique (onglet "all cards" et alt-arts)
**Implémenté** : `SearchCard::NonUnique` (`/api/v2/search`, voir [`uniques-http-api/src/http/api/search.rs`](../uniques-http-api/src/http/api/search.rs)) et `GET /api/v2/card/{reference}` renvoient tous deux un `CardV2` complet (`name`, `artist`, `artists`, `set`, `cardSubTypes`, `cardType`, `rarity`, `product`, `isSerialized`, `collectorNumber`, `mainEffect`, `echoEffect`, `abilities`, `permanent`, `reserve`, `isBanned`, `isErrated`, `isSuspended`, `legalFormats`) assemblé depuis `nonunique/prints.json`, `families.json`, `card_types.json` et `FormatIndex`.

## Statut des actions

- [x] **Action 1 — Status & `legalFormats` (terminé)** : `isBanned`/`isErrated`/`isSuspended` + `legalFormats: string[]` ajoutés sur `CardV2`, avec `FormatIndex` étendu aux branches unique et non-unique (incluant la règle `frontier` unique-only include) et résolution des références non-uniques sur `GET /api/v2/card/{reference}`.
- [ ] **Action 2 — Ingestion du lore (`LoreStories.csv` / `loreEntries`, restant)** : nouveau lecteur CSV dans [`index-core/src/cardsdata.rs`](../index-core/src/cardsdata.rs) (ou référentiel dédié), stockage au niveau famille (`CardFamilyId`), sérialisé sur l'endpoint carte unitaire `GET /api/v2/card/{reference}` (skip silencieux des lignes `UnresolvedCardReference` non résolues).
- [x] **Action 3 — Parité `CardV2` sur `SearchCard::NonUnique` (terminé)** : `nonunique/prints.json` (`NonUniquePrintMeta`) + `nonunique_card_v2` exposent l'intégralité des métadonnées, effets localisés, `abilities` structurées, coûts/capacités Hero (`permanent`/`reserve`), statuts et `legalFormats`.
- [ ] **Phases 2–7 — Intégration côté `alteredcore-website` (restant)** : bascule recherche uniques, déploiement Scaleway + automatisation d'index, délégation recherche ownership via `POST /api/v2/collection/{id}`, recherche principale "all cards", recherche croisée unifiée, et nettoyage des derniers appelants.

## Notes annexes (observations utiles, pas des décisions)
- alteredcore-website charge le renderer depuis un CDN non versionné (`@main`) — risque de rupture silencieuse en amont, indépendant de cette migration mais à garder en tête.
- `POST /api/v2/collection/{id}` est en cache mémoire uniquement (`mini_moka`, TTL/idle configurable via `CollectionsSettings`) et accepte désormais des listes mixtes de références uniques et non-uniques (`CollectionBitmaps { unique, nonunique }`). Le flux "si absente (`422 collection_not_loaded`), créer puis relancer" prévu en phase 4 s'appuie directement dessus.
- alteredcore-website a déjà un chemin `UNIQUES_API_URL` partiellement câblé pour l'onglet uniques (`card-search.js`, `card.php`, `deckbuilder.php`) — `AlteredCard.uniquesApiBase` et `adaptUniqueCard()` servent de point d'entrée direct pour la phase 2.
