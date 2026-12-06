use std::path::{Component, Path};

use serde::Deserialize;

pub const MANIFEST_FILE: &str = "manifest.json";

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
    /// - `Some(true)`: leave all non-unique prints unfiltered and legal in `legalFormats`
    ///   (even if `included_refs` happens to include a non-unique reference).
    /// - `Some(false)`: strictly filter non-unique prints to those listed in `included_refs`
    ///   (allowing a unique-only allowlist format to exclude all non-uniques).
    /// - `None` (omitted, v1 default): fall back to the legacy heuristic
    ///   `nonunique_bitmap.is_empty() && !unique_bitmap.is_empty()`.
    ///
    /// Rejected on Exclude-mode formats (`excluded_sets` / `excluded_refs`).
    #[serde(default)]
    pub allow_all_nonuniques: Option<bool>,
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
