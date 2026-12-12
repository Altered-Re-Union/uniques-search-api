use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context;
use axum::body::Bytes;
use index_core::effect_text::{
    is_pure_reminder_translations, strip_trailing_reminder, EffectElementType, TranslationText,
};
use index_core::idgd_catalog::{IdGdCatalog, IdGdCatalogEntry};
use index_core::nonunique::NonUniqueIdGdEntry;

use super::models::{EffectPartWithRegion, EffectsListResponse};

/// Build the effects list from `idgd_catalog.json` entries (uniques only).
pub fn build_effects_list(catalog: &IdGdCatalog) -> EffectsListResponse {
    build_unified_effects_list(catalog, None, None)
}

/// Build the effects list containing only fragments present in `nonunique/idgd_catalog.json`
/// (canonicalized through `unique_catalog`'s alias map).
pub fn build_nonunique_effects_list(
    unique_catalog: &IdGdCatalog,
    nonunique_entries: &[NonUniqueIdGdEntry],
    nu_card_types_by_raw_id: Option<&BTreeMap<u32, Vec<String>>>,
) -> EffectsListResponse {
    let mut triggers: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();
    let mut conditions: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();
    let mut output: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();

    merge_nonunique_entries(
        unique_catalog,
        nonunique_entries,
        nu_card_types_by_raw_id,
        &mut triggers,
        &mut conditions,
        &mut output,
    );

    EffectsListResponse {
        triggers: triggers.into_values().collect(),
        conditions: conditions.into_values().collect(),
        output: output.into_values().collect(),
    }
}

/// Build the unified effects list merging unique `idgd_catalog.json` with optional non-unique
/// `nonunique/idgd_catalog.json` entries. Shared canonical `idGd`s merge `is_main`/`is_echo`
/// region flags and `card_types`; non-unique-only `idGd`s are appended and sorted by `id_gd`.
///
/// `nu_card_types_by_raw_id` provides bitmap-derived card types for prebuilt indexes whose
/// `nonunique/idgd_catalog.json` does not yet persist `card_types`.
pub fn build_unified_effects_list(
    unique_catalog: &IdGdCatalog,
    nonunique_entries: Option<&[NonUniqueIdGdEntry]>,
    nu_card_types_by_raw_id: Option<&BTreeMap<u32, Vec<String>>>,
) -> EffectsListResponse {
    let mut triggers: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();
    let mut conditions: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();
    let mut output: BTreeMap<u32, EffectPartWithRegion> = BTreeMap::new();

    for entry in &unique_catalog.entries {
        if is_pure_reminder_translations(&entry.translations) {
            continue;
        }
        let Some(kind) = EffectElementType::parse(&entry.element_type) else {
            continue;
        };
        let target = bucket_mut(kind, &mut triggers, &mut conditions, &mut output);
        target.insert(entry.id_gd, effect_part_with_region(entry, kind));
    }

    if let Some(nu_entries) = nonunique_entries {
        merge_nonunique_entries(
            unique_catalog,
            nu_entries,
            nu_card_types_by_raw_id,
            &mut triggers,
            &mut conditions,
            &mut output,
        );
    }

    EffectsListResponse {
        triggers: triggers.into_values().collect(),
        conditions: conditions.into_values().collect(),
        output: output.into_values().collect(),
    }
}

fn bucket_mut<'a>(
    kind: EffectElementType,
    triggers: &'a mut BTreeMap<u32, EffectPartWithRegion>,
    conditions: &'a mut BTreeMap<u32, EffectPartWithRegion>,
    output: &'a mut BTreeMap<u32, EffectPartWithRegion>,
) -> &'a mut BTreeMap<u32, EffectPartWithRegion> {
    match kind {
        EffectElementType::Trigger => triggers,
        EffectElementType::Condition => conditions,
        EffectElementType::Output => output,
    }
}

