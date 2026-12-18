use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FACTION_ORDER: [&str; 6] = ["AX", "BR", "LY", "MU", "OR", "YZ"];

static CARD_FILE_RE: OnceLock<regex::Regex> = OnceLock::new();
static CARD_REFERENCE_RE: OnceLock<regex::Regex> = OnceLock::new();

fn card_file_re() -> &'static regex::Regex {
    CARD_FILE_RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?P<prefix>ALT|FAN)_(?P<set>[^_]+(?:_[^_]+)*)_B_(?P<faction>[A-Z]{2})_(?P<family>\d+)_U_(?P<uid>\d+)\.json$",
        )
        .expect("card file regex")
    })
}

fn card_reference_re() -> &'static regex::Regex {
    CARD_REFERENCE_RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?P<prefix>ALT|FAN)_(?P<set>[^_]+(?:_[^_]+)*)_B_(?P<faction>[A-Z]{2})_(?P<family>\d+)_U_(?P<uid>\d+)$",
        )
        .expect("card reference regex")
    })
}

/// Whether `prefix` is a valid card reference origin prefix (`ALT` for official, `FAN` for fan content).
pub fn is_card_prefix(prefix: &str) -> bool {
    matches!(prefix, "ALT" | "FAN")
}

fn parsed_from_captures(caps: &regex::Captures) -> Result<ParsedCardPath> {
    let prefix = caps.name("prefix").unwrap().as_str().to_string();
    let set = caps.name("set").unwrap().as_str().to_string();
    let faction = caps.name("faction").unwrap().as_str().to_string();
    let family_number = caps.name("family").unwrap().as_str().to_string();
    let unique_id: u32 = caps
        .name("uid")
        .unwrap()
        .as_str()
        .parse()
        .context("invalid UniqueID")?;
    Ok(ParsedCardPath {
        prefix,
        set,
        faction,
        family_number,
        unique_id,
    })
}

