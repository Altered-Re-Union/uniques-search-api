use std::collections::BTreeMap;
use std::path::Path;

use reqwest::StatusCode;
use roaring::RoaringBitmap;
use sha2::{Digest, Sha256};

use crate::config::FormatsSettings;
use crate::index::loader::NonUniqueQueryIndex;
use crate::index::UniquesIndex;

use super::build::{load_single_format, load_single_format_from_text, BuiltFormatBitmaps};
use super::schema::{DeckFormatsFile, FormatsManifestEntry, MANIFEST_FILE, SIBLING_FORMAT_FILES};
use super::source::{FormatsSource, HttpFormatsSource};

#[derive(Debug, Clone)]
pub enum FormatLoadStatus {
    Ready {
        negated: bool,
        bitmap: RoaringBitmap,
        nonunique_bitmap: RoaringBitmap,
        /// When `true` on an Include format (`negated == false`), non-unique prints are allowed by
        /// default minus `nonunique_excluded` (forbidden sets, suspended/banned patterns, and
        /// non-deckable card types). Derived from optional `FormatDefinition::allow_all_nonuniques`,
        /// defaulting to `nonunique_bitmap.is_empty() && !bitmap.is_empty()`.
        allow_all_nonuniques: bool,
        /// Excluded non-unique prints when `negated == false && allow_all_nonuniques == true`.
        nonunique_excluded: RoaringBitmap,
    },
    Failed,
}

impl FormatLoadStatus {
    /// True when an Include format (`negated == false`) allows non-Unique prints by default
    /// (minus any `nonunique_excluded` sets/patterns/non-deckables; e.g. `frontier`).
    pub fn is_unique_only_include(&self) -> bool {
        matches!(
            self,
            FormatLoadStatus::Ready {
                negated: false,
                allow_all_nonuniques: true,
                ..
            }
        )
    }
}

#[derive(Debug, Clone)]
pub struct LoadedFormat {
    pub id: String,
    pub status: FormatLoadStatus,
}

#[derive(Debug, Clone, Default)]
pub struct FormatIndex {
    pub by_id: BTreeMap<String, LoadedFormat>,
    pub manifest_versions: BTreeMap<String, u64>,
    /// SHA-256 of the sibling `deck-formats.json` / `formats.json` file used to derive
    /// automatic non-unique exclusions, so rule/banlist updates hot-reload even when
    /// `manifest.json` pool versions do not change.
    pub rules_digest: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatResolveError {
    Unknown(String),
    Failed,
}

impl FormatIndex {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn get(&self, id: &str) -> Option<&LoadedFormat> {
        self.by_id.get(id)
    }

    /// Validate that `id` is a loaded, ready format when formats are enabled.
    pub fn validate(&self, id: &str, enabled: bool) -> Result<(), FormatResolveError> {
        if !enabled {
            return Err(FormatResolveError::Unknown(id.to_string()));
        }
        let Some(loaded) = self.by_id.get(id) else {
            return Err(FormatResolveError::Unknown(id.to_string()));
        };
        match &loaded.status {
            FormatLoadStatus::Ready { .. } => Ok(()),
            FormatLoadStatus::Failed => Err(FormatResolveError::Failed),
        }
    }

    /// Apply format `id` in-place to a unique-branch result bitmap.
    pub fn apply_to_unique(&self, id: &str, bitmap: &mut RoaringBitmap) {
        let Some(loaded) = self.by_id.get(id) else {
            return;
        };
        match &loaded.status {
            FormatLoadStatus::Ready {
                negated: true,
                bitmap: excluded,
                ..
            } => *bitmap -= excluded,
            FormatLoadStatus::Ready {
                negated: false,
                bitmap: allowed,
                ..
            } => *bitmap &= allowed,
            FormatLoadStatus::Failed => {}
        }
    }

