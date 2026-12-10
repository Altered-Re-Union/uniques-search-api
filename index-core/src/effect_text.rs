//! Shared card effect-text & keyword semantics used across both the build-time non-unique
//! indexer (`index_core::nonunique`) and the runtime server (`uniques-http-api`).
//!
//! Centralizes bracket-token `[KEYWORD]` parsing, keyword canonicalization, localized display
//! expansion, and rules-reminder detection/stripping so unique and non-unique cards never drift.

use std::collections::{BTreeMap, BTreeSet};

use crate::card::LocaleText;

/// Canonical fragment role (`TRIGGER`, `CONDITION`, `OUTPUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectElementType {
    Trigger,
    Condition,
    Output,
}

impl EffectElementType {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "TRIGGER" => Some(Self::Trigger),
            "CONDITION" => Some(Self::Condition),
            "OUTPUT" => Some(Self::Output),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trigger => "TRIGGER",
            Self::Condition => "CONDITION",
            Self::Output => "OUTPUT",
        }
    }
}

/// Shared string view over localized fragment maps (`BTreeMap<String, String>` and
/// `BTreeMap<String, LocaleText>`).
pub trait TranslationText {
    fn as_str(&self) -> &str;
}

impl TranslationText for String {
    fn as_str(&self) -> &str {
        self.as_str()
    }
}

impl TranslationText for LocaleText {
    fn as_str(&self) -> &str {
        self.text.as_str()
    }
}

/// True when `text` starts with a Rules 5.0 support trigger symbol (`{D}` Discard from Reserve
/// or `{I}` Passive/Reaction Support, optionally wrapped in `#...#` gold markup).
pub fn starts_with_support_symbol(text: &str) -> bool {
    let s = text.trim_start();
    s.starts_with("{D}")
        || s.starts_with("#{D}")
        || s.starts_with("{I}")
        || s.starts_with("#{I}")
}

/// True when the `en_US` translation (or the first available locale when `en_US` is absent) is a
/// pure parenthetical rules-reminder fragment.
pub fn is_pure_reminder_translations<T: TranslationText>(
    translations: &BTreeMap<String, T>,
) -> bool {
    translations
        .get("en_US")
        .or_else(|| translations.values().next())
        .is_some_and(|t| is_pure_reminder_text(t.as_str()))
}

/// Canonicalize a keyword reference or bracket token (e.g. `FLEETING_CHAR` -> `FLEETING`,
/// `AFTER YOU` -> `AFTER_YOU`, `TOUGH 1` -> `TOUGH`, `RESUPPLY_INF` -> `RESUPPLY`).
/// Returns `None` for empty strings and invisible marker tokens (`BB`).
pub fn canonical_keyword(raw: &str) -> Option<String> {
    let k = raw.trim().replace(' ', "_").to_ascii_uppercase();
    if k.is_empty() || k == "BB" {
        return None;
    }
    let mapped = match k.as_str() {
        s if s.starts_with("ANCHORED") => "ANCHORED",
        s if s.starts_with("ASLEEP") => "ASLEEP",
        s if s.starts_with("ASCEND") || s == "DUE_TO_ASCENSION" => "ASCEND",
        s if s.starts_with("AUGMENT") => "AUGMENT",
        s if s.starts_with("BOOSTED") => "BOOSTED",
        s if s.starts_with("COMPLETED") => "COMPLETED",
        s if s.starts_with("COOLDOWN") => "COOLDOWN",
        s if s.starts_with("DEFENDER") => "DEFENDER",
        s if s.starts_with("ETERNAL") => "ETERNAL",
        s if s.starts_with("FLEETING") => "FLEETING",
        s if s.starts_with("GIGANTIC") => "GIGANTIC",
        s if s.starts_with("RESUPPL") || s.starts_with("EXHAUSTED_RESUPPL") => "RESUPPLY",
        s if s.starts_with("SABOTAGE") => "SABOTAGE",
        s if s.starts_with("SCOUT") => "SCOUT",
        s if s.starts_with("SEASONED") => "SEASONED",
        s if s.starts_with("TOUGH") => "TOUGH",
        other => other,
    };
    Some(mapped.to_string())
}

/// True when `token` inside `[...]` looks like an Altered keyword code (uppercase ASCII letters,
/// digits, underscores, or internal spaces such as `AFTER YOU` / `TOUGH 1`).
pub fn is_keyword_token(token: &str) -> bool {
    let trimmed = token.trim();
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b' ')
        && trimmed.bytes().any(|b| b.is_ascii_uppercase())
}