/// Parse a card reference: `<ALT|FAN>_<SET>_B_<faction>_<family>_U_<uid>`.
pub fn parse_card_reference(reference: &str) -> Result<ParsedCardPath> {
    let caps = card_reference_re()
        .captures(reference)
        .with_context(|| format!("reference does not match card pattern: {reference}"))?;
    parsed_from_captures(&caps)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCardPath {
    pub prefix: String,
    pub set: String,
    pub faction: String,
    pub family_number: String,
    pub unique_id: u32,
}

impl ParsedCardPath {
    pub fn family_id(&self) -> String {
        format!("{}_{}", self.faction, self.family_number)
    }

    pub fn reference(&self) -> String {
        format!(
            "{}_{}_B_{}_{}_U_{}",
            self.prefix, self.set, self.faction, self.family_number, self.unique_id
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CardPathSortKey {
    pub faction_rank: u8,
    pub family_number: u32,
    pub unique_id: u32,
}

pub fn faction_rank(faction: &str) -> u8 {
    FACTION_ORDER
        .iter()
        .position(|f| *f == faction)
        .unwrap_or(255) as u8
}

pub fn sort_key(parsed: &ParsedCardPath) -> CardPathSortKey {
    CardPathSortKey {
        faction_rank: faction_rank(&parsed.faction),
        family_number: parsed.family_number.parse().unwrap_or(u32::MAX),
        unique_id: parsed.unique_id,
    }
}

/// The code printed on a card carries the faction (`ROC-AX-106-U-5`), while the indexed
/// `collectorNumberFormatted` is `SET-NUMBER-...` (`ROC-106-U-5`). When `code`'s second
/// `-`-segment is a known faction code followed by a numeric segment, returns the code without
/// that segment plus the faction (uppercased); `None` otherwise. Case of the rest is preserved.
pub fn split_collector_faction(code: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = code.split('-').collect();
    if parts.len() < 3 {
        return None;
    }
    let faction = parts[1].trim().to_ascii_uppercase();
    let number = parts[2].trim();
    if faction.len() != 2
        || faction_rank(&faction) == 255
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut rest = Vec::with_capacity(parts.len() - 1);
    rest.push(parts[0]);
    rest.extend_from_slice(&parts[2..]);
    Some((rest.join("-"), faction))
}

pub fn is_foiler_path(path: &Path) -> bool {
    path.to_string_lossy().contains("FOILER")
}

/// Parse a card JSON path: `json/<SET>/<faction>/<familyNumber>/<file>.json`
pub fn parse_card_path(path: &Path, expected_set: &str) -> Result<ParsedCardPath> {
    if is_foiler_path(path) {
        bail!("foiler path is not indexed: {}", path.display());
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("path has no file name")?;

    let caps = card_file_re()
        .captures(file_name)
        .with_context(|| format!("file name does not match card pattern: {file_name}"))?;

    let parsed = parsed_from_captures(&caps)?;
    if parsed.set != expected_set {
        bail!(
            "set mismatch: path has {}, expected {expected_set} ({})",
            parsed.set,
            path.display()
        );
    }
    let set = parsed.set.clone();
    let faction = parsed.faction.clone();
    let family_number = parsed.family_number.clone();

    let components: Vec<_> = path.components().collect();
    let json_idx = components
        .iter()
        .position(|c| c.as_os_str() == "json")
        .context("path missing json/ segment")?;
    let set_in_path = components
        .get(json_idx + 1)
        .and_then(|c| c.as_os_str().to_str())
        .context("path missing set segment after json/")?;
    if set_in_path != expected_set {
        bail!("set in path ({set_in_path}) does not match file name ({set})");
    }
    let path_faction = components
        .get(json_idx + 2)
        .and_then(|c| c.as_os_str().to_str())
        .context("path missing faction segment")?;
    let path_family = components
        .get(json_idx + 3)
        .and_then(|c| c.as_os_str().to_str())
        .context("path missing familyNumber segment")?;

    if path_faction != faction || path_family != family_number {
        bail!(
            "path segments ({path_faction}/{path_family}) do not match file name ({faction}/{family_number})"
        );
    }

    Ok(parsed)
}

pub fn json_set_root(dataset_root: &Path, set: &str) -> PathBuf {
    dataset_root.join("json").join(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tmp_example() {
        let path = Path::new("json/COREKS/AX/06/ALT_COREKS_B_AX_06_U_5.json");
        let parsed = parse_card_path(path, "COREKS").unwrap();
        assert_eq!(parsed.faction, "AX");
        assert_eq!(parsed.family_number, "06");
        assert_eq!(parsed.unique_id, 5);
        assert_eq!(parsed.reference(), "ALT_COREKS_B_AX_06_U_5");
    }

    #[test]
    fn parse_three_digit_family() {
        let path = Path::new("json/COREKS/AX/101/ALT_COREKS_B_AX_101_U_5.json");
        let parsed = parse_card_path(path, "COREKS").unwrap();
        assert_eq!(parsed.faction, "AX");
        assert_eq!(parsed.family_number, "101");
        assert_eq!(parsed.unique_id, 5);
        assert_eq!(parsed.reference(), "ALT_COREKS_B_AX_101_U_5");
    }

    #[test]
    fn foiler_rejected() {
        let path = Path::new("json/COREKS/NE/00/ALT_COREKS_B_NE_FOILER_U.json");
        assert!(parse_card_path(path, "COREKS").is_err());
    }

    #[test]
    fn parse_card_reference_example() {
        let parsed = parse_card_reference("ALT_COREKS_B_AX_04_U_10").unwrap();
        assert_eq!(parsed.set, "COREKS");
        assert_eq!(parsed.faction, "AX");
        assert_eq!(parsed.family_number, "04");
        assert_eq!(parsed.unique_id, 10);
        assert_eq!(parsed.reference(), "ALT_COREKS_B_AX_04_U_10");
    }

    #[test]
    fn split_collector_faction_strips_printed_faction() {
        assert_eq!(
            split_collector_faction("ROC-AX-106-U-5"),
            Some(("ROC-106-U-5".to_string(), "AX".to_string()))
        );
        assert_eq!(
            split_collector_faction("roc-ly-106"),
            Some(("roc-106".to_string(), "LY".to_string()))
        );
        assert_eq!(split_collector_faction("BTG-011-U-5"), None);
        assert_eq!(split_collector_faction("ROC-ZZ-106-U-5"), None);
        assert_eq!(split_collector_faction("ROC-AX"), None);
    }

    #[test]
    fn parse_card_reference_rejects_json_suffix() {
        assert!(parse_card_reference("ALT_COREKS_B_AX_04_U_10.json").is_err());
    }

    #[test]
    fn parse_card_reference_rejects_invalid() {
        assert!(parse_card_reference("not-a-reference").is_err());
        assert!(parse_card_reference("FOO_COREKS_B_AX_04_U_10").is_err());
    }

    #[test]
    fn parse_fan_card_reference_and_path() {
        let parsed = parse_card_reference("FAN_RUA1_B_LY_12_U_7").unwrap();
        assert_eq!(parsed.prefix, "FAN");
        assert_eq!(parsed.set, "RUA1");
        assert_eq!(parsed.faction, "LY");
        assert_eq!(parsed.family_number, "12");
        assert_eq!(parsed.unique_id, 7);
        assert_eq!(parsed.reference(), "FAN_RUA1_B_LY_12_U_7");

        let path = Path::new("json/RUA1/LY/12/FAN_RUA1_B_LY_12_U_7.json");
        let parsed_path = parse_card_path(path, "RUA1").unwrap();
        assert_eq!(parsed_path, parsed);
    }
}
