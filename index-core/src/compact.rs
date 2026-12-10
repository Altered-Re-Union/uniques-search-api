use crate::card::{CardEffect, CardJson};
use crate::path::ParsedCardPath;
use anyhow::{anyhow, Context, Result};
use std::path::Path;

/// Number of main-effect groups stored per unique card in the compact record (`M1..M4`).
pub const MAIN_EFFECT_COUNT: usize = 4;

/// Fixed-size compact representation of a card, matching the 36-byte record layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactCardFields {
    pub faction_code: u8,                          // 0..=6
    pub main_cost: u8,                             // 0..=15
    pub recall_cost: u8,                           // 0..=15
    pub mountain_power: u8,                        // 0..=15
    pub ocean_power: u8,                           // 0..=15
    pub forest_power: u8,                          // 0..=15
    pub main_effect: [[u16; 3]; MAIN_EFFECT_COUNT], // [group][T,C,O], 0..=65535 (u16)
    pub echo_effect: [u16; 3],                     // [T,C,O], 0..=65535 (u16)
}

fn id_gd_to_u16(id_gd: u32, slot: &str) -> Result<u16> {
    u16::try_from(id_gd).map_err(|_| {
        anyhow!(
            "idGd {id_gd} in {slot} exceeds compact card record u16 maximum ({})",
            u16::MAX
        )
    })
}

pub const RECORD_SIZE: usize = 36;

/// Map `mainFaction.reference` to the on-disk faction code (`0` = unknown).
pub fn faction_code_from_reference(reference: &str) -> u8 {
    match reference {
        "AX" => 1,
        "BR" => 2,
        "LY" => 3,
        "MU" => 4,
        "OR" => 5,
        "YZ" => 6,
        _ => 0,
    }
}

/// Inverse of [`faction_code_from_reference`].
pub fn faction_reference_from_code(code: u8) -> Option<&'static str> {
    match code {
        1 => Some("AX"),
        2 => Some("BR"),
        3 => Some("LY"),
        4 => Some("MU"),
        5 => Some("OR"),
        6 => Some("YZ"),
        _ => None,
    }
}

/// Extract compact fields from an already-parsed card.
///
/// Returns an error if any effect fragment `idGd` exceeds `u16::MAX` (65535), preventing silent
/// truncation in the 32-byte compact record format.
pub fn compact_fields_from_card(card: &CardJson) -> Result<CompactCardFields> {
    // Faction: mainFaction.reference only (not path faction).
    let faction_code = card
        .main_faction
        .as_ref()
        .and_then(|mf| mf.reference.as_deref())
        .map(faction_code_from_reference)
        .unwrap_or(0);

    let mut main_cost: u8 = 0;
    let mut recall_cost: u8 = 0;
    let mut mountain_power: u8 = 0;
    let mut ocean_power: u8 = 0;
    let mut forest_power: u8 = 0;

    let mut main_effect: [[u16; 3]; MAIN_EFFECT_COUNT] = [[0; 3]; MAIN_EFFECT_COUNT];
    let mut echo_effect: [u16; 3] = [0; 3];

    for element in &card.card_elements {
        let elem_type = element
            .card_element_type
            .as_ref()
            .and_then(|t| t.reference.as_ref())
            .map(String::as_str);

        match elem_type {
            Some("MAIN_COST") => {
                if let Some(v) = &element.value {
                    if let Ok(n) = v.parse::<u8>() {
                        main_cost = n;
                    }
                }
            }
            Some("RECALL_COST") => {
                if let Some(v) = &element.value {
                    if let Ok(n) = v.parse::<u8>() {
                        recall_cost = n;
                    }
                }
            }
            Some("MOUNTAIN_POWER") => {
                if let Some(v) = &element.value {
                    if let Ok(n) = v.parse::<u8>() {
                        mountain_power = n;
                    }
                }
            }
            Some("OCEAN_POWER") => {
                if let Some(v) = &element.value {
                    if let Ok(n) = v.parse::<u8>() {
                        ocean_power = n;
                    }
                }
            }
            Some("FOREST_POWER") => {
                if let Some(v) = &element.value {
                    if let Ok(n) = v.parse::<u8>() {
                        forest_power = n;
                    }
                }
            }
            Some("MAIN_EFFECT") => {
                for (group_idx, display) in element
                    .card_effect_displays
                    .iter()
                    .take(MAIN_EFFECT_COUNT)
                    .enumerate()
                {
                    if let Some(effect) = &display.card_effect {
                        set_group_from_effect(&mut main_effect[group_idx], effect)?;
                    }
                }
            }
            Some("ECHO_EFFECT") => {
                let mut trigger: u16 = 0;
                let mut condition: u16 = 0;
                let mut output: u16 = 0;

                for display in &element.card_effect_displays {
                    if let Some(effect) = &display.card_effect {
                        for node in &effect.card_effect_elements {
                            let id = id_gd_to_u16(node.id_gd, "ECHO_EFFECT")?;
                            let kind = node.element_type.as_deref().unwrap_or_default();
                            match kind {
                                "TRIGGER" if trigger == 0 => trigger = id,
                                "CONDITION" if condition == 0 => condition = id,
                                "OUTPUT" if output == 0 => output = id,
                                _ => {}
                            }
                        }
                    }
                }

                echo_effect = [trigger, condition, output];
            }
            _ => {}
        }
    }

    Ok(CompactCardFields {
        faction_code,
        main_cost,
        recall_cost,
        mountain_power,
        ocean_power,
        forest_power,
        main_effect,
        echo_effect,
    })
}

