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
}
