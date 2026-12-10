use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Result;

use crate::index::loader::{
    load_bundle_from_local_path, read_archive_version_info,
    read_effective_version_from_local_path, read_optional_nonunique_version_from_dir,
    ArchiveVersionInfo, LoadedIndexBundle,
};

use super::source::IndexSource;

#[derive(Clone, Copy)]
struct CachedArchiveVersion {
    modified: Option<SystemTime>,
    file_len: u64,
    info: ArchiveVersionInfo,
}

impl CachedArchiveVersion {
    fn matches(self, modified: Option<SystemTime>, file_len: u64) -> bool {
        // Require a known mtime so filesystems where `modified()` returns `Err` (`None`) never
        // pin a same-sized replacement archive to its previous `built_at_secs`.
        modified.is_some() && self.modified == modified && self.file_len == file_len
    }
}

#[derive(Clone)]
pub struct DiskIndexSource {
    index_dir: PathBuf,
    archive_version_cache: Arc<Mutex<Option<CachedArchiveVersion>>>,
}

impl DiskIndexSource {
    pub fn new(index_dir: impl Into<PathBuf>) -> Self {
        Self {
            index_dir: index_dir.into(),
            archive_version_cache: Arc::new(Mutex::new(None)),
        }
    }
}

impl IndexSource for DiskIndexSource {
    fn read_version(&self) -> Result<u64> {
        // For compressed `.tar.zst` archives, check file metadata before streaming up to `manifest.json`
        // so unchanged polls avoid decompressing hundreds of MBs on every reload tick.
        if let Ok(meta) = fs::metadata(&self.index_dir) {
            if meta.is_file() {
                let modified = meta.modified().ok();
                let file_len = meta.len();
                let cached = *self
                    .archive_version_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let info = match cached {
                    Some(c) if c.matches(modified, file_len) => c.info,
                    _ => {
                        let info = read_archive_version_info(&self.index_dir)?;
                        *self
                            .archive_version_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(CachedArchiveVersion {
                            modified,
                            file_len,
                            info,
                        });
                        info
                    }
                };
                if !info.has_embedded_nonunique {
                    if let Some(parent_dir) = self.index_dir.parent().filter(|p| p.is_dir()) {
                        let sibling_nu = read_optional_nonunique_version_from_dir(parent_dir)?;
                        return Ok(info.built_at_secs.max(sibling_nu));
                    }
                }
                return Ok(info.built_at_secs);
            }
        }
        read_effective_version_from_local_path(&self.index_dir)
    }

    fn load_bundle(&self) -> Result<LoadedIndexBundle> {
        load_bundle_from_local_path(&self.index_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn disk_source_caches_archive_version_across_unchanged_polls() {
        let dir = std::env::temp_dir().join(format!("disk_source_cache_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive_path = dir.join("index.tar.zst");

        // Build a tiny valid `.tar.zst` containing only `manifest.json`.
        {
            let file = fs::File::create(&archive_path).unwrap();
            let enc = zstd::stream::Encoder::new(file, 1).unwrap();
            let mut tar = tar::Builder::new(enc);
            let manifest = br#"{"version":1,"set":"TEST","built_at_secs":12345,"card_count":0,"id_gd_count":0,"total_bit_span":0,"family_count":0}"#;
            let mut header = tar::Header::new_gnu();
            header.set_size(manifest.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, "manifest.json", &manifest[..]).unwrap();
            let enc = tar.into_inner().unwrap();
            let mut f = enc.finish().unwrap();
            f.flush().unwrap();
        }

        let src = DiskIndexSource::new(&archive_path);
        assert_eq!(src.read_version().unwrap(), 12345);
        // Second call hits metadata cache without re-opening archive contents.
        assert_eq!(src.read_version().unwrap(), 12345);

        let _ = fs::remove_dir_all(&dir);
    }

    fn write_test_archive(path: &std::path::Path, entries: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let enc = zstd::stream::Encoder::new(file, 1).unwrap();
        let mut tar = tar::Builder::new(enc);
        for (name, payload) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, *name, *payload).unwrap();
        }
        let enc = tar.into_inner().unwrap();
        let mut f = enc.finish().unwrap();
        f.flush().unwrap();
    }

    #[test]
    fn disk_source_tracks_sibling_and_embedded_nonunique_versions_and_archive_replacement() {
        let dir = std::env::temp_dir().join(format!(
            "disk_source_nu_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let archive_path = dir.join("index.tar.zst");

        let m_100 = br#"{"version":1,"set":"TEST","built_at_secs":100,"card_count":0,"id_gd_count":0,"total_bit_span":0,"family_count":0}"#;
        write_test_archive(&archive_path, &[("manifest.json", m_100)]);

        let src = DiskIndexSource::new(&archive_path);
        assert_eq!(src.read_version().unwrap(), 100);

        // Adding a newer sibling nonunique/manifest.json bumps effective version even while the
        // `.tar.zst` archive metadata stays cached unchanged.
        let nu_dir = dir.join("nonunique");
        fs::create_dir_all(&nu_dir).unwrap();
        fs::write(
            nu_dir.join("manifest.json"),
            r#"{"version":1,"set":"TEST","built_at_secs":250,"card_count":0,"source_sets":[]}"#,
        )
        .unwrap();
        assert_eq!(src.read_version().unwrap(), 250);

        // Replacing the archive with embedded nonunique ignores the sibling (matching loader).
        let nu_embedded = br#"{"version":1,"set":"TEST","built_at_secs":180,"card_count":0,"source_sets":["CORE"]}"#;
        write_test_archive(
            &archive_path,
            &[
                ("manifest.json", m_100),
                ("nonunique/manifest.json", nu_embedded),
            ],
        );
        assert_eq!(src.read_version().unwrap(), 180);

        // Directory index mode also returns max(unique, nonunique).
        fs::write(dir.join("manifest.json"), m_100).unwrap();
        let dir_src = DiskIndexSource::new(&dir);
        assert_eq!(dir_src.read_version().unwrap(), 250);

        // Cache guard must never match when `modified` is `None`.
        let cached = CachedArchiveVersion {
            modified: None,
            file_len: 123,
            info: ArchiveVersionInfo {
                built_at_secs: 100,
                has_embedded_nonunique: false,
            },
        };
        assert!(!cached.matches(None, 123));

        let _ = fs::remove_dir_all(&dir);
    }
}
