//! Folder names: modified UTF-7 (RFC 3501 5.1.3), which Gmail labels use too, and the usual names
//! that stand in for a role the server does not mark.

pub(crate) const USUAL_TRASH: [&str; 2] = ["Trash", "Kosz"];

/// What the usual names are compared with: the name of a folder directly under `INBOX` without
/// that parent, and any other name as it is.
pub(crate) fn usual_leaf<'a>(name: &'a str, delimiter: Option<&str>) -> &'a str {
    delimiter
        .and_then(|delimiter| name.split_once(delimiter))
        .filter(|(parent, _)| parent.eq_ignore_ascii_case("INBOX"))
        .map_or(name, |(_, leaf)| leaf)
}

pub(crate) fn is_one_of(leaf: &str, names: &[&str]) -> bool {
    names.iter().any(|name| leaf.eq_ignore_ascii_case(name))
}

/// The readable form of a name. A name that is not valid modified UTF-7 is returned unchanged.
pub(super) fn decode(raw: &str) -> String {
    try_decode(raw).unwrap_or_else(|| raw.to_owned())
}

fn try_decode(raw: &str) -> Option<String> {
    let mut decoded = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((plain, shifted)) = rest.split_once('&') {
        decoded.push_str(plain);
        let (encoded, after) = shifted.split_once('-')?;
        if encoded.is_empty() {
            decoded.push('&');
        } else {
            decoded.push_str(&utf16_from_base64(encoded)?);
        }
        rest = after;
    }
    decoded.push_str(rest);
    Some(decoded)
}

fn utf16_from_base64(encoded: &str) -> Option<String> {
    let mut units = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for byte in encoded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b',' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 16 {
            count -= 16;
            units.push(u16::try_from((bits >> count) & 0xFFFF).ok()?);
        }
    }
    if bits & ((1 << count) - 1) != 0 {
        return None;
    }
    String::from_utf16(&units).ok()
}
