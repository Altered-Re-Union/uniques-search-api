use std::path::{Component, Path};

use serde::Deserialize;

pub const MANIFEST_FILE: &str = "manifest.json";
pub const DECK_FORMATS_CONFIG_FILE: &str = "deck-formats.json";
pub const FORMATS_CONFIG_FILE: &str = "formats.json";
pub const SIBLING_FORMAT_FILES: [&str; 2] = [DECK_FORMATS_CONFIG_FILE, FORMATS_CONFIG_FILE];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FormatsManifestEntry {
    pub id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub name: Option<String>,
    pub path: String,
    pub version: u64,
}

/// Ensure a manifest `path` is a clean relative POSIX path staying beneath the formats root
/// (rejects empty paths, absolute/prefixed paths, `..` traversal, and backslashes).
pub fn validate_relative_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("format manifest path must not be empty".into());
    }
    if path.contains('\\') || path.starts_with('/') {
        return Err(format!("invalid format manifest path {path:?}: must be a relative path"));
    }
    let mut has_normal = false;
    for comp in Path::new(path).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid format manifest path {path:?}: path traversal or absolute path is not allowed"
                ));
            }
        }
    }
    if !has_normal {
        return Err(format!("invalid format manifest path {path:?}: must name a file"));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct FormatDefinition {
    pub id: String,
    pub version: u64,
    #[serde(default)]
    pub included_refs: Vec<String>,
    #[serde(default)]
    pub excluded_sets: Vec<String>,
    #[serde(default)]
    pub excluded_refs: Vec<String>,
    /// Optional explicit override for Include-mode non-unique legality (`SA-013`).
    ///
    /// - `Some(true)`: allow non-unique prints by default (subject to any `excluded_nonunique_*`
    ///   rules and non-deckable card type exclusions below).
    /// - `Some(false)`: strictly filter non-unique prints to those listed in `included_refs`
    ///   (allowing a unique-only allowlist format to exclude all non-uniques).
    /// - `None` (omitted, v1 default): fall back to the legacy heuristic
    ///   `nonunique_bitmap.is_empty() && !unique_bitmap.is_empty()`.
    ///
    /// Rejected on Exclude-mode formats (`excluded_sets` / `excluded_refs`).
    #[serde(default)]
    pub allow_all_nonuniques: Option<bool>,
    /// Set codes whose non-unique prints are excluded when `allow_all_nonuniques` is active
    /// (e.g. `["FUGUE"]` for Frontier). Accepts `forbidden_sets` / `forbiddenSets` aliases.
    #[serde(default, alias = "forbidden_sets", alias = "forbiddenSets")]
    pub excluded_nonunique_sets: Vec<String>,
    /// Specific non-unique references excluded when `allow_all_nonuniques` is active (matches
    /// exact reference or canonical booster `ALT_<SET>_B_<FAC>_<NUM>_<RAR>`).
    #[serde(default)]
    pub excluded_nonunique_refs: Vec<String>,
    /// Family / family+rarity / reference patterns (matching `CardsData/data/formats/formats.json`
    /// `banned` / `suspended` entries such as `"AX_17_R1"` or `"LY_29"`) excluding matching
    /// non-unique prints when `allow_all_nonuniques` is active.
    #[serde(default, alias = "suspended_nonuniques", alias = "suspended")]
    pub excluded_nonunique_patterns: Vec<String>,
    /// Whether non-deckable card types (`TOKEN`, `TOKEN_MANA`, `TOKEN_LANDMARK_PERMANENT`,
    /// `FOILER`) are excluded from non-unique legality when `allow_all_nonuniques` is active
    /// (`HERO` stays legal in allowed sets). Defaults to `true` when omitted.
    #[serde(default)]
    pub exclude_non_deckable_types: Option<bool>,
}

/// Optional sibling `deck-formats.json` (`CardApi` / `DeckApi` public bucket) or `formats.json`
/// (`CardsData/data/formats/formats.json`) published alongside `manifest.json` and Frontier season
/// pool files (`frontier.s05.json`).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct DeckFormatsFile {
    #[serde(default)]
    pub formats: Vec<DeckFormatConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeckFormatConfig {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub allow_banned: bool,
    #[serde(default)]
    pub allow_suspended: bool,
    #[serde(default)]
    pub forbidden_sets: Vec<String>,
    #[serde(default)]
    pub banned: Vec<String>,
    #[serde(default)]
    pub suspended: Vec<String>,
    #[serde(default)]
    pub seasons: Vec<DeckFormatSeasonConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeckFormatSeasonConfig {
    #[serde(default)]
    pub unique_allowlist: Option<String>,
    #[serde(default)]
    pub banned: Vec<String>,
    #[serde(default)]
    pub suspended: Vec<String>,
}

impl DeckFormatsFile {
    /// Resolve `(forbidden_sets, excluded_patterns)` for a manifest format entry by matching
    /// either a season whose `uniqueAllowlist` equals `entry_path` (e.g. `frontier.s05.json`)
    /// or a format whose `code` matches `entry_id` (case-insensitive).
    pub fn nonunique_exclusions_for(
        &self,
        entry_id: &str,
        entry_path: &str,
    ) -> Option<(Vec<String>, Vec<String>)> {
        let path_file = Path::new(entry_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(entry_path);

        for fmt in &self.formats {
            for season in &fmt.seasons {
                let Some(allowlist) = season.unique_allowlist.as_deref() else {
                    continue;
                };
                if allowlist.eq_ignore_ascii_case(entry_path)
                    || allowlist.eq_ignore_ascii_case(path_file)
                {
                    return Some(Self::collect_exclusions(fmt, Some(season)));
                }
            }
        }
        for fmt in &self.formats {
            if !fmt.code.is_empty() && fmt.code.eq_ignore_ascii_case(entry_id) {
                return Some(Self::collect_exclusions(fmt, None));
            }
        }
        None
    }

    fn collect_exclusions(
        fmt: &DeckFormatConfig,
        season: Option<&DeckFormatSeasonConfig>,
    ) -> (Vec<String>, Vec<String>) {
        let sets = fmt.forbidden_sets.clone();
        let mut patterns = Vec::new();
        if !fmt.allow_banned {
            patterns.extend(fmt.banned.iter().cloned());
            if let Some(s) = season {
                patterns.extend(s.banned.iter().cloned());
            }
        }
        if !fmt.allow_suspended {
            patterns.extend(fmt.suspended.iter().cloned());
            if let Some(s) = season {
                patterns.extend(s.suspended.iter().cloned());
            }
        }
        (sets, patterns)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatMode {
    Include,
    Exclude,
}

impl FormatDefinition {
    pub fn validate_id(id: &str) -> Result<(), String> {
        if id.is_empty() || id.len() > 32 {
            return Err(format!("format id must be 1-32 characters, got {}", id.len()));
        }
        Ok(())
    }

    pub fn mode(&self) -> Result<FormatMode, String> {
        let has_include = !self.included_refs.is_empty();
        let has_exclude = !self.excluded_sets.is_empty() || !self.excluded_refs.is_empty();
        match (has_include, has_exclude) {
            (true, true) => Err("included_refs cannot coexist with excluded_sets/excluded_refs".into()),
            (true, false) => Ok(FormatMode::Include),
            (false, true) => Ok(FormatMode::Exclude),
            (false, false) => Err("format must specify included_refs or excluded_sets/excluded_refs".into()),
        }
    }

    pub fn cross_check_manifest(&self, entry: &FormatsManifestEntry) -> Result<(), String> {
        Self::validate_id(&self.id)?;
        validate_relative_path(&entry.path)?;
        if self.id != entry.id {
            return Err(format!(
                "format id {:?} does not match manifest id {:?}",
                self.id, entry.id
            ));
        }
        if self.version != entry.version {
            return Err(format!(
                "format version {} does not match manifest version {}",
                self.version, entry.version
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_include_vs_exclude() {
        let include = FormatDefinition {
            id: "a".into(),
            version: 1,
            included_refs: vec!["r".into()],
            ..Default::default()
        };
        assert_eq!(include.mode().unwrap(), FormatMode::Include);

        let exclude = FormatDefinition {
            id: "b".into(),
            version: 1,
            excluded_sets: vec!["CORE".into()],
            ..Default::default()
        };
        assert_eq!(exclude.mode().unwrap(), FormatMode::Exclude);

        let both = FormatDefinition {
            id: "c".into(),
            version: 1,
            included_refs: vec!["r".into()],
            excluded_sets: vec!["CORE".into()],
            ..Default::default()
        };
        assert!(both.mode().is_err());
    }

    #[test]
    fn allow_all_nonuniques_deserializes_as_optional() {
        let omitted: FormatDefinition =
            serde_json::from_str(r#"{"id":"a","version":1,"included_refs":["r"]}"#).unwrap();
        assert_eq!(omitted.allow_all_nonuniques, None);

        let explicit_false: FormatDefinition = serde_json::from_str(
            r#"{"id":"a","version":1,"included_refs":["r"],"allow_all_nonuniques":false}"#,
        )
        .unwrap();
        assert_eq!(explicit_false.allow_all_nonuniques, Some(false));

        let explicit_true: FormatDefinition = serde_json::from_str(
            r#"{"id":"a","version":1,"included_refs":["r"],"allow_all_nonuniques":true}"#,
        )
        .unwrap();
        assert_eq!(explicit_true.allow_all_nonuniques, Some(true));
    }
}