fn merge_nonunique_entries(
    unique_catalog: &IdGdCatalog,
    nu_entries: &[NonUniqueIdGdEntry],
    nu_card_types_by_raw_id: Option<&BTreeMap<u32, Vec<String>>>,
    triggers: &mut BTreeMap<u32, EffectPartWithRegion>,
    conditions: &mut BTreeMap<u32, EffectPartWithRegion>,
    output: &mut BTreeMap<u32, EffectPartWithRegion>,
) {
    let aliases = index_core::idgd_collapse::IdGdAliasMap::from_catalog(unique_catalog);
    let unique_by_id: BTreeMap<u32, &IdGdCatalogEntry> = unique_catalog
        .entries
        .iter()
        .map(|e| (e.id_gd, e))
        .collect();
    for entry in nu_entries {
        if is_pure_reminder_translations(&entry.translations) {
            continue;
        }
        let Some(kind) = EffectElementType::parse(&entry.element_type) else {
            continue;
        };
        let canon_id = aliases.resolve(entry.id_gd);
        let target = bucket_mut(kind, triggers, conditions, output);
        let entry_types: Vec<String> = if !entry.card_types.is_empty() {
            entry.card_types.clone()
        } else if let Some(derived) = nu_card_types_by_raw_id.and_then(|m| m.get(&entry.id_gd)) {
            derived.clone()
        } else {
            Vec::new()
        };
        let entry_spell_only = if !entry.card_types.is_empty() || entry.spell_only {
            entry.spell_only
        } else {
            entry_types.len() == 1 && entry_types[0] == "SPELL"
        };
        if let Some(existing) = target.get_mut(&canon_id) {
            existing.is_main |= entry.is_main;
            existing.is_echo |= entry.is_echo;
            existing.spell_only &= entry_spell_only;
            merge_card_types(&mut existing.card_types, &entry_types);
        } else {
            let mut card_types = Vec::new();
            merge_card_types(&mut card_types, &entry_types);
            let mut translations = clean_translations(&entry.translations, kind);
            // `nonunique/idgd_catalog.json` omits `"[]"` empty sentinels (e.g. idGd 23 / 191 for
            // NO_TRIGGER / NO_CONDITION). When querying `?kind=nonunique`, fall back to the
            // unique catalog's sentinel translations so all three `kind=` scopes expose identical
            // `raw === "[]"` contract for UI consumers.
            if translations.is_empty() {
                if let Some(u_entry) = unique_by_id.get(&canon_id) {
                    translations = clean_translations(&u_entry.translations, kind);
                }
            }
            let duplicated_id_gd = unique_by_id
                .get(&canon_id)
                .map(|e| e.duplicated_id_gd.clone())
                .unwrap_or_default();
            target.insert(
                canon_id,
                EffectPartWithRegion {
                    id_gd: canon_id,
                    text: translations,
                    is_echo: entry.is_echo,
                    is_main: entry.is_main,
                    duplicated_id_gd,
                    spell_only: entry_spell_only,
                    card_types,
                },
            );
        }
    }
}

fn merge_card_types(dst: &mut Vec<String>, extra: &[String]) {
    if extra.is_empty() {
        return;
    }
    let mut set: BTreeSet<String> = dst.iter().cloned().collect();
    for ct in extra {
        if !ct.is_empty() {
            set.insert(ct.clone());
        }
    }
    *dst = set.into_iter().collect();
}

/// Serialize [`EffectsListResponse`] once at startup for a static endpoint body.
pub fn serialize_effects_list(response: &EffectsListResponse) -> anyhow::Result<Bytes> {
    let bytes = serde_json::to_vec(response).context("serialize effects list")?;
    Ok(Bytes::from(bytes))
}

fn clean_translations<T: TranslationText>(
    translations: &BTreeMap<String, T>,
    kind: EffectElementType,
) -> BTreeMap<String, String> {
    translations
        .iter()
        .map(|(locale, t)| {
            let text = t.as_str();
            let cleaned = if kind == EffectElementType::Output {
                strip_trailing_reminder(text)
            } else {
                text.trim()
            };
            (locale.clone(), cleaned.to_string())
        })
        .collect()
}