/// Read, parse, and extract compact fields (convenience for callers that only need compact data).
pub fn extract_compact_fields(path: &Path, parsed_path: &ParsedCardPath) -> Result<CompactCardFields> {
    let _ = parsed_path;
    let card = crate::card::load_card(path, None)?;
    compact_fields_from_card(&card)
}

fn set_group_from_effect(slot: &mut [u16; 3], effect: &CardEffect) -> Result<()> {
    let mut trigger: u16 = 0;
    let mut condition: u16 = 0;
    let mut output: u16 = 0;

    for node in &effect.card_effect_elements {
        let id = id_gd_to_u16(node.id_gd, "MAIN_EFFECT")?;
        let kind = node.element_type.as_deref().unwrap_or_default();
        match kind {
            "TRIGGER" if trigger == 0 => trigger = id,
            "CONDITION" if condition == 0 => condition = id,
            "OUTPUT" if output == 0 => output = id,
            _ => {}
        }
    }

    slot[0] = trigger;
    slot[1] = condition;
    slot[2] = output;
    Ok(())
}

// --- Binary encoding / writing ---

pub fn decode_record(buf: &[u8; RECORD_SIZE]) -> CompactCardFields {
    let read_u16 = |idx: usize| -> u16 {
        let base = 6 + idx * 2;
        u16::from_le_bytes([buf[base], buf[base + 1]])
    };

    CompactCardFields {
        faction_code: buf[0],
        main_cost: buf[1],
        recall_cost: buf[2],
        mountain_power: buf[3],
        ocean_power: buf[4],
        forest_power: buf[5],
        main_effect: [
            [read_u16(0), read_u16(1), read_u16(2)],
            [read_u16(3), read_u16(4), read_u16(5)],
            [read_u16(6), read_u16(7), read_u16(8)],
            [read_u16(9), read_u16(10), read_u16(11)],
        ],
        echo_effect: [read_u16(12), read_u16(13), read_u16(14)],
    }
}

pub fn remap_id_gd_fields(
    fields: &mut CompactCardFields,
    remap: &std::collections::BTreeMap<u32, u32>,
) -> Result<()> {
    if remap.is_empty() {
        return Ok(());
    }
    let remap_one = |id: u16, slot: &str| -> Result<u16> {
        if id == 0 {
            return Ok(0);
        }
        let u = id as u32;
        let target = remap.get(&u).copied().unwrap_or(u);
        id_gd_to_u16(target, slot)
    };

    for group in &mut fields.main_effect {
        for slot in group.iter_mut() {
            *slot = remap_one(*slot, "MAIN_EFFECT remap")?;
        }
    }
    for slot in &mut fields.echo_effect {
        *slot = remap_one(*slot, "ECHO_EFFECT remap")?;
    }
    Ok(())
}

pub fn encode_record(fields: &CompactCardFields) -> [u8; RECORD_SIZE] {
    let mut buf = [0u8; RECORD_SIZE];

    buf[0] = fields.faction_code;
    buf[1] = fields.main_cost;
    buf[2] = fields.recall_cost;
    buf[3] = fields.mountain_power;
    buf[4] = fields.ocean_power;
    buf[5] = fields.forest_power;

    let ids: [u16; 15] = [
        fields.main_effect[0][0], fields.main_effect[0][1], fields.main_effect[0][2],
        fields.main_effect[1][0], fields.main_effect[1][1], fields.main_effect[1][2],
        fields.main_effect[2][0], fields.main_effect[2][1], fields.main_effect[2][2],
        fields.main_effect[3][0], fields.main_effect[3][1], fields.main_effect[3][2],
        fields.echo_effect[0], fields.echo_effect[1], fields.echo_effect[2],
    ];

    let mut offset = 6;
    for id in ids {
        let bytes = id.to_le_bytes();
        buf[offset] = bytes[0];
        buf[offset + 1] = bytes[1];
        offset += 2;
    }

    buf
}

pub fn write_compact_records(
    path: &Path,
    total_bit_span: u32,
    cards: &[(u32, CompactCardFields)],
) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;

    file.set_len((total_bit_span as u64) * RECORD_SIZE as u64)
        .with_context(|| format!("set_len {}", path.display()))?;

    for (card_index, fields) in cards {
        let offset = (*card_index as u64) * RECORD_SIZE as u64;
        file.seek(SeekFrom::Start(offset))
            .with_context(|| format!("seek {} to {}", path.display(), offset))?;
        file.write_all(&encode_record(fields))
            .with_context(|| format!("write record at {} in {}", offset, path.display()))?;
    }

    Ok(())
}