    /// Apply format `id` in-place to a non-unique-branch result bitmap. Include formats with
    /// `allow_all_nonuniques == true` (e.g. `frontier`) subtract `nonunique_excluded` (forbidden
    /// sets, suspended/banned patterns, non-deckables).
    pub fn apply_to_nonunique(&self, id: &str, bitmap: &mut RoaringBitmap) {
        let Some(loaded) = self.by_id.get(id) else {
            return;
        };
        match &loaded.status {
            FormatLoadStatus::Ready {
                negated: false,
                allow_all_nonuniques: true,
                nonunique_excluded,
                ..
            } => {
                if !nonunique_excluded.is_empty() {
                    *bitmap -= nonunique_excluded;
                }
            }
            FormatLoadStatus::Ready {
                negated: true,
                nonunique_bitmap,
                ..
            } => *bitmap -= nonunique_bitmap,
            FormatLoadStatus::Ready {
                negated: false,
                allow_all_nonuniques: false,
                nonunique_bitmap,
                ..
            } => *bitmap &= nonunique_bitmap,
            FormatLoadStatus::Failed => {}
        }
    }

    fn has_ready_format(&self) -> bool {
        self.by_id
            .values()
            .any(|f| matches!(f.status, FormatLoadStatus::Ready { .. }))
    }

    /// Legal format IDs for a unique card index, or `None` when no format loaded cleanly.
    pub fn unique_legal_formats(&self, card_index: u32) -> Option<Vec<String>> {
        if !self.has_ready_format() {
            return None;
        }
        let mut out = Vec::new();
        for (id, loaded) in &self.by_id {
            if let FormatLoadStatus::Ready {
                negated, bitmap, ..
            } = &loaded.status
            {
                let matches = bitmap.contains(card_index);
                if (*negated && !matches) || (!*negated && matches) {
                    out.push(id.clone());
                }
            }
        }
        Some(out)
    }

