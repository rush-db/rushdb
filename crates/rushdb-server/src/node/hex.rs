//! Record ids in hex, and the names of logical and JSON types.

pub fn hex_simple(id: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    id.iter().fold(String::with_capacity(32), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Format compact record identity bytes as the canonical dashed UUID string.
pub(super) fn dashed_from_hex(hex: &str) -> String {
    let b = hex.as_bytes();
    let mut out = String::with_capacity(36);
    for (i, &c) in b.iter().enumerate() {
        if i == 8 || i == 12 || i == 16 || i == 20 {
            out.push('-');
        }
        out.push(c as char);
    }
    out
}

pub(super) fn bytes_from_hex(hex: &str) -> Result<[u8; 16], String> {
    // accept dashed UUIDs and compact hex alike
    let hex: String = hex.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err("id must be a 32-char hex string (or dashed UUID)".into());
    }
    let mut out = [0u8; 16];
    if hex.len() != 32 {
        return Err(format!("id length wrong: {}", hex.len()));
    }
    for (i, byte) in out.iter_mut().enumerate() {
        let hi = hex_byte(hex.as_bytes()[i * 2])?;
        let lo = hex_byte(hex.as_bytes()[i * 2 + 1])?;
        *byte = (hi << 4) | lo;
    }
    Ok(out)
}

pub(super) fn type_name_str(ty: rushdb_types::model::LogicalType) -> String {
    ty.api_name().to_string()
}

/// Canonical logical type name for E8 sibling flags. Unlike `type_name_str`
/// (the display vocabulary, where int and float collapse to `number`), this
/// preserves the exact split so an int/float coexistence is detectable.
pub(super) fn logical_type_name(ty: rushdb_types::model::LogicalType) -> String {
    ty.name().to_string()
}

pub(super) fn schema_json_type(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(values) => {
            let item_type = values
                .iter()
                .find(|value| !value.is_null())
                .map_or_else(|| "unknown".to_string(), schema_json_type);
            format!("{item_type}[]")
        }
        value => rushdb_types::value::json_type_name(value).to_string(),
    }
}

pub(super) fn hex_byte(c: u8) -> Result<u8, String> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("invalid hex byte '{c}'")),
    }
}