/// Iterate over every raw `[TOKEN]` substring inside `text` that satisfies [`is_keyword_token`].
pub fn extract_bracket_tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            break;
        };
        let token = &after[..close];
        if is_keyword_token(token) {
            out.push(token);
        }
        rest = &after[close + 1..];
    }
    out
}

/// Extract all canonical keyword codes referenced via `[KEYWORD]` tokens in `text`.
///
/// Skips `"ECHO"`, which is reserved as the synthetic support/echo-ability keyword (derived from
/// `Slot=ECHO_EFFECT` / `{D}` / `EffectLine::Ec`) so signature-token mentions like `[ECHO]` in a
/// main effect do not falsely classify the card as having a support ability.
pub fn extract_canonical_keywords(text: &str, out: &mut BTreeSet<String>) {
    for token in extract_bracket_tokens(text) {
        if let Some(canon) = canonical_keyword(token) {
            if canon != "ECHO" {
                out.insert(canon);
            }
        }
    }
}

/// Extract a trailing numeric or `X` parameter suffix from a normalized uppercase keyword key
/// (e.g. `TOUGH_PER_P_1` -> `Some("1")`, `TOUGH_FS_X` -> `Some("X")`).
fn trailing_keyword_param(norm: &str) -> Option<&str> {
    let (_, last) = norm.rsplit_once('_')?;
    let is_param = !last.is_empty()
        && (last == "X" || last.bytes().all(|b| b.is_ascii_digit()));
    is_param.then_some(last)
}

/// Look up localized keyword translations for raw bracket token `key` (`TOUGH_PER_P_1`, `AFTER YOU`,
/// `DEFENDER_TKN_P`, etc.), falling back from exact match to canonical base + trailing digit/X
/// (`TOUGH_1`) or bare canonical base (`DEFENDER`, returning the trailing param to append when
/// present so e.g. `SCOUT_5` renders as `Scout 5`).
pub fn resolve_keyword_translations<'a>(
    key: &'a str,
    keywords: &'a BTreeMap<String, BTreeMap<String, String>>,
) -> Option<(&'a BTreeMap<String, String>, Option<String>)> {
    let norm = key.trim().replace(' ', "_").to_ascii_uppercase();
    if norm.is_empty() || norm == "BB" {
        return None;
    }
    if let Some(exact) = keywords.get(key).or_else(|| keywords.get(norm.as_str())) {
        return Some((exact, None));
    }
    let canon = canonical_keyword(&norm)?;
    if let Some(param) = trailing_keyword_param(&norm) {
        let with_param = format!("{canon}_{param}");
        if let Some(by_loc) = keywords.get(with_param.as_str()) {
            return Some((by_loc, None));
        }
        if let Some(by_loc) = keywords.get(canon.as_str()) {
            return Some((by_loc, Some(param.to_string())));
        }
    } else if canon != norm {
        if let Some(by_loc) = keywords.get(canon.as_str()) {
            return Some((by_loc, None));
        }
    }
    None
}

fn lookup_nonempty<'a>(
    keywords: &'a BTreeMap<String, BTreeMap<String, String>>,
    key: &str,
    locale: &str,
) -> Option<&'a str> {
    keywords
        .get(key)
        .and_then(|by_loc| by_loc.get(locale))
        .map(String::as_str)
        .filter(|s| !s.is_empty())
}

fn resolve_keyword_display_for_locale<'a>(
    key: &str,
    norm: &str,
    locale: &str,
    keywords: &'a BTreeMap<String, BTreeMap<String, String>>,
) -> Option<(&'a str, Option<String>)> {
    if let Some(disp) = lookup_nonempty(keywords, key, locale)
        .or_else(|| lookup_nonempty(keywords, norm, locale))
    {
        return Some((disp, None));
    }
    let canon = canonical_keyword(norm)?;
    if let Some(param) = trailing_keyword_param(norm) {
        let with_param = format!("{canon}_{param}");
        if let Some(disp) = lookup_nonempty(keywords, &with_param, locale) {
            return Some((disp, None));
        }
        if let Some(disp) = lookup_nonempty(keywords, &canon, locale) {
            return Some((disp, Some(param.to_string())));
        }
    } else if canon != norm {
        if let Some(disp) = lookup_nonempty(keywords, &canon, locale) {
            return Some((disp, None));
        }
    }
    None
}

