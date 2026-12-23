use mail_parser::Charset;

const POLISH: &str = "ąćęłńóśźżĄĆĘŁŃÓŚŹŻ";

/// Text of bytes whose transfer encoding is already removed, and whether some of it may be wrong.
/// A declared charset is followed unless the bytes prove that it cannot be right.
pub(super) fn decode(bytes: &[u8], label: Option<&str>) -> (String, bool) {
    let label = label.map(str::trim).filter(|label| !label.is_empty());
    let declared = label.and_then(|label| Some((label, Charset::from_label(label.as_bytes())?)));
    if let Some((label, charset)) = declared
        && !label_is_wrong(label, charset, bytes)
    {
        let input = match charset {
            Charset::Utf8 => cut_truncated_tail(bytes),
            _ => bytes,
        };
        let (text, malformed) = charset.decode_checked(input);
        return (text.into_owned(), malformed || input.len() < bytes.len());
    }
    let (text, cut) = guess(bytes);
    (text, cut || (label.is_some() && declared.is_none()))
}

/// Strict UTF-8, then windows-1250 against ISO-8859-2 by the count of Polish letters. The flag
/// says that a character cut at the end was dropped.
pub(super) fn guess(bytes: &[u8]) -> (String, bool) {
    let cut = cut_truncated_tail(bytes);
    // why: a lone trailing 0xF3 is also how a windows-1250 "ó" looks, so a cut tail counts only
    // when earlier bytes already proved UTF-8
    let proven = cut.len() == bytes.len() || !cut.is_ascii();
    if let (true, Ok(text)) = (proven, std::str::from_utf8(cut)) {
        return (text.to_owned(), cut.len() < bytes.len());
    }
    let polish = |text: &str| text.chars().filter(|&c| POLISH.contains(c)).count();
    let windows = Charset::Windows1250.decode(bytes);
    let latin = Charset::Iso8859_2.decode(bytes);
    // why: on a tie windows-1250 wins, as it also maps the punctuation at 0x80..0x9F
    if polish(&latin) > polish(&windows) {
        (latin.into_owned(), false)
    } else {
        (windows.into_owned(), false)
    }
}

fn label_is_wrong(label: &str, charset: Charset, bytes: &[u8]) -> bool {
    if bytes.is_ascii() {
        return false;
    }
    match charset {
        Charset::Utf8 => std::str::from_utf8(cut_truncated_tail(bytes)).is_err(),
        // why: 0x80..0x9F are control codes in ISO-8859-2, so this is windows-1250
        Charset::Iso8859_2 => bytes.iter().any(|b| (0x80..=0x9F).contains(b)),
        // why: `us-ascii`, `iso-8859-1` and `windows-1252` all arrive here and never fail to
        // decode; genuine Western mail uses them too, so only strong evidence overrides them
        Charset::Windows1252 => {
            label.to_ascii_lowercase().contains("ascii")
                || std::str::from_utf8(cut_truncated_tail(bytes)).is_ok()
                || has_polish_byte_inside_word(bytes)
        }
        _ => false,
    }
}

// why: these bytes are `ą ł ś ź ż` in windows-1250 or ISO-8859-2 and symbols in windows-1252
fn has_polish_byte_inside_word(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|w| {
        w[0].is_ascii_alphabetic()
            && matches!(w[1], 0xB1 | 0xB3 | 0xB6 | 0xB9 | 0xBC | 0xBF)
            && w[2].is_ascii_alphabetic()
    })
}

fn cut_truncated_tail(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    }
}