    /// Legal format IDs for a non-unique print index, or `None` when no format loaded cleanly.
    pub fn nonunique_legal_formats(&self, print_index: u32) -> Option<Vec<String>> {
        if !self.has_ready_format() {
            return None;
        }
        let mut out = Vec::new();
        for (id, loaded) in &self.by_id {
            match &loaded.status {
                FormatLoadStatus::Ready {
                    negated: false,
                    allow_all_nonuniques: true,
                    nonunique_excluded,
                    ..
                } => {
                    if !nonunique_excluded.contains(print_index) {
                        out.push(id.clone());
                    }
                }
                FormatLoadStatus::Ready {
                    negated,
                    nonunique_bitmap,
                    ..
                } => {
                    let matches = nonunique_bitmap.contains(print_index);
                    if (*negated && !matches) || (!*negated && matches) {
                        out.push(id.clone());
                    }
                }
                FormatLoadStatus::Failed => {}
            }
        }
        Some(out)
    }
}

struct LoadedEntryResult {
    id: String,
    version: u64,
    outcome: Result<BuiltFormatBitmaps, String>,
}

pub fn load_format_index(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    settings: &FormatsSettings,
) -> FormatIndex {
    load_format_index_from_source(index, nonunique, &FormatsSource::from_config(&settings.source))
}

fn load_format_index_from_source(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    source: &FormatsSource,
) -> FormatIndex {
    match source {
        FormatsSource::Disk(disk) => load_format_index_from_root(index, nonunique, disk.root()),
        FormatsSource::Http(http) => load_format_index_from_http(index, nonunique, http),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormatsSnapshotKey {
    pub manifest_versions: BTreeMap<String, u64>,
    pub rules_digest: Option<[u8; 32]>,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn parse_deck_formats_text(text: &str, label: &str) -> Option<DeckFormatsFile> {
    match serde_json::from_str::<DeckFormatsFile>(text) {
        Ok(parsed) => Some(parsed),
        Err(e) => {
            eprintln!("formats: failed to parse {label}: {e:#}");
            None
        }
    }
}

struct SiblingRulesPayload {
    label: String,
    text: String,
    digest: [u8; 32],
}

fn read_sibling_rules_from_disk(root: &Path) -> Result<Option<SiblingRulesPayload>, String> {
    for filename in SIBLING_FORMAT_FILES {
        let path = root.join(filename);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let digest = sha256_bytes(text.as_bytes());
                return Ok(Some(SiblingRulesPayload {
                    label: path.display().to_string(),
                    text,
                    digest,
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        }
    }
    Ok(None)
}

fn read_sibling_rules_from_http(
    client: &reqwest::blocking::Client,
    http: &HttpFormatsSource,
) -> Result<Option<SiblingRulesPayload>, String> {
    for filename in SIBLING_FORMAT_FILES {
        let url = http.file_url(filename);
        let response = client
            .get(&url)
            .send()
            .map_err(|e| format!("fetch {url}: {e}"))?;
        let status = response.status();
        // Public S3 buckets without ListBucket return 403 for absent keys alongside standard 404.
        if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
            continue;
        }
        let response = response
            .error_for_status()
            .map_err(|e| format!("fetch {url}: {e}"))?;
        let text = response
            .text()
            .map_err(|e| format!("read body {url}: {e}"))?;
        let digest = sha256_bytes(text.as_bytes());
        return Ok(Some(SiblingRulesPayload {
            label: url,
            text,
            digest,
        }));
    }
    Ok(None)
}

pub(crate) fn read_formats_snapshot_key(source: &FormatsSource) -> Option<FormatsSnapshotKey> {
    let (entries, rules_digest) = match source {
        FormatsSource::Disk(disk) => {
            let entries = read_manifest_entries_from_disk(disk.root())?;
            let sibling = read_sibling_rules_from_disk(disk.root()).ok()?;
            (entries, sibling.map(|s| s.digest))
        }
        FormatsSource::Http(http) => {
            let client = http_client().ok()?;
            let entries = fetch_manifest(&client, http.manifest_url()).ok()?;
            let sibling = read_sibling_rules_from_http(&client, http).ok()?;
            (entries, sibling.map(|s| s.digest))
        }
    };
    Some(FormatsSnapshotKey {
        manifest_versions: entries.into_iter().map(|e| (e.id, e.version)).collect(),
        rules_digest,
    })
}

fn read_manifest_entries_from_disk(root: &Path) -> Option<Vec<FormatsManifestEntry>> {
    let manifest_path = root.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&manifest_path).ok()?;
    serde_json::from_str(&text).ok()
}

fn load_format_index_from_root(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    root: &Path,
) -> FormatIndex {
    let manifest_path = root.join(MANIFEST_FILE);
    let entries: Vec<FormatsManifestEntry> = match std::fs::read_to_string(&manifest_path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(entries) => entries,
            Err(e) => {
                eprintln!(
                    "formats: failed to parse {}: {e:#}",
                    manifest_path.display()
                );
                return FormatIndex::empty();
            }
        },
        Err(e) => {
            eprintln!(
                "formats: failed to read {}: {e:#}",
                manifest_path.display()
            );
            return FormatIndex::empty();
        }
    };

    let (deck_formats, rules_digest) = match read_sibling_rules_from_disk(root) {
        Ok(Some(sibling)) => (
            parse_deck_formats_text(&sibling.text, &sibling.label),
            Some(sibling.digest),
        ),
        Ok(None) => (None, None),
        Err(e) => {
            eprintln!("formats: failed to read sibling rules under {}: {e}", root.display());
            (None, None)
        }
    };
    let deck_formats_ref = deck_formats.as_ref();

    let results: Vec<LoadedEntryResult> = std::thread::scope(|s| {
        entries
            .iter()
            .map(|entry| {
                let entry = entry.clone();
                let root = root.to_path_buf();
                s.spawn(move || {
                    let outcome = super::schema::validate_relative_path(&entry.path).and_then(|()| {
                        let file_path = root.join(&entry.path);
                        load_single_format(index, nonunique, &entry, &file_path, deck_formats_ref)
                            .map_err(|e| e.to_string())
                    });
                    LoadedEntryResult {
                        id: entry.id,
                        version: entry.version,
                        outcome,
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().expect("format load thread panicked"))
            .collect()
    });

    merge_loaded_results(results, rules_digest)
}

const HTTP_TIMEOUT_SECS: u64 = 30;

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

fn fetch_text(client: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let response = client
        .get(url)
        .send()
        .map_err(|e| format!("fetch {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    response.text().map_err(|e| format!("read body {url}: {e}"))
}

fn fetch_manifest(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Vec<FormatsManifestEntry>, String> {
    let text = fetch_text(client, url)?;
    serde_json::from_str(&text).map_err(|e| format!("parse {url}: {e}"))
}

fn load_format_index_from_http(
    index: &UniquesIndex,
    nonunique: Option<&NonUniqueQueryIndex>,
    http: &HttpFormatsSource,
) -> FormatIndex {
    let client = match http_client() {
        Ok(client) => client,
        Err(e) => {
            eprintln!("formats: {e}");
            return FormatIndex::empty();
        }
    };

    let entries = match fetch_manifest(&client, http.manifest_url()) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("formats: failed to load manifest from {}: {e}", http.manifest_url());
            return FormatIndex::empty();
        }
    };

    let (deck_formats, rules_digest) = match read_sibling_rules_from_http(&client, http) {
        Ok(Some(sibling)) => (
            parse_deck_formats_text(&sibling.text, &sibling.label),
            Some(sibling.digest),
        ),
        Ok(None) => (None, None),
        Err(e) => {
            eprintln!("formats: failed to fetch sibling rules: {e}");
            (None, None)
        }
    };
    let deck_formats_ref = deck_formats.as_ref();

    let results: Vec<LoadedEntryResult> = std::thread::scope(|s| {
        entries
            .iter()
            .map(|entry| {
                let entry = entry.clone();
                let client = client.clone();
                let url = http.file_url(&entry.path);
                s.spawn(move || {
                    let outcome = super::schema::validate_relative_path(&entry.path).and_then(|()| {
                        fetch_text(&client, &url).and_then(|text| {
                            load_single_format_from_text(
                                index,
                                nonunique,
                                &entry,
                                &text,
                                &url,
                                deck_formats_ref,
                            )
                            .map_err(|e| e.to_string())
                        })
                    });
                    LoadedEntryResult {
                        id: entry.id,
                        version: entry.version,
                        outcome,
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().expect("format load thread panicked"))
            .collect()
    });

    merge_loaded_results(results, rules_digest)
}

fn merge_loaded_results(
    results: Vec<LoadedEntryResult>,
    rules_digest: Option<[u8; 32]>,
) -> FormatIndex {
    let mut by_id = BTreeMap::new();
    let mut manifest_versions = BTreeMap::new();

    for result in results {
        manifest_versions.insert(result.id.clone(), result.version);

        if by_id.contains_key(&result.id) {
            eprintln!(
                "formats: duplicate manifest id {:?}; marking duplicate as failed",
                result.id
            );
            by_id.insert(
                result.id.clone(),
                LoadedFormat {
                    id: result.id,
                    status: FormatLoadStatus::Failed,
                },
            );
            continue;
        }

        match result.outcome {
            Ok(built) => {
                by_id.insert(
                    result.id.clone(),
                    LoadedFormat {
                        id: result.id,
                        status: FormatLoadStatus::Ready {
                            negated: built.negated,
                            bitmap: built.unique,
                            nonunique_bitmap: built.nonunique,
                            allow_all_nonuniques: built.allow_all_nonuniques,
                            nonunique_excluded: built.nonunique_excluded,
                        },
                    },
                );
            }
            Err(reason) => {
                eprintln!("formats: failed to load format {:?}: {reason}", result.id);
                by_id.insert(
                    result.id.clone(),
                    LoadedFormat {
                        id: result.id,
                        status: FormatLoadStatus::Failed,
                    },
                );
            }
        }
    }

    FormatIndex {
        by_id,
        manifest_versions,
        rules_digest,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use index_core::catalog::{Catalog, FamilyEntry, FamilySet};

    use crate::config::{FormatsSettings, FormatsSourceConfig};
    use crate::index::loader::SET_CORE;
    use crate::index::UniquesIndex;

    use super::*;

    fn test_index() -> UniquesIndex {
        let catalog = Catalog {
            set: "TEST".to_string(),
            faction_order: vec![],
            families: vec![FamilyEntry {
                start_bit: 0,
                faction: "AX".to_string(),
                family_number: "01".to_string(),
                family_id: "AX_01".to_string(),
                source_set: Some(SET_CORE.to_string()),
                max_unique_id: 2,
                card_count: 2,
                first_reference: "ALT_CORE_B_AX_01_U_1".to_string(),
                name: Default::default(),
                artist: String::new(),
                card_sub_types: vec![],
                set: FamilySet {
                    reference: "CORE".to_string(),
                    name: String::new(),
                    code: None,
                },
                card_family_id: None,
                collector_family_number: None,
            }],
            total_bit_span: 2,
        };
        let mut idx = UniquesIndex::minimal_for_test(catalog, 0);
        idx.present_cards = RoaringBitmap::from_iter(0..idx.catalog.total_bit_span);
        idx
    }

    fn formats_settings(root: &std::path::Path) -> FormatsSettings {
        FormatsSettings {
            source: FormatsSourceConfig::Disk {
                path: root.display().to_string(),
            },
            reload_interval_secs: 0,
        }
    }

    #[test]
    fn loads_manifest_and_format_files() {
        let dir = std::env::temp_dir().join(format!("formats_load_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[
  {"id":"std","path":"std.json","version":1},
  {"id":"other","path":"other.json","version":1}
]"#,
        )
        .unwrap();
        fs::write(
            dir.join("std.json"),
            r#"{"id":"std","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("other.json"),
            r#"{"id":"other","version":1,"excluded_sets":["CORE"]}"#,
        )
        .unwrap();

        let index = test_index();
        let loaded = load_format_index(&index, None, &formats_settings(&dir));
        assert_eq!(loaded.by_id.len(), 2);
        assert!(matches!(
            loaded.get("std").unwrap().status,
            FormatLoadStatus::Ready { negated: false, .. }
        ));
        assert!(matches!(
            loaded.get("other").unwrap().status,
            FormatLoadStatus::Ready { negated: true, .. }
        ));
    }

    #[test]
    fn version_mismatch_marks_failed() {
        let dir = std::env::temp_dir().join(format!("formats_ver_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[{"id":"std","path":"std.json","version":2}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("std.json"),
            r#"{"id":"std","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();

        let loaded = load_format_index(&test_index(), None, &formats_settings(&dir));
        assert!(matches!(
            loaded.get("std").unwrap().status,
            FormatLoadStatus::Failed
        ));
    }

    #[test]
    fn bad_ref_marks_failed() {
        let dir = std::env::temp_dir().join(format!("formats_ref_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[{"id":"std","path":"std.json","version":1}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("std.json"),
            r#"{"id":"std","version":1,"included_refs":["NOT_A_REAL_REF"]}"#,
        )
        .unwrap();

        let loaded = load_format_index(&test_index(), None, &formats_settings(&dir));
        assert!(matches!(
            loaded.get("std").unwrap().status,
            FormatLoadStatus::Failed
        ));
    }

    #[test]
    fn duplicate_manifest_id_marks_failed() {
        let dir = std::env::temp_dir().join(format!("formats_dup_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[
  {"id":"std","path":"a.json","version":1},
  {"id":"std","path":"b.json","version":1}
]"#,
        )
        .unwrap();
        fs::write(
            dir.join("a.json"),
            r#"{"id":"std","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("b.json"),
            r#"{"id":"std","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();

        let loaded = load_format_index(&test_index(), None, &formats_settings(&dir));
        assert!(matches!(
            loaded.get("std").unwrap().status,
            FormatLoadStatus::Failed
        ));
    }

    #[test]
    fn broken_manifest_yields_empty_index() {
        let dir = std::env::temp_dir().join(format!("formats_bad_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), "not json").unwrap();

        let loaded = load_format_index(&test_index(), None, &formats_settings(&dir));
        assert!(loaded.by_id.is_empty());
    }

    #[test]
    fn manifest_path_traversal_marks_format_failed_and_name_is_accepted() {
        let dir = std::env::temp_dir().join(format!("formats_trav_{}", uuid::Uuid::new_v4()));
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            dir.join("escape.json"),
            r#"{"id":"esc","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        fs::write(
            sub.join("ok.json"),
            r#"{"id":"ok","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        fs::write(
            sub.join("manifest.json"),
            r#"[
  {"id":"esc","name":"Escape","path":"../escape.json","version":1},
  {"id":"abs","path":"/etc/passwd","version":1},
  {"id":"ok","name":"Frontier","path":"ok.json","version":1}
]"#,
        )
        .unwrap();

        let loaded = load_format_index(&test_index(), None, &formats_settings(&sub));
        assert!(matches!(
            loaded.get("esc").unwrap().status,
            FormatLoadStatus::Failed
        ));
        assert!(matches!(
            loaded.get("abs").unwrap().status,
            FormatLoadStatus::Failed
        ));
        assert!(matches!(
            loaded.get("ok").unwrap().status,
            FormatLoadStatus::Ready { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_allow_all_nonuniques_controls_nonunique_filtering_and_legality() {
        let mut formats = FormatIndex::empty();
        let unique_bmp = RoaringBitmap::from_iter([0]);
        let mixed_nu_bmp = RoaringBitmap::from_iter([1]);

        formats.by_id.insert(
            "strict_uniques".into(),
            LoadedFormat {
                id: "strict_uniques".into(),
                status: FormatLoadStatus::Ready {
                    negated: false,
                    bitmap: unique_bmp.clone(),
                    nonunique_bitmap: RoaringBitmap::new(),
                    allow_all_nonuniques: false,
                    nonunique_excluded: RoaringBitmap::new(),
                },
            },
        );
        formats.by_id.insert(
            "open_nonuniques".into(),
            LoadedFormat {
                id: "open_nonuniques".into(),
                status: FormatLoadStatus::Ready {
                    negated: false,
                    bitmap: unique_bmp,
                    nonunique_bitmap: mixed_nu_bmp,
                    allow_all_nonuniques: true,
                    nonunique_excluded: RoaringBitmap::new(),
                },
            },
        );

        assert!(!formats.get("strict_uniques").unwrap().status.is_unique_only_include());
        assert!(formats.get("open_nonuniques").unwrap().status.is_unique_only_include());

        let mut nu_strict = RoaringBitmap::from_iter([0, 1, 2]);
        formats.apply_to_nonunique("strict_uniques", &mut nu_strict);
        assert!(nu_strict.is_empty());

        let mut nu_open = RoaringBitmap::from_iter([0, 1, 2]);
        formats.apply_to_nonunique("open_nonuniques", &mut nu_open);
        assert_eq!(nu_open, RoaringBitmap::from_iter([0, 1, 2]));

        assert_eq!(
            formats.nonunique_legal_formats(0).unwrap(),
            vec!["open_nonuniques".to_string()]
        );
        assert_eq!(
            formats.nonunique_legal_formats(1).unwrap(),
            vec!["open_nonuniques".to_string()]
        );
    }

    #[test]
    fn all_failed_formats_omit_legal_formats() {
        let mut formats = FormatIndex::empty();
        formats.by_id.insert(
            "broken".into(),
            LoadedFormat {
                id: "broken".into(),
                status: FormatLoadStatus::Failed,
            },
        );
        assert_eq!(formats.unique_legal_formats(0), None);
        assert_eq!(formats.nonunique_legal_formats(0), None);
    }

    #[test]
    fn deck_formats_json_takes_precedence_over_formats_json_and_tracks_digest() {
        let dir = std::env::temp_dir().join(format!("formats_deck_fmt_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"[{"id":"frontier_s05","path":"frontier.s05.json","version":1}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("frontier.s05.json"),
            r#"{"id":"frontier_s05","version":1,"included_refs":["ALT_CORE_B_AX_01_U_1"]}"#,
        )
        .unwrap();
        // Legacy formats.json excludes nothing; deck-formats.json (CardApi shape) excludes FUGUE.
        fs::write(
            dir.join("formats.json"),
            r#"{"formats":[{"code":"frontier","forbiddenSets":[],"seasons":[{"uniqueAllowlist":"frontier.s05.json"}]}]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("deck-formats.json"),
            r#"{"version":1,"publishedAt":"2026-12-10T00:00:00Z","publishedBy":"alice","formats":[{"code":"frontier","allowBanned":false,"allowSuspended":false,"forbiddenSets":["FUGUE"],"banned":[],"suspended":[],"seasons":[{"code":"S05","uniqueAllowlist":"frontier.s05.json","banned":[],"suspended":[]}]}]}"#,
        )
        .unwrap();

        let index = test_index();
        let mut nu_cat = index_core::nonunique::NonUniqueCatalogBuilder::new();
        nu_cat.push("ALT_FUGUE_B_AX_01_C".to_string());
        nu_cat.push("ALT_CORE_B_AX_01_C".to_string());
        let mut nu = NonUniqueQueryIndex::minimal_for_test(nu_cat.into_catalog("TEST"));
        nu.set = BTreeMap::from([
            ("FUGUE".to_string(), RoaringBitmap::from_iter([0])),
            ("CORE".to_string(), RoaringBitmap::from_iter([1])),
        ]);

        let loaded = load_format_index(&index, Some(&nu), &formats_settings(&dir));
        assert!(loaded.rules_digest.is_some());
        let mut bm = RoaringBitmap::from_iter([0, 1]);
        loaded.apply_to_nonunique("frontier_s05", &mut bm);
        assert_eq!(bm, RoaringBitmap::from_iter([1]), "deck-formats.json FUGUE exclusion must apply");

        let _ = fs::remove_dir_all(&dir);
    }
}