fn effect_part_with_region(
    entry: &IdGdCatalogEntry,
    kind: EffectElementType,
) -> EffectPartWithRegion {
    EffectPartWithRegion {
        id_gd: entry.id_gd,
        text: clean_translations(&entry.translations, kind),
        is_echo: entry.is_echo,
        is_main: entry.is_main,
        duplicated_id_gd: entry.duplicated_id_gd.clone(),
        spell_only: false,
        // Every unique card in Altered is a Character.
        card_types: vec!["CHARACTER".to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_core::card::LocaleText;
    use index_core::idgd_catalog::IdGdCatalogEntry;

    fn locale_text(locale: &str, text: &str) -> LocaleText {
        LocaleText {
            locale: locale.to_string(),
            text: text.to_string(),
        }
    }

    fn entry(
        id_gd: u32,
        element_type: &str,
        en: &str,
        is_main: bool,
        is_echo: bool,
    ) -> IdGdCatalogEntry {
        IdGdCatalogEntry {
            id_gd,
            card_count: 1,
            bitmap_bytes: 1,
            bitmap_file: format!("{id_gd}.roar"),
            element_type: element_type.to_string(),
            translations: BTreeMap::from([(
                "en_US".to_string(),
                locale_text("en_US", en),
            )]),
            m1: None,
            m2: None,
            m3: None,
            m4: None,
            ec: None,
            is_main,
            is_echo,
            duplicated_id_gd: Vec::new(),
        }
    }

    #[test]
    fn build_groups_by_element_type_and_sorts_by_id() {
        let catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![
                entry(10, "OUTPUT", "out", false, false),
                entry(3, "TRIGGER", "tri", true, false),
                entry(7, "CONDITION", "cond", true, true),
            ],
        };

        let list = build_effects_list(&catalog);
        assert_eq!(list.triggers.len(), 1);
        assert_eq!(list.triggers[0].id_gd, 3);
        assert_eq!(list.triggers[0].text.get("en_US").map(String::as_str), Some("tri"));
        assert!(list.triggers[0].is_main);
        assert!(!list.triggers[0].is_echo);

        assert_eq!(list.conditions[0].id_gd, 7);
        assert!(list.conditions[0].is_echo);

        assert_eq!(list.output[0].id_gd, 10);
        assert_eq!(list.output.len(), 1);
    }

    #[test]
    fn serialized_body_is_stable_json() {
        let catalog = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![entry(1, "TRIGGER", "{R}", true, false)],
        };
        let list = build_effects_list(&catalog);
        let body = serialize_effects_list(&list).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["triggers"][0]["idGd"], 1);
        assert_eq!(value["triggers"][0]["text"]["en_US"], "{R}");
        assert_eq!(value["triggers"][0]["isMain"], true);
        assert_eq!(value["triggers"][0]["cardTypes"], serde_json::json!(["CHARACTER"]));
        assert_eq!(value["conditions"].as_array().unwrap().len(), 0);
        assert_eq!(value["output"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn unified_list_merges_card_types_across_unique_and_nonunique_with_bitmap_fallback() {
        let unique = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![entry(10, "OUTPUT", "shared out", true, false)],
        };
        let nu = vec![
            NonUniqueIdGdEntry {
                id_gd: 10,
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([("en_US".to_string(), "shared out".to_string())]),
                is_main: true,
                is_echo: false,
                main_lines: vec![1],
                spell_only: true,
                card_types: vec!["SPELL".to_string()],
            },
            NonUniqueIdGdEntry {
                id_gd: 20,
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([("en_US".to_string(), "spell only".to_string())]),
                is_main: true,
                is_echo: false,
                main_lines: vec![1],
                spell_only: true,
                card_types: Vec::new(), // simulates prebuilt index lacking persisted card_types
            },
            NonUniqueIdGdEntry {
                id_gd: 30,
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([("en_US".to_string(), "landmark only".to_string())]),
                is_main: true,
                is_echo: false,
                main_lines: vec![1],
                spell_only: false,
                card_types: Vec::new(),
            },
        ];
        let fallback = BTreeMap::from([
            (20, vec!["SPELL".to_string()]),
            (30, vec!["LANDMARK_PERMANENT".to_string()]),
        ]);

        let list = build_unified_effects_list(&unique, Some(&nu), Some(&fallback));
        assert_eq!(list.output.len(), 3);
        assert_eq!(list.output[0].id_gd, 10);
        assert_eq!(list.output[0].card_types, vec!["CHARACTER", "SPELL"]);
        assert!(!list.output[0].spell_only);

        assert_eq!(list.output[1].id_gd, 20);
        assert_eq!(list.output[1].card_types, vec!["SPELL"]);
        assert!(list.output[1].spell_only);

        assert_eq!(list.output[2].id_gd, 30);
        assert_eq!(list.output[2].card_types, vec!["LANDMARK_PERMANENT"]);
        assert!(!list.output[2].spell_only);
    }

    #[test]
    fn unified_list_filters_pure_reminders_strips_trailing_and_derives_legacy_spell_only() {
        let unique = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![
                entry(10, "OUTPUT", "(Reminder only.)", true, false),
                entry(11, "OUTPUT", "Draw a card. (Then discard it.)", true, false),
            ],
        };
        let nu = vec![
            NonUniqueIdGdEntry {
                id_gd: 20,
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([("en_US".to_string(), "(Support reminder.)".to_string())]),
                is_main: false,
                is_echo: true,
                main_lines: Vec::new(),
                spell_only: false,
                card_types: Vec::new(),
            },
            NonUniqueIdGdEntry {
                id_gd: 21,
                element_type: "OUTPUT".to_string(),
                translations: BTreeMap::from([("en_US".to_string(), "Play a spell. (Ignore costs.)".to_string())]),
                is_main: true,
                is_echo: false,
                main_lines: vec![1],
                spell_only: false, // legacy prebuilt catalog missing spell_only + card_types
                card_types: Vec::new(),
            },
        ];
        let fallback = BTreeMap::from([(21, vec!["SPELL".to_string()])]);

        let list = build_unified_effects_list(&unique, Some(&nu), Some(&fallback));
        assert_eq!(list.output.len(), 2);
        assert_eq!(list.output[0].id_gd, 11);
        assert_eq!(list.output[0].text.get("en_US").map(String::as_str), Some("Draw a card."));
        assert_eq!(list.output[1].id_gd, 21);
        assert_eq!(list.output[1].text.get("en_US").map(String::as_str), Some("Play a spell."));
        assert!(list.output[1].spell_only);
    }

    #[test]
    fn nonunique_list_preserves_duplicated_id_gd_for_collapsed_aliases() {
        let mut canonical = entry(3, "OUTPUT", "[AFTER_YOU].", true, false);
        canonical.duplicated_id_gd = vec![95, 195];
        let unique = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![canonical],
        };
        let nu = vec![NonUniqueIdGdEntry {
            id_gd: 95,
            element_type: "OUTPUT".to_string(),
            translations: BTreeMap::from([("en_US".to_string(), "[AFTER_YOU].".to_string())]),
            is_main: true,
            is_echo: false,
            main_lines: vec![1],
            spell_only: false,
            card_types: vec!["CHARACTER".to_string()],
        }];

        let list = build_nonunique_effects_list(&unique, &nu, None);
        assert_eq!(list.output.len(), 1);
        assert_eq!(list.output[0].id_gd, 3);
        assert_eq!(list.output[0].duplicated_id_gd, vec![95, 195]);
    }

    #[test]
    fn nonunique_list_falls_back_to_unique_empty_sentinel_text() {
        let unique = IdGdCatalog {
            set: "TEST".to_string(),
            entries: vec![entry(191, "CONDITION", "[]", true, true)],
        };
        let nu = vec![NonUniqueIdGdEntry {
            id_gd: 191,
            element_type: "CONDITION".to_string(),
            translations: BTreeMap::new(),
            is_main: true,
            is_echo: false,
            main_lines: vec![1],
            spell_only: false,
            card_types: vec!["CHARACTER".to_string()],
        }];
        let list = build_nonunique_effects_list(&unique, &nu, None);
        assert_eq!(list.conditions.len(), 1);
        assert_eq!(
            list.conditions[0].text.get("en_US").map(String::as_str),
            Some("[]")
        );
    }
}