/// Resolve a keyword display string for `locale`, falling back from exact key to canonical base
/// (`{canon}_{param}` / `{canon}`) **in `locale`** before falling back to `en_US`.
pub fn resolve_keyword_display<'a>(
    key: &str,
    locale: &str,
    keywords: &'a BTreeMap<String, BTreeMap<String, String>>,
) -> Option<(&'a str, Option<String>)> {
    let norm = key.trim().replace(' ', "_").to_ascii_uppercase();
    if norm.is_empty() || norm == "BB" {
        return None;
    }
    if let Some(found) = resolve_keyword_display_for_locale(key, &norm, locale, keywords) {
        return Some(found);
    }
    if locale != "en_US" {
        return resolve_keyword_display_for_locale(key, &norm, "en_US", keywords);
    }
    None
}

fn expand_keyword_tokens_inner(
    text: &str,
    locale: &str,
    keywords: &BTreeMap<String, BTreeMap<String, String>>,
    wrap_brackets: bool,
) -> String {
    if !text.contains('[') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let prefix = &rest[..open];
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            out.push_str(rest);
            return out;
        };
        let key = &after[..close];
        if is_keyword_token(key) {
            let clean_prefix = prefix.strip_suffix('$').unwrap_or(prefix);
            out.push_str(clean_prefix);
            let norm = key.trim().replace(' ', "_");
            if let Some((disp, append_param)) = resolve_keyword_display(key, locale, keywords) {
                if wrap_brackets {
                    out.push('[');
                }
                out.push_str(disp);
                if let Some(param) = append_param {
                    out.push(' ');
                    out.push_str(&param);
                }
                if wrap_brackets {
                    out.push(']');
                }
            } else if norm != "BB" {
                out.push('[');
                out.push_str(key);
                out.push(']');
            }
        } else {
            out.push_str(prefix);
            out.push('[');
            out.push_str(key);
            out.push(']');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Replace `[KEYWORD]` / `$[KEYWORD]` markers in `text` with their plain localized display text
/// from `keywords` (trying exact and canonical base in `locale` before falling back to `en_US`,
/// dropping invisible `[BB]` / `$[BB]`, and preserving unknown tokens). Used for search indexing.
pub fn expand_keyword_tokens(
    text: &str,
    locale: &str,
    keywords: &BTreeMap<String, BTreeMap<String, String>>,
) -> String {
    expand_keyword_tokens_inner(text, locale, keywords, false)
}

/// Same as [`expand_keyword_tokens`], but keeps brackets around resolved localized keyword names
/// (`[FLEETING]` -> `[Fugace]`, matching `CardApi` `EffectText.Render` and Angular `card-text.ts`
/// bolding). Used for user-facing card effect text (`mainEffect` / `echoEffect`).
pub fn expand_keyword_tokens_bracketed(
    text: &str,
    locale: &str,
    keywords: &BTreeMap<String, BTreeMap<String, String>>,
) -> String {
    expand_keyword_tokens_inner(text, locale, keywords, true)
}

/// True when an effect fragment string represents the empty sentinel (`"[]"`).
pub fn is_empty_sentinel(text: &str) -> bool {
    text.trim() == "[]"
}

fn strip_invisible_break_suffix(text: &str) -> &str {
    let mut t = text.trim();
    loop {
        let next = if let Some(s) = t.strip_suffix("$[BB]") {
            s.trim_end()
        } else if let Some(s) = t.strip_suffix("[BB]") {
            s.trim_end()
        } else {
            break;
        };
        t = next;
    }
    t
}

/// Returns true when the entire text is one or more standalone parenthetical rules reminders
/// (e.g. `"(If I leave the Expedition zone, remove me from the game.)"` or `"(R1.) (R2.)"`).
pub fn is_pure_reminder_text(text: &str) -> bool {
    let t = strip_invisible_break_suffix(text);
    let mut t = t.strip_suffix('.').unwrap_or(t).trim_end();
    if !t.starts_with('(') || !t.ends_with(')') || t.len() < 3 {
        return false;
    }
    while !t.is_empty() {
        if !t.starts_with('(') {
            return false;
        }
        let mut depth: i32 = 0;
        let mut closed_at = None;
        for (idx, ch) in t.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        closed_at = Some(idx + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = closed_at else {
            return false;
        };
        t = t[end..].trim_start();
    }
    true
}

/// Strip trailing standalone rules-reminder sentence(s) `(...)` from an output label for
/// `/api/v2/effects`, while keeping integrated qualifiers like `(as an exhausted Mana Orb).` or
/// `({T}).` intact and never emptying a string.
pub fn strip_trailing_reminder(text: &str) -> &str {
    let mut current = strip_invisible_break_suffix(text);
    loop {
        let trimmed = strip_invisible_break_suffix(current);
        let trimmed = trimmed.strip_suffix('.').unwrap_or(trimmed).trim_end();
        if !trimmed.ends_with(')') {
            break;
        }
        let mut depth: i32 = 0;
        let mut open_idx = None;
        for (idx, ch) in trimmed.char_indices().rev() {
            match ch {
                ')' => depth += 1,
                '(' => {
                    depth -= 1;
                    if depth == 0 {
                        open_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(open) = open_idx else {
            break;
        };
        let before = trimmed[..open].trim_end();
        if before.is_empty() {
            break;
        }
        let inside = trimmed[open + 1..trimmed.len() - 1].trim();
        let preceded_by_sentence_end =
            before.ends_with('.') || before.ends_with('!') || before.ends_with('?') || before.ends_with(')');
        let inside_ends_sentence = inside.ends_with('.')
            || inside.ends_with('!')
            || inside.ends_with('?')
            || inside.ends_with(".\"")
            || inside.ends_with(".»")
            || inside.ends_with(". »")
            || inside.ends_with(".”")
            || inside.ends_with(".\u{201c}");
        let is_reminder =
            inside_ends_sentence || (!before.ends_with(')') && preceded_by_sentence_end);
        if is_reminder {
            current = before;
        } else {
            break;
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_keyword_normalizes_variants_and_spaces() {
        assert_eq!(canonical_keyword("FLEETING_CHAR").as_deref(), Some("FLEETING"));
        assert_eq!(canonical_keyword("RESUPPLY_INF").as_deref(), Some("RESUPPLY"));
        assert_eq!(canonical_keyword("EXHAUSTED_RESUPPLY").as_deref(), Some("RESUPPLY"));
        assert_eq!(canonical_keyword("COOLDOWN_2").as_deref(), Some("COOLDOWN"));
        assert_eq!(canonical_keyword("AFTER YOU").as_deref(), Some("AFTER_YOU"));
        assert_eq!(canonical_keyword("TOUGH 1").as_deref(), Some("TOUGH"));
        assert_eq!(canonical_keyword("BB"), None);
        assert_eq!(canonical_keyword(""), None);
    }

    #[test]
    fn extract_canonical_keywords_handles_spaces_and_ignores_non_keywords() {
        let mut out = BTreeSet::new();
        extract_canonical_keywords(
            "Gain [AFTER YOU], [TOUGH 1], $[FLEETING_CHAR], $[BB], and [not a kw].",
            &mut out,
        );
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec!["AFTER_YOU", "FLEETING", "TOUGH"]
        );
    }

    #[test]
    fn expand_keyword_tokens_strips_dollar_and_bb_and_localizes() {
        let mut kw = BTreeMap::new();
        kw.insert(
            "FLEETING".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Fleeting".to_string()),
                ("fr_FR".to_string(), "Fugace".to_string()),
            ]),
        );
        kw.insert(
            "AFTER_YOU".to_string(),
            BTreeMap::from([("fr_FR".to_string(), "Après Vous".to_string())]),
        );
        assert_eq!(
            expand_keyword_tokens("Gagnez $[FLEETING] et [AFTER YOU].$[BB]", "fr_FR", &kw),
            "Gagnez Fugace et Après Vous."
        );
    }

    #[test]
    fn reminder_helpers_distinguish_reminders_from_qualifiers() {
        assert!(is_pure_reminder_text(
            "(If I leave the Expedition zone, remove me from the game.)"
        ));
        assert!(!is_pure_reminder_text("Draw a card."));
        assert_eq!(
            strip_trailing_reminder(
                "Target Character loses [FLEETING]. (Discard me from Reserve to do this.)"
            ),
            "Target Character loses [FLEETING]."
        );
        assert_eq!(
            strip_trailing_reminder(
                "Put target Permanent in its owner's Mana zone (as an exhausted Mana Orb)."
            ),
            "Put target Permanent in its owner's Mana zone (as an exhausted Mana Orb)."
        );
        assert!(is_pure_reminder_text("(Reminder text.)$[BB]"));
        assert!(is_pure_reminder_text("(Reminder 1.) (Reminder 2.)"));
        assert_eq!(
            strip_trailing_reminder("Draw a card. (Reminder 1.) (Reminder 2.)$[BB]"),
            "Draw a card."
        );
        // German closing double quote U+201C inside trailing reminder (SA-029).
        assert_eq!(
            strip_trailing_reminder("Ziehe eine Karte (\u{201e}Beispiel.\u{201c})"),
            "Ziehe eine Karte"
        );
        let de_only = BTreeMap::from([("de_DE".to_string(), "(Nur ein Hinweis.)".to_string())]);
        assert!(is_pure_reminder_translations(&de_only));
    }

    #[test]
    fn canonical_keyword_normalizes_augment_and_completed_and_skips_echo_token() {
        assert_eq!(canonical_keyword("AUGMENT_IMP").as_deref(), Some("AUGMENT"));
        assert_eq!(canonical_keyword("COMPLETED_LOW").as_deref(), Some("COMPLETED"));
        assert_eq!(canonical_keyword("ECHO").as_deref(), Some("ECHO"));

        let mut out = BTreeSet::new();
        extract_canonical_keywords(
            "Create my [SIGNATURE_TOKEN]: [ECHO], then [AUGMENT_IMP] and [COMPLETED_LOW].",
            &mut out,
        );
        assert!(!out.contains("ECHO"), "[ECHO] token must not populate synthetic ECHO keyword");
        assert!(out.contains("AUGMENT"));
        assert!(out.contains("COMPLETED"));
    }

    #[test]
    fn expand_keyword_tokens_resolves_suffixed_variants_and_preserves_unknown() {
        let mut kw = BTreeMap::new();
        kw.insert(
            "TOUGH_1".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Tough 1".to_string()),
                ("fr_FR".to_string(), "Coriace 1".to_string()),
            ]),
        );
        kw.insert(
            "DEFENDER".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Defender".to_string()),
                ("fr_FR".to_string(), "Défenseur".to_string()),
            ]),
        );
        kw.insert(
            "ASLEEP".to_string(),
            BTreeMap::from([("en_US".to_string(), "Asleep".to_string())]),
        );
        kw.insert(
            "ANCHORED".to_string(),
            BTreeMap::from([("en_US".to_string(), "Anchored".to_string())]),
        );
        kw.insert(
            "SCOUT".to_string(),
            BTreeMap::from([("en_US".to_string(), "Scout".to_string())]),
        );

        assert_eq!(
            expand_keyword_tokens(
                "[TOUGH_PER_P_1], [DEFENDER_TKN_P], [ASLEEP_CHA_P], [ANCHORED_FS], [SCOUT_5], [ODDBALL].",
                "en_US",
                &kw,
            ),
            "Tough 1, Defender, Asleep, Anchored, Scout 5, [ODDBALL]."
        );
        assert_eq!(
            expand_keyword_tokens("[TOUGH_PER_P_1] et [DEFENDER_TKN_P].", "fr_FR", &kw),
            "Coriace 1 et Défenseur."
        );
    }

    #[test]
    fn expand_keyword_falls_back_to_canonical_in_target_locale_before_en_us_and_brackets() {
        let mut kw = BTreeMap::new();
        kw.insert(
            "GIGANTIC".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Gigantic".to_string()),
                ("fr_FR".to_string(), "Gigantesque".to_string()),
            ]),
        );
        // Variant exists in Keywords.csv with en_US only (missing fr_FR).
        kw.insert(
            "GIGANTIC_CHA_P".to_string(),
            BTreeMap::from([("en_US".to_string(), "Gigantic".to_string())]),
        );
        kw.insert(
            "FLEETING".to_string(),
            BTreeMap::from([
                ("en_US".to_string(), "Fleeting".to_string()),
                ("fr_FR".to_string(), "Fugace".to_string()),
            ]),
        );

        assert_eq!(
            expand_keyword_tokens("Les Compagnons sont [GIGANTIC_CHA_P].", "fr_FR", &kw),
            "Les Compagnons sont Gigantesque."
        );
        assert_eq!(
            expand_keyword_tokens_bracketed(
                "Les Compagnons sont $[GIGANTIC_CHA_P] et [FLEETING].$[BB]",
                "fr_FR",
                &kw,
            ),
            "Les Compagnons sont [Gigantesque] et [Fugace]."
        );
    }

    #[test]
    fn starts_with_support_symbol_recognizes_d_and_i_triggers() {
        assert!(starts_with_support_symbol("{D} Discard me."));
        assert!(starts_with_support_symbol("  #{D}# Discard me."));
        assert!(starts_with_support_symbol("{I} When you play a Spell —"));
        assert!(starts_with_support_symbol("#{I}# Passive support"));
        assert!(!starts_with_support_symbol("{J} When I enter play —"));
        assert!(!starts_with_support_symbol("Draw a card."));
    }
}
