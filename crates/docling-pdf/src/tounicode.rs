use std::collections::HashMap;

/// Entries one ToUnicode CMap may define. A font has at most 65 536 glyphs;
/// twice that leaves room for a CMap that maps codes it never uses. (Here
/// and not in `limits.rs`: the build script compiles this file too.)
const MAX_ENTRIES: usize = 1 << 17;

/// Parse a ToUnicode CMap's `bfchar` / `bfrange` sections into code→string.
pub(crate) fn parse_tounicode(data: &[u8]) -> HashMap<u32, String> {
    let text = String::from_utf8_lossy(data);
    let mut map = HashMap::new();
    let hex = |s: &str| -> Option<Vec<u16>> {
        let s = s.trim();
        if !s.starts_with('<') || !s.ends_with('>') {
            return None;
        }
        // ISO 32000-1 §7.3.4.3: white space inside a hex string is ignored and
        // a missing final digit is 0 (#1235). Producers write `< 0061>` or
        // split a surrogate pair `<D835 DC9A>`; pairing the raw characters
        // shifted every digit after the space (`< 0061>` → U+0006). Same
        // nibble reader as the renderer's CMap tokenizer (`render/font/cmap.rs`).
        let mut bytes = Vec::new();
        let mut high: Option<u8> = None;
        for c in s[1..s.len() - 1].bytes() {
            let Some(v) = (c as char).to_digit(16) else {
                continue;
            };
            match high.take() {
                None => high = Some(v as u8),
                Some(h) => bytes.push((h << 4) | v as u8),
            }
        }
        if let Some(h) = high {
            bytes.push(h << 4);
        }
        Some(
            bytes
                .chunks(2)
                .map(|c| {
                    if c.len() == 2 {
                        u16::from_be_bytes([c[0], c[1]])
                    } else {
                        c[0] as u16
                    }
                })
                .collect(),
        )
    };
    // None for a lone surrogate, which leaves the code unmapped.
    let u16s_to_string = |u: &[u16]| {
        char::decode_utf16(u.iter().copied())
            .collect::<Result<String, _>>()
            .ok()
    };
    let code_of = |u: &[u16]| u.iter().fold(0u32, |acc, &x| (acc << 16) | x as u32);

    // Tokenize by structure, not whitespace: CMap hex groups are often written
    // back-to-back with no separators (`<21><21><0054>`), so scan for `<…>`
    // groups, `[`/`]` brackets, and bareword keywords.
    let tokens: Vec<String> = {
        let bytes = text.as_bytes();
        let mut toks = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_whitespace() {
                i += 1;
            } else if c == b'<' {
                let start = i;
                while i < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
                i += 1; // include '>'
                toks.push(String::from_utf8_lossy(&bytes[start..i.min(bytes.len())]).into_owned());
            } else if c == b'[' || c == b']' {
                toks.push((c as char).to_string());
                i += 1;
            } else {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'<'
                    && bytes[i] != b'['
                    && bytes[i] != b']'
                {
                    i += 1;
                }
                toks.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
            }
        }
        toks
    };
    let tokens: Vec<&str> = tokens.iter().map(|s| s.as_str()).collect();
    let mut i = 0;
    // A font has at most 65 536 glyphs, so a CMap that defines more entries
    // than [`MAX_ENTRIES`] is not describing one:
    // each `bfrange` was already held to 65 536 codes, but nothing held the
    // number of ranges, and a thousand of them over a four-byte code space
    // is tens of millions of strings from a few kilobytes.
    while i < tokens.len() && map.len() < MAX_ENTRIES {
        match tokens[i] {
            "beginbfchar" => {
                i += 1;
                while i + 1 < tokens.len() && tokens[i] != "endbfchar" {
                    if let (Some(src), Some(s)) = (
                        hex(tokens[i]),
                        hex(tokens[i + 1]).and_then(|d| u16s_to_string(&d)),
                    ) {
                        map.insert(code_of(&src), s);
                    }
                    i += 2;
                }
            }
            "beginbfrange" => {
                i += 1;
                while i + 2 < tokens.len() && tokens[i] != "endbfrange" {
                    let (Some(lo), Some(hi)) = (hex(tokens[i]), hex(tokens[i + 1])) else {
                        i += 1;
                        continue;
                    };
                    let lo = code_of(&lo);
                    let hi = code_of(&hi);
                    if tokens[i + 2] == "[" {
                        // `<lo> <hi> [ <d0> <d1> ... ]`: one dst per code in the range.
                        let mut j = i + 3;
                        let mut code = lo;
                        while j < tokens.len() && tokens[j] != "]" {
                            if let Some(s) = hex(tokens[j]).and_then(|d| u16s_to_string(&d)) {
                                map.insert(code, s);
                            }
                            code += 1;
                            j += 1;
                        }
                        i = j + 1;
                    } else if let Some(mut dst) = hex(tokens[i + 2]) {
                        // Increment the last unit for at most 65,536 codes; the
                        // range ends where it overflows or stops being UTF-16.
                        let room = MAX_ENTRIES.saturating_sub(map.len());
                        for code in (lo..=hi).take(0x10000.min(room)) {
                            let Some(s) = u16s_to_string(&dst) else { break };
                            map.insert(code, s);
                            match dst.last_mut() {
                                Some(unit) if *unit < u16::MAX => *unit += 1,
                                Some(_) => break,
                                None => {}
                            }
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::parse_tounicode;

    /// #1235: white space inside a destination hex string is skipped
    /// (ISO 32000-1 §7.3.4.3) — a leading space, a ligature, and a surrogate
    /// pair split in two — and an odd final digit is padded with 0.
    #[test]
    fn tounicode_hex_with_whitespace() {
        let cmap = b"1 begincodespacerange <00><FF> endcodespacerange\n\
                     4 beginbfchar\n<61>< 0061>\n<01>< 00660069>\n<02><D835 DC9A>\n\
                     <03><0\n04 1>\nendbfchar\n\
                     1 beginbfrange\n<10> <11> < 004 >\nendbfrange\n";
        let map = parse_tounicode(cmap);
        assert_eq!(map[&0x61], "a");
        assert_eq!(map[&0x01], "fi");
        assert_eq!(map[&0x02], "\u{1D49A}");
        assert_eq!(map[&0x03], "A");
        assert_eq!(map[&0x10], "@");
        assert_eq!(map[&0x11], "A");
    }
}
