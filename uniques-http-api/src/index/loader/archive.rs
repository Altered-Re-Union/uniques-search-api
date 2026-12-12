use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use tar::Archive;

use super::storage::IndexStorage;

pub struct TarZstIndexStorage {
    source_label: PathBuf,
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl TarZstIndexStorage {
    pub fn open(path: &Path) -> Result<Self> {
        let source_label = path.to_path_buf();
        let file = File::open(&source_label)
            .with_context(|| format!("open archive {}", source_label.display()))?;
        Self::open_from_reader(file, source_label)
    }

    pub fn from_bytes(bytes: &[u8], source_label: impl Into<PathBuf>) -> Result<Self> {
        Self::open_from_reader(Cursor::new(bytes), source_label.into())
    }

    /// Stream an archive on disk and return only `target_relative_path` without loading remaining entries
    /// (such as `cards.bin` or bitmaps) into memory.
    pub fn read_single_entry(path: &Path, target_relative_path: &str) -> Result<Vec<u8>> {
        let file = File::open(path)
            .with_context(|| format!("open archive {}", path.display()))?;
        Self::read_single_entry_from_reader(file, path, target_relative_path)
    }

    pub(crate) fn read_single_entry_from_reader(
        reader: impl Read,
        source_label: &Path,
        target_relative_path: &str,
    ) -> Result<Vec<u8>> {
        let decoder = zstd::Decoder::new(reader)
            .with_context(|| format!("open zstd decoder for {}", source_label.display()))?;
        let mut archive = Archive::new(decoder);

        for entry in archive
            .entries()
            .with_context(|| format!("read tar entries from {}", source_label.display()))?
        {
            let mut entry = entry.with_context(|| {
                format!("read tar entry from {}", source_label.display())
            })?;
            if entry.header().entry_type().is_dir() {
                continue;
            }
            let Some(relative_path) = normalize_entry_path(&entry.path()?) else {
                continue;
            };
            if relative_path != target_relative_path {
                continue;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).with_context(|| {
                format!("read {target_relative_path} from {}", source_label.display())
            })?;
            return Ok(bytes);
        }

        anyhow::bail!(
            "missing {target_relative_path} in archive {}",
            source_label.display()
        )
    }

    /// Stream an archive on disk once, returning the contents of any entry in `read_targets` plus
    /// whether any entry in `presence_targets` existed (without buffering those bytes). Stops
    /// early once every entry across both sets has been seen.
    pub fn read_selected_entries(
        path: &Path,
        read_targets: &[&str],
        presence_targets: &[&str],
    ) -> Result<(HashMap<String, Vec<u8>>, bool)> {
        let file = File::open(path)
            .with_context(|| format!("open archive {}", path.display()))?;
        Self::read_selected_entries_from_reader(file, path, read_targets, presence_targets)
    }

    pub(crate) fn read_selected_entries_from_reader(
        reader: impl Read,
        source_label: &Path,
        read_targets: &[&str],
        presence_targets: &[&str],
    ) -> Result<(HashMap<String, Vec<u8>>, bool)> {
        let decoder = zstd::Decoder::new(reader)
            .with_context(|| format!("open zstd decoder for {}", source_label.display()))?;
        let mut archive = Archive::new(decoder);

        let mut found: HashMap<String, Vec<u8>> = HashMap::new();
        let mut any_present = presence_targets.is_empty();

        for entry in archive
            .entries()
            .with_context(|| format!("read tar entries from {}", source_label.display()))?
        {
            let mut entry = entry.with_context(|| {
                format!("read tar entry from {}", source_label.display())
            })?;
            if entry.header().entry_type().is_dir() {
                continue;
            }
            let Some(relative_path) = normalize_entry_path(&entry.path()?) else {
                continue;
            };
            if !any_present && presence_targets.iter().any(|&p| p == relative_path) {
                any_present = true;
            }
            if read_targets.iter().any(|&t| t == relative_path) {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).with_context(|| {
                    format!("read {relative_path} from {}", source_label.display())
                })?;
                found.insert(relative_path, bytes);
            }
            if found.len() == read_targets.len() && any_present {
                break;
            }
        }

        Ok((found, any_present))
    }

