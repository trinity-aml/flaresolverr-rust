//! Reading JSON that a browser produced.

use serde::de::DeserializeOwned;

/// Parses JSON whose strings may hold unpaired UTF-16 surrogates.
///
/// A JavaScript string can contain half of a surrogate pair, and drivers pass
/// it on as `\ud83d` (or as raw bytes that are not UTF-8). Strict parsing would
/// lose the whole page because of one broken character; it becomes U+FFFD.
pub fn from_browser<T: DeserializeOwned>(data: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(data).or_else(|err| {
        let text = String::from_utf8_lossy(data);
        let repaired = repair_surrogates(&text);
        // Nothing to repair means the first error was the real one.
        if repaired == text.as_bytes() && matches!(text, std::borrow::Cow::Borrowed(_)) {
            return Err(err);
        }
        serde_json::from_slice(&repaired)
    })
}

fn repair_surrogates(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        let taken = match (unicode_escape(bytes, at), unicode_escape(bytes, at + 6)) {
            (Some(0xD800..=0xDBFF), Some(0xDC00..=0xDFFF)) => 12,
            (Some(0xD800..=0xDFFF), _) => {
                out.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            (Some(_), _) => 6,
            // Any other escape is two bytes; "\\" must not start a new one.
            (None, _) => 2,
        };
        let end = (at + taken).min(bytes.len());
        out.extend_from_slice(&bytes[at..end]);
        at = end;
    }
    out
}

fn unicode_escape(bytes: &[u8], at: usize) -> Option<u16> {
    let digits = bytes.get(at..at + 6)?.strip_prefix(b"\\u")?;
    let digits = std::str::from_utf8(digits).ok()?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::from_browser;

    #[test]
    fn unpaired_surrogates_are_replaced() {
        for (raw, want) in [
            (r#""a\ud83db""#, "a\u{fffd}b"),
            (r#""\ude00\ud83d\ude00""#, "\u{fffd}😀"),
            (r#""\ud83d\ud83d\ude00""#, "\u{fffd}😀"),
            (r#""\\ud83d \ud83d""#, "\\ud83d \u{fffd}"),
            (r#""\n\"\u0041""#, "\n\"A"),
        ] {
            assert_eq!(
                from_browser::<String>(raw.as_bytes()).unwrap(),
                want,
                "{raw}"
            );
        }
        let raw = from_browser::<String>(b"\"a\xed\xa0\xbdb\"").unwrap();
        assert!(raw.starts_with('a') && raw.ends_with('b'), "{raw}");
    }

    #[test]
    fn broken_json_is_still_an_error() {
        for raw in ["", "{", "\"\\", "\"\\ud83d", "<html>"] {
            assert!(
                from_browser::<serde_json::Value>(raw.as_bytes()).is_err(),
                "{raw}"
            );
        }
    }
}
