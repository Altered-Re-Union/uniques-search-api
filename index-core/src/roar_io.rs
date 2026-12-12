use anyhow::{Context, Result};
use roaring::RoaringBitmap;
use std::fs;
use std::path::Path;

/// Deserialize a RoaringBitmap from a `.roar` file on disk.
pub fn read_roar(path: &Path) -> Result<RoaringBitmap> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    RoaringBitmap::deserialize_from(&bytes[..])
        .with_context(|| format!("deserialize {}", path.display()))
}

/// Serialize a RoaringBitmap to a `.roar` file on disk, returning the byte count written.
pub fn write_roar(path: &Path, bitmap: &RoaringBitmap) -> Result<u64> {
    let mut bytes = Vec::new();
    bitmap
        .serialize_into(&mut bytes)
        .with_context(|| format!("serialize {}", path.display()))?;
    let len = bytes.len() as u64;
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(len)
}

/// Write a RoaringBitmap only if non-empty (removing any stale file at `path` if empty);
/// returns `Ok(None)` when empty.
pub fn write_roar_if_nonempty(path: &Path, bitmap: &RoaringBitmap) -> Result<Option<u64>> {
    if bitmap.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove stale {}", path.display())),
        }
        return Ok(None);
    }
    Ok(Some(write_roar(path, bitmap)?))
}

/// Remove every `*.roar` file directly under `dir` (no-op when `dir` does not exist).
pub fn remove_roar_files_in_dir(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read_dir {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("roar") {
            fs::remove_file(&path)
                .with_context(|| format!("remove stale {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_roar_if_nonempty_removes_stale_file_when_empty() {
        let dir = std::env::temp_dir().join(format!("roar_io_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.roar");

        let mut bmp = RoaringBitmap::new();
        bmp.insert(7);
        assert!(write_roar_if_nonempty(&path, &bmp).unwrap().is_some());
        assert!(path.exists());

        let empty = RoaringBitmap::new();
        assert_eq!(write_roar_if_nonempty(&path, &empty).unwrap(), None);
        assert!(!path.exists(), "stale .roar must be deleted when bitmap becomes empty");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_roar_files_removed_across_status_faction_stat_and_id_gd_dirs() {
        let dir = std::env::temp_dir().join(format!(
            "stale_roar_cleanup_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let status_dir = dir.join("status");
        let factions_dir = dir.join("factions");
        let stats_dir = dir.join("stats");
        let id_gd_dir = dir.join("id_gd");
        fs::create_dir_all(&status_dir).unwrap();
        fs::create_dir_all(&factions_dir).unwrap();
        fs::create_dir_all(stats_dir.join("main_cost")).unwrap();
        fs::create_dir_all(&id_gd_dir).unwrap();

        fs::write(status_dir.join("banned.roar"), b"stale").unwrap();
        fs::write(factions_dir.join("AX.roar"), b"stale").unwrap();
        fs::write(stats_dir.join("main_cost/05.roar"), b"stale").unwrap();
        fs::write(id_gd_dir.join("999.roar"), b"stale").unwrap();
        fs::write(id_gd_dir.join("keep.txt"), b"not a roar").unwrap();

        crate::status_index::StatusFlagsBuilder::new()
            .into_flags()
            .write_dir(&status_dir)
            .unwrap();
        crate::faction_index::FactionIndexBuilder::new()
            .into_index()
            .write_dir(&factions_dir)
            .unwrap();
        crate::stat_index::StatIndexBuilder::new()
            .into_index()
            .write_dir(&stats_dir)
            .unwrap();
        remove_roar_files_in_dir(&id_gd_dir).unwrap();

        assert!(!status_dir.join("banned.roar").exists());
        assert!(!factions_dir.join("AX.roar").exists());
        assert!(!stats_dir.join("main_cost/05.roar").exists());
        assert!(!id_gd_dir.join("999.roar").exists());
        assert!(id_gd_dir.join("keep.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