    fn open_from_reader(reader: impl Read, source_label: PathBuf) -> Result<Self> {
        let decoder = zstd::Decoder::new(reader)
            .with_context(|| format!("open zstd decoder for {}", source_label.display()))?;
        let mut archive = Archive::new(decoder);

        let mut entries = HashMap::new();
        for entry in archive
            .entries()
            .with_context(|| format!("read tar entries from {}", source_label.display()))?
        {
            let mut entry = entry.with_context(|| {
                format!("read tar entry from {}", source_label.display())
            })?;
            if entry.header().entry_type().is_dir() {
                continue;
            }
            let Some(relative_path) = normalize_entry_path(&entry.path()?) else {
                continue;
            };
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).with_context(|| {
                format!(
                    "read {relative_path} from {}",
                    source_label.display()
                )
            })?;
            entries.insert(relative_path, bytes);
        }

        Ok(Self {
            source_label,
            entries: Mutex::new(entries),
        })
    }
}

impl IndexStorage for TarZstIndexStorage {
    fn source_path(&self) -> &Path {
        &self.source_label
    }

    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>> {
        self.entries
            .lock()
            .expect("archive entries mutex poisoned")
            .get(relative_path)
            .cloned()
            .with_context(|| {
                format!(
                    "missing {relative_path} in archive {}",
                    self.source_label.display()
                )
            })
    }

    fn take_bytes(&self, relative_path: &str) -> Result<Vec<u8>> {
        self.entries
            .lock()
            .expect("archive entries mutex poisoned")
            .remove(relative_path)
            .with_context(|| {
                format!(
                    "missing {relative_path} in archive {}",
                    self.source_label.display()
                )
            })
    }

    fn has_file(&self, relative_path: &str) -> bool {
        self.entries
            .lock()
            .expect("archive entries mutex poisoned")
            .contains_key(relative_path)
    }
}

/// Strip a leading `./`, normalize to forward slashes, skip directory-only entries.
pub(crate) fn normalize_entry_path(path: &Path) -> Option<String> {
    let mut components = path.components().peekable();
    if matches!(components.peek(), Some(std::path::Component::CurDir)) {
        components.next();
    }

    let normalized = components
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");

    if normalized.is_empty() {
        return None;
    }

    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_entry_path_strips_dot_prefix_and_slashes() {
        assert_eq!(
            normalize_entry_path(Path::new("./catalog.json")).as_deref(),
            Some("catalog.json")
        );
        assert_eq!(
            normalize_entry_path(Path::new("./id_gd/1.roar")).as_deref(),
            Some("id_gd/1.roar")
        );
        assert_eq!(normalize_entry_path(Path::new(".")), None);
    }

    #[test]
    fn read_single_entry_extracts_target_without_loading_other_entries() {
        let mut tar_buf = Vec::new();
        {
            let encoder = zstd::Encoder::new(&mut tar_buf, 1).unwrap();
            let mut builder = tar::Builder::new(encoder);

            let mut hdr1 = tar::Header::new_gnu();
            let payload1 = b"big binary payload";
            hdr1.set_size(payload1.len() as u64);
            hdr1.set_cksum();
            builder.append_data(&mut hdr1, "cards.bin", &payload1[..]).unwrap();

            let mut hdr2 = tar::Header::new_gnu();
            let payload2 = br#"{"built_at_secs":42}"#;
            hdr2.set_size(payload2.len() as u64);
            hdr2.set_cksum();
            builder.append_data(&mut hdr2, "./manifest.json", &payload2[..]).unwrap();

            let encoder = builder.into_inner().unwrap();
            encoder.finish().unwrap();
        }

        let got = TarZstIndexStorage::read_single_entry_from_reader(
            Cursor::new(&tar_buf),
            Path::new("test.tar.zst"),
            "manifest.json",
        )
        .unwrap();
        assert_eq!(got, br#"{"built_at_secs":42}"#);
    }
}