// --- Read-side view ---

pub struct CompactCardView<'a> {
    buf: &'a [u8; RECORD_SIZE],
}

impl<'a> CompactCardView<'a> {
    pub fn from_data(data: &'a [u8], card_index: u32) -> Option<Self> {
        let offset = card_index as usize * RECORD_SIZE;
        let slice = data.get(offset..offset + RECORD_SIZE)?;
        let buf: &[u8; RECORD_SIZE] = slice.try_into().ok()?;
        Some(Self { buf })
    }

    pub fn faction_code(&self) -> u8 {
        self.buf[0]
    }
    pub fn main_cost(&self) -> u8 {
        self.buf[1]
    }
    pub fn recall_cost(&self) -> u8 {
        self.buf[2]
    }
    pub fn mountain_power(&self) -> u8 {
        self.buf[3]
    }
    pub fn ocean_power(&self) -> u8 {
        self.buf[4]
    }
    pub fn forest_power(&self) -> u8 {
        self.buf[5]
    }

    pub fn id_gd(&self, idx: usize) -> u16 {
        let base = 6 + idx * 2;
        u16::from_le_bytes([self.buf[base], self.buf[base + 1]])
    }

    pub fn main_effect_group(&self, group: usize) -> [u16; 3] {
        let base = group * 3;
        [self.id_gd(base), self.id_gd(base + 1), self.id_gd(base + 2)]
    }

    pub fn echo_effect(&self) -> [u16; 3] {
        [self.id_gd(12), self.id_gd(13), self.id_gd(14)]
    }

    pub fn as_bytes(&self) -> &'a [u8; RECORD_SIZE] {
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::{CardEffect, CardEffectDisplay, CardEffectElement, CardElement, CardElementType};

    fn card_with_effect(slot: &str, id_gd: u32) -> CardJson {
        CardJson {
            name: None,
            translations: None,
            illustrator: None,
            card_sub_types: vec![],
            card_set: None,
            main_faction: None,
            card_elements: vec![CardElement {
                card_element_type: Some(CardElementType {
                    reference: Some(slot.to_string()),
                }),
                value: None,
                card_effect_displays: vec![CardEffectDisplay {
                    card_effect: Some(CardEffect {
                        card_effect_elements: vec![CardEffectElement {
                            id_gd,
                            element_type: Some("OUTPUT".to_string()),
                            text: None,
                            translations: None,
                        }],
                    }),
                }],
            }],
            is_banned: false,
            is_errated: false,
            is_suspended: false,
            card_family_id: None,
            collector_number_formatted: None,
        }
    }

    #[test]
    fn compact_fields_rejects_id_gd_above_u16_max() {
        let ok_card = card_with_effect("MAIN_EFFECT", u16::MAX as u32);
        let fields = compact_fields_from_card(&ok_card).expect("u16::MAX fits");
        assert_eq!(fields.main_effect[0][2], u16::MAX);

        let err_main = compact_fields_from_card(&card_with_effect("MAIN_EFFECT", 65_536));
        assert!(err_main.is_err(), "idGd > u16::MAX in MAIN_EFFECT must fail");

        let err_echo = compact_fields_from_card(&card_with_effect("ECHO_EFFECT", 100_000));
        assert!(err_echo.is_err(), "idGd > u16::MAX in ECHO_EFFECT must fail");
    }

    #[test]
    fn remap_id_gd_fields_rejects_target_above_u16_max() {
        let mut fields = CompactCardFields {
            faction_code: 1,
            main_cost: 2,
            recall_cost: 2,
            mountain_power: 1,
            ocean_power: 1,
            forest_power: 1,
            main_effect: [[0, 0, 42], [0; 3], [0; 3], [0; 3]],
            echo_effect: [0; 3],
        };
        let remap = std::collections::BTreeMap::from([(42u32, 70_000u32)]);
        assert!(remap_id_gd_fields(&mut fields, &remap).is_err());
    }

    #[test]
    fn encode_decode_roundtrip_preserves_four_main_effects_and_echo() {
        let fields = CompactCardFields {
            faction_code: 5,
            main_cost: 3,
            recall_cost: 3,
            mountain_power: 2,
            ocean_power: 1,
            forest_power: 4,
            main_effect: [
                [23, 191, 46],
                [22, 191, 1817],
                [22, 353, 402],
                [22, 662, 56],
            ],
            echo_effect: [192, 191, 66],
        };
        let encoded = encode_record(&fields);
        assert_eq!(encoded.len(), RECORD_SIZE);
        assert_eq!(decode_record(&encoded), fields);

        let view = CompactCardView::from_data(&encoded, 0).expect("view");
        assert_eq!(view.main_effect_group(0), [23, 191, 46]);
        assert_eq!(view.main_effect_group(1), [22, 191, 1817]);
        assert_eq!(view.main_effect_group(2), [22, 353, 402]);
        assert_eq!(view.main_effect_group(3), [22, 662, 56]);
        assert_eq!(view.echo_effect(), [192, 191, 66]);
    }
}
