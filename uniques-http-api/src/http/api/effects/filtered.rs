use index_core::effect_text::EffectElementType;

use crate::http::api::error::{bad_request, ApiResult};
use crate::index::unified_effects::Region;

pub(crate) fn parse_editing(editing: &str) -> ApiResult<(EffectElementType, Region)> {
    let (part_str, slot_str) = editing.split_once(':').ok_or_else(|| {
        bad_request(format!(
            "invalid editing '{editing}': expected '<part>:<slot>' (e.g. trigger:0)"
        ))
    })?;

    let part = match part_str.trim() {
        "trigger" => EffectElementType::Trigger,
        "condition" => EffectElementType::Condition,
        "output" => EffectElementType::Output,
        other => {
            return Err(bad_request(format!(
                "invalid editing part '{other}': expected 'trigger', 'condition', or 'output'"
            )));
        }
    };

    let region = match slot_str.trim() {
        "support" => Region::Support,
        s => {
            let n = s.parse::<u32>().map_err(|_| {
                bad_request(format!(
                    "invalid editing slot '{s}': expected a main-effect slot index or 'support'"
                ))
            })?;
            Region::Main(n)
        }
    };

    Ok((part, region))
}

/// Returns clones of the two buckets that are *not* the edited part.
pub(crate) fn other_two_buckets(
    part: EffectElementType,
    t: &[u32],
    c: &[u32],
    o: &[u32],
) -> (Vec<u32>, Vec<u32>) {
    match part {
        EffectElementType::Trigger => (c.to_vec(), o.to_vec()),
        EffectElementType::Condition => (t.to_vec(), o.to_vec()),
        EffectElementType::Output => (t.to_vec(), c.to_vec()),
    }
}
