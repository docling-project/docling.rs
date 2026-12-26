//! No input may panic the converter — and the cheapest way to make a Rust
//! text parser panic is a multi-byte character where it expected ASCII: a
//! `&s[..n]`, `&s[a..b]` or `split_at(n)` whose offset was computed in bytes
//! lands inside the character (#1421: `[a](é:/)`; then SYLK's `C;é`, an
//! MHTML `start="é日"`, a `Content-Location: file:///%日a`, a DrawingML
//! `<a:srgbClr val="aéaaa"/>` — one bug class, found one report at a time).
//!
//! So the class is tested, not only the reports. Every model-free fixture
//! of the corpus is converted again after some of its ASCII became
//! multi-byte — the text itself for a text format, the XML parts for a ZIP
//! container (OOXML, ODF, EPUB), the string tables of an OLE2 / CFB one
//! (`.doc`, `.xls`, `.msg`, Works, StarOffice …, [`mutate_cfb`]: characters
//! replaced in place, so the container still opens) — in two kinds of
//! mutant:
//!
//! - **named values** ([`mutate_values`]): the values of a third of the
//!   file's attributes, parameters and header fields, picked by name
//!   (`a:srgbClr@val`, `Content-Location`, a part's `Content-ID`,
//!   `DTSTART;TZID`), each replaced by one of the same byte length with
//!   a multi-byte character in it, or by a short hostile string. A few
//!   rounds cover every name the corpus has, the rare ones as often as the
//!   common ones;
//! - **positions** ([`mutate_positions`]): single characters replaced or
//!   inserted, mostly at the delimiters parsers cut at.
//!
//! A panic fails the test with the file, the mutant's seed and the message.
//! A conversion *error* is fine: a mutant may well be malformed. The seeds
//! are fixed, so a run is reproducible and CI checks the same mutants every
//! time; `DOCLING_RS_FUZZ_ROUNDS` runs more of them locally (default 4 per
//! file; 60 after touching a parser is a good habit). To look at a failure,
//! `DOCLING_RS_FUZZ_ONLY=<part of the path>` keeps the run to the files
//! that match and `DOCLING_RS_FUZZ_DUMP=<dir>` writes each panicking mutant
//! there.
//!
//! What it does not see: a value no fixture carries (the MHTML `start=`
//! parameter was one — `mhtml/sources/start_content_id.mhtml` and
//! `calendar/sources/parameters.ics` are seeds for such values, #1441), and
//! the binary formats outside CFB (iWork's protobuf, `.wpd`, Lotus …), whose
//! strings sit in structures no generic mutator can find. The 4 rounds CI
//! runs per file reach the common sites; `.github/workflows/fuzz.yml` runs
//! 60 every week, and the `clippy::string_slice` ratchet
//! (`scripts/ci/string_slice_ratchet.py`) holds the sites themselves.
//! The reported inputs themselves are pinned at the end.

use std::io::{Cursor, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, InputFormat, SourceDocument};

/// The characters put where ASCII stood: two, three and four bytes; a
/// combining mark and a zero-width space (no width of their own); a digit
/// that is not ASCII (`\d` matches it, `parse` does not); and letters whose
/// case mapping changes the byte length (`İ` → `i̇`, `ß` → `SS`, `ﬁ` → `FI`),
/// which breaks an offset found in a lowered copy and used on the original.
const MULTIBYTE: [&str; 10] = [
    "é", "ß", "日", "\u{301}", "🦀", "\u{200b}", "٣", "İ", "ﬁ", "\u{a0}",
];

/// One character for a run of ASCII of the same byte length (two, three,
/// four bytes).
const SAME_LENGTH: [&str; 4] = ["é", "٣", "日", "🦀"];

/// The bytes a parser cuts at: a mutation next to one of these lands at the
/// edge of a token (a scheme, an escape, an attribute value, a field).
const DELIMITERS: &[u8] = b"%:#\"'=;<>&/\\ ,|[]()*_`@!?~^{}$+-.\t\n";

/// The bytes that end a value: quotes, brackets, separators, whitespace.
const VALUE_END: &[u8] = b"\"'<>()[]{};,=&| \t\r\n";

/// Fixtures larger than this are skipped: the pass is about parsers'
/// offsets, which a small file exercises as well as a big one.
const MAX_BYTES: u64 = 96 * 1024;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize
    }

    /// True once in `n` draws.
    fn one_in(&mut self, n: usize) -> bool {
        self.next().is_multiple_of(n)
    }
}

/// A short value no parser expects: one to seven pieces, ASCII and
/// multi-byte mixed, with the characters value parsers look for (`%`, `#`,
/// `:`, `.`) among them — `%日a`, `é日`, `:é`, `٣٣`.
fn hostile(rng: &mut Rng) -> Vec<u8> {
    const PIECES: [&str; 16] = [
        "a", "a", "F", "1", "0", "%", "#", ":", ".", "/", "é", "日", "🦀", "٣", "ß", "\u{301}",
    ];
    (0..1 + rng.next() % 7)
        .flat_map(|_| PIECES[rng.next() % PIECES.len()].bytes())
        .collect()
}

/// A value of the same byte length as `original` with a multi-byte
/// character somewhere in it — `aéaaa` for `FF0000`: what gets past a length
/// check (`len() == 6`) and then cuts inside a character. `None` for a
/// one-byte value.
fn same_length(original: &[u8], rng: &mut Rng) -> Option<Vec<u8>> {
    let fits: Vec<&str> = SAME_LENGTH
        .iter()
        .copied()
        .filter(|c| c.len() <= original.len())
        .collect();
    let ch = fits.get(rng.next() % fits.len().max(1))?.as_bytes();
    let at = rng.next() % (original.len() - ch.len() + 1);
    // ASCII around the character: the original's where it is ASCII.
    let mut value: Vec<u8> = original
        .iter()
        .map(|&b| if b.is_ascii() { b } else { b'a' })
        .collect();
    value.splice(at..at + ch.len(), ch.iter().copied());
    Some(value)
}

/// The values a format names, as `(name, start, end)` byte ranges:
/// `key="value"` attributes and parameters, named `element@key` (XML, HTML,
/// a MIME header's `start="…"`), and `Key: value` header lines in the head
/// of the text.
fn named_values(bytes: &[u8]) -> Vec<(Vec<u8>, usize, usize)> {
    let ident = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-');
    let mut out = Vec::new();
    for i in 1..bytes.len().saturating_sub(1) {
        if bytes[i] != b'=' || !matches!(bytes[i + 1], b'"' | b'\'') {
            continue;
        }
        let Some(key_start) = (0..i).rev().take_while(|&k| ident(bytes[k])).last() else {
            continue;
        };
        let quote = bytes[i + 1];
        let start = i + 2;
        let Some(len) = bytes[start..].iter().position(|&b| b == quote) else {
            continue;
        };
        if len == 0 || len > 200 {
            continue;
        }
        // The element the attribute sits on, when there is one in reach.
        let element: &[u8] = (i.saturating_sub(2000)..key_start)
            .rev()
            .find(|&k| bytes[k] == b'<' || bytes[k] == b'>')
            .filter(|&k| bytes[k] == b'<')
            .map_or(&[], |k| {
                let name = bytes[k + 1..].iter().take_while(|&&b| ident(b)).count();
                &bytes[k + 1..k + 1 + name]
            });
        let mut name = element.to_vec();
        name.push(b'@');
        name.extend_from_slice(&bytes[key_start..i]);
        out.push((name, start, start + len));
    }
    // Unquoted parameters: `;KEY=value` up to the next `;`, `:`, `,`, quote
    // or line end — an iCalendar / vCard property's (`DTSTART;TZID=…`,
    // `ATTENDEE;CN=…;PARTSTAT=…`) and a MIME header's (`charset=utf-8`),
    // named by the property or header they sit on (`DTSTART;TZID`).
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] != b';' {
            continue;
        }
        // A MIME header puts a space after the `;`.
        let key_start = i
            + 1
            + bytes[i + 1..]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count();
        let mut key_end = key_start;
        while key_end < bytes.len()
            && (bytes[key_end].is_ascii_alphanumeric() || bytes[key_end] == b'-')
        {
            key_end += 1;
        }
        if key_end == key_start || bytes.get(key_end) != Some(&b'=') {
            continue;
        }
        let start = key_end + 1;
        if matches!(bytes.get(start), Some(b'"' | b'\'') | None) {
            continue; // quoted: the attribute scan above has it
        }
        let len = bytes[start..]
            .iter()
            .take(200)
            .take_while(|&&b| !matches!(b, b';' | b':' | b',' | b'"' | b'\'' | b'\r' | b'\n'))
            .count();
        if len == 0 {
            continue;
        }
        let line_start = bytes[..i]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |n| n + 1);
        let property: Vec<u8> = bytes[line_start..i]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-')
            .copied()
            .collect();
        let mut name = property;
        name.push(b';');
        name.extend_from_slice(&bytes[key_start..key_end]);
        out.push((name, start, start + len));
    }
    // Header lines: `Name: value` (or a content line's `NAME;params:value`)
    // at a line start — in the head of the text, and in the header block of
    // each MIME part (from a `--boundary` line to the first blank line), where
    // a `Content-ID` or a part's `Content-Location` lives.
    let head = bytes.len().min(8192);
    let mut in_part_header = false;
    let mut line = 0;
    while line < bytes.len() {
        let end = bytes[line..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |n| line + n);
        let text = &bytes[line..end];
        let blank = text.iter().all(|b| b.is_ascii_whitespace());
        if text.starts_with(b"--") && !blank {
            in_part_header = true;
            line = end + 1;
            continue;
        }
        if blank {
            in_part_header = false;
        }
        if line < head || in_part_header {
            let name = text
                .iter()
                .take_while(|b| b.is_ascii_alphabetic() || **b == b'-')
                .count();
            // `NAME;PARAM=…:value`: the value starts after the parameters.
            let colon = match text.get(name) {
                Some(b':') => Some(name),
                // The first `:` outside a quoted parameter value.
                Some(b';') => {
                    let mut quoted = false;
                    text[name..]
                        .iter()
                        .position(|&b| {
                            quoted ^= b == b'"';
                            b == b':' && !quoted
                        })
                        .map(|n| name + n)
                }
                _ => None,
            };
            if let Some(colon) = colon.filter(|_| name > 1) {
                let mut start = line + colon + 1;
                while start < end && bytes[start] == b' ' {
                    start += 1;
                }
                let stop = if end > start && bytes[end - 1] == b'\r' {
                    end - 1
                } else {
                    end
                };
                if stop > start {
                    out.push((bytes[line..line + name].to_vec(), start, stop));
                }
            }
        }
        line = end + 1;
    }
    out
}

/// `text` with every value of about a third of its names
/// ([`named_values`]) replaced — by one of its own byte length
/// ([`same_length`]) two times in three, else by a [`hostile`] one.
/// Namespace declarations are left alone: a mutant that no longer parses
/// as XML tests nothing. `None` when the text names no value.
fn mutate_values(text: &str, rng: &mut Rng) -> Option<String> {
    let mut bytes = text.as_bytes().to_vec();
    let mut values = named_values(&bytes);
    values.retain(|(name, ..)| !name.windows(6).any(|w| w == b"@xmlns"));
    // A header line's range can hold a parameter's: keep the ranges apart.
    values.sort_by_key(|v| (v.1, v.2));
    let mut last_end = 0;
    values.retain(|v| {
        let apart = v.1 >= last_end;
        if apart {
            last_end = v.2;
        }
        apart
    });
    let mut names: Vec<Vec<u8>> = values.iter().map(|v| v.0.clone()).collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        return None;
    }
    let mut picked: Vec<Vec<u8>> = names.iter().filter(|_| rng.one_in(3)).cloned().collect();
    if picked.is_empty() {
        picked.push(names[rng.next() % names.len()].clone());
    }
    // Last value first, so the ranges before it stay valid.
    for (name, start, end) in values.into_iter().rev() {
        if !picked.contains(&name) {
            continue;
        }
        let value = match rng.next() % 3 {
            0 => None,
            _ => same_length(&bytes[start..end], rng),
        }
        .unwrap_or_else(|| hostile(rng));
        bytes.splice(start..end, value);
    }
    String::from_utf8(bytes).ok()
}

/// `text` with a few single mutations, each at a position: a letter or
/// digit **replaced** by a multi-byte character, one **inserted**, a run
/// replaced by one character of the **same byte length**, or the value
/// standing there replaced by a [`hostile`] one. Most land right after or
/// right before a delimiter; the delimiter is picked by kind first, so the
/// rare ones (`%`, `#`, `=`) get as many mutations as the space. Half are
/// kept to the head of the text, where formats put what they parse hardest
/// (MIME headers, an XML prolog, front matter, a record's first fields).
fn mutate_positions(text: &str, rng: &mut Rng) -> String {
    let mut bytes = text.as_bytes().to_vec();
    if bytes.is_empty() {
        return String::new();
    }
    let boundary = |bytes: &[u8], mut at: usize| {
        while at > 0 && (bytes[at] & 0xC0) == 0x80 {
            at -= 1;
        }
        at
    };
    let kinds: Vec<u8> = DELIMITERS
        .iter()
        .copied()
        .filter(|d| bytes.contains(d))
        .collect();
    for _ in 0..1 + rng.next() % 6 {
        let window = if rng.one_in(2) {
            bytes.len().min(2048)
        } else {
            bytes.len()
        };
        let mut at = rng.next() % window;
        if !kinds.is_empty() && !rng.one_in(4) {
            let kind = kinds[rng.next() % kinds.len()];
            let hits: Vec<usize> = (0..window).filter(|&i| bytes[i] == kind).collect();
            if !hits.is_empty() {
                let hit = hits[rng.next() % hits.len()];
                // Right after the delimiter, or right before it.
                at = if rng.one_in(3) {
                    hit.saturating_sub(1)
                } else {
                    (hit + 1).min(bytes.len() - 1)
                };
            }
        }
        at = boundary(&bytes, at);
        match rng.next() % 6 {
            // The value standing here.
            4 | 5 => {
                let run = bytes[at..]
                    .iter()
                    .take_while(|b| !VALUE_END.contains(b))
                    .count();
                let value = match rng.next() % 2 {
                    0 if run > 1 => same_length(&bytes[at..at + run], rng),
                    _ => None,
                }
                .unwrap_or_else(|| hostile(rng));
                bytes.splice(at..at + run, value);
            }
            // A run of ASCII, as one character of its byte length.
            0 => {
                let same = SAME_LENGTH[rng.next() % SAME_LENGTH.len()].as_bytes();
                at = boundary(&bytes, (at + rng.next() % 4).min(bytes.len() - 1));
                let run = bytes[at..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric())
                    .count();
                if run >= same.len() {
                    bytes.splice(at..at + same.len(), same.iter().copied());
                }
            }
            n => {
                let ch = MULTIBYTE[rng.next() % MULTIBYTE.len()].as_bytes();
                if bytes[at].is_ascii_alphanumeric() && n != 1 {
                    bytes.splice(at..at + 1, ch.iter().copied());
                } else {
                    bytes.splice(at..at, ch.iter().copied());
                }
            }
        }
        if bytes.is_empty() {
            break;
        }
    }
    // A value replaced mid-character run can leave a stray continuation
    // byte; such a mutant is not text any more, so fall back to the input.
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_string())
}

/// One mutant of `text`: named values on even rounds (when the text names
/// any), positions on odd ones.
fn mutate_text(text: &str, round: usize, rng: &mut Rng) -> String {
    let by_name = if round.is_multiple_of(2) {
        mutate_values(text, rng)
    } else {
        None
    };
    by_name.unwrap_or_else(|| mutate_positions(text, rng))
}

/// A ZIP container with its XML / HTML parts mutated — all of them on a
/// named-values round (a third of each part's names), one or two on a
/// positions round. `None` when the archive cannot be read or holds no
/// such part.
fn mutate_zip(bytes: &[u8], round: usize, rng: &mut Rng) -> Option<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).ok()?;
        if file.is_dir() || file.size() > 4 * MAX_BYTES {
            continue;
        }
        let name = file.name().ok()?.into_owned();
        let mut data = Vec::new();
        file.read_to_end(&mut data).ok()?;
        parts.push((name, data));
    }
    let textual = |name: &str| {
        let name = name.to_ascii_lowercase();
        [
            ".xml", ".rels", ".html", ".xhtml", ".htm", ".opf", ".ncx", ".vml",
        ]
        .iter()
        .any(|ext| name.ends_with(ext))
    };
    let candidates: Vec<usize> = (0..parts.len())
        .filter(|&i| textual(&parts[i].0) && std::str::from_utf8(&parts[i].1).is_ok())
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let chosen: Vec<usize> = if round.is_multiple_of(2) {
        candidates
    } else {
        (0..1 + rng.next() % 2)
            .map(|_| candidates[rng.next() % candidates.len()])
            .collect()
    };
    for i in chosen {
        let text = String::from_utf8(parts[i].1.clone()).ok()?;
        parts[i].1 = mutate_text(&text, round, rng).into_bytes();
    }
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in parts {
        writer.start_file(name, options).ok()?;
        writer.write_all(&data).ok()?;
    }
    Some(writer.finish().ok()?.into_inner())
}

/// The UTF-16 code units put where an ASCII one stood in a binary
/// format's string table: two- and three-byte characters once decoded, a
/// combining mark, a zero-width space, a non-ASCII digit, a letter whose
/// case mapping grows, and a lone surrogate (what a lossy decode turns into
/// `U+FFFD`, three bytes).
const UTF16_UNITS: [u16; 9] = [
    0x00e9, 0x00df, 0x65e5, 0x0301, 0x200b, 0x0663, 0x0130, 0xfb01, 0xd83e,
];

/// The bytes put where an ASCII one stood in an 8-bit string (Windows-1252
/// and its kin, what `.doc`, `.xls` and `.ppt` keep their "compressed" text
/// in): each decodes to a two- or three-byte character — `é`, `…`, `™`,
/// `€`, a no-break space, `ß`, `ÿ`.
const CODEPAGE_BYTES: [u8; 7] = [0xe9, 0x85, 0x99, 0x80, 0xa0, 0xdf, 0xff];

/// The strings of a binary stream, as byte ranges: runs of printable ASCII
/// as UTF-16LE code units (`H\0e\0l\0l\0o\0`, four units or more) and as
/// single bytes (six or more). Both are what the CFB formats' string tables
/// (a `.doc` piece table's text, an `.xls` SST, a `.ppt` TextCharsAtom, an
/// `.msg` property stream) hold.
fn binary_strings(data: &[u8]) -> Vec<(bool, usize, usize)> {
    let printable = |b: u8| (0x20..0x7f).contains(&b);
    let mut out = Vec::new();
    // UTF-16LE: even offsets only would miss strings at odd ones.
    for parity in 0..2 {
        let mut i = parity;
        while i + 1 < data.len() {
            let start = i;
            while i + 1 < data.len() && printable(data[i]) && data[i + 1] == 0 {
                i += 2;
            }
            if (i - start) / 2 >= 4 {
                out.push((true, start, i));
            }
            i = if i == start { i + 2 } else { i };
        }
    }
    let mut i = 0;
    while i < data.len() {
        let start = i;
        while i < data.len() && printable(data[i]) {
            i += 1;
        }
        if i - start >= 6 {
            out.push((false, start, i));
        }
        i = if i == start { i + 1 } else { i };
    }
    out
}

/// An OLE2 / CFB container (`.doc`, `.xls`, `.ppt`, `.msg`, Works, HWP 5,
/// StarOffice, Quattro …) with characters of the strings in its streams
/// replaced — a UTF-16 code unit by a non-ASCII one, an 8-bit byte by a
/// high one — each in place, so no length, offset or sector moves and the
/// mutant still opens: what reaches the parser is the same structure with
/// multi-byte characters in its text, the strings a `&s[..n]` then cuts.
/// Streams stored compressed (HWP's) show few strings and get few
/// mutations. `None` when the container cannot be read or holds no string.
fn mutate_cfb(bytes: &[u8], rng: &mut Rng) -> Option<Vec<u8>> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes.to_vec())).ok()?;
    let streams: Vec<PathBuf> = file
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_path_buf())
        .collect();
    let mut changed = false;
    for path in streams {
        let mut data = Vec::new();
        file.open_stream(&path).ok()?.read_to_end(&mut data).ok()?;
        let strings = binary_strings(&data);
        if strings.is_empty() || !rng.one_in(2) {
            continue;
        }
        for _ in 0..1 + rng.next() % 8 {
            let (wide, start, end) = strings[rng.next() % strings.len()];
            if wide {
                let unit = start + 2 * (rng.next() % ((end - start) / 2));
                let code = UTF16_UNITS[rng.next() % UTF16_UNITS.len()];
                data[unit..unit + 2].copy_from_slice(&code.to_le_bytes());
            } else {
                let at = start + rng.next() % (end - start);
                data[at] = CODEPAGE_BYTES[rng.next() % CODEPAGE_BYTES.len()];
            }
        }
        let mut stream = file.open_stream(&path).ok()?;
        stream.write_all(&data).ok()?;
        stream.flush().ok()?;
        changed = true;
    }
    if !changed {
        return None;
    }
    file.flush().ok()?;
    Some(file.into_inner().into_inner())
}

/// The formats left out: they need the ML models, a media decoder or the
/// network, and their parsers read binary structures, not text.
fn skipped(format: InputFormat) -> bool {
    matches!(
        format,
        InputFormat::Pdf
            | InputFormat::Image
            | InputFormat::Audio
            | InputFormat::Video
            | InputFormat::MetsGbs
            | InputFormat::Djvu
    )
}

fn fixtures() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for base in [
        root.join("tests/data"),
        root.join("crates/docling/tests/data"),
    ] {
        let Ok(formats) = std::fs::read_dir(&base) else {
            continue;
        };
        for format in formats.flatten() {
            walk(&format.path().join("sources"), &mut files);
        }
    }
    files.sort();
    files
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(m) if m.is_dir() => walk(&path, out),
            Ok(m) if m.is_file() && m.len() > 0 && m.len() <= MAX_BYTES => out.push(path),
            _ => {}
        }
    }
}

/// Convert `source` and say how it panicked, if it did.
fn panic_of(source: SourceDocument) -> Option<String> {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // The result does not matter — an error is a fine answer to a
        // mutant — only that there is one. The nodes are read: a document
        // with an item tree owes them until then (#1426), and the lowering
        // is a parser's worth of code that must not panic either.
        if let Ok(result) = DocumentConverter::new().convert(source) {
            let _ = result.document.nodes().len();
        }
    }));
    outcome.err().map(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "a panic without a message".into())
    })
}

#[test]
fn no_multibyte_mutation_of_a_fixture_panics() {
    let rounds: usize = std::env::var("DOCLING_RS_FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let only = std::env::var("DOCLING_RS_FUZZ_ONLY").ok();
    let dump = std::env::var_os("DOCLING_RS_FUZZ_DUMP").map(PathBuf::from);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Numbered before the filter: a file's seeds are the same in a
    // filtered run.
    let mut files: Vec<(usize, PathBuf)> = fixtures().into_iter().enumerate().collect();
    assert!(files.len() > 200, "the fixture corpus was not found");
    if let Some(only) = &only {
        files.retain(|(_, f)| f.to_string_lossy().contains(only.as_str()));
    }
    let mut failures: Vec<String> = Vec::new();
    let (mut mutants, mut skipped_files) = (0usize, 0usize);
    for (index, path) in &files {
        let Ok(source) = SourceDocument::from_file(path) else {
            skipped_files += 1;
            continue;
        };
        if skipped(source.format) {
            skipped_files += 1;
            continue;
        }
        let text = std::str::from_utf8(&source.bytes).ok().map(str::to_string);
        let is_zip = source.bytes.starts_with(b"PK\x03\x04");
        let is_cfb = source
            .bytes
            .starts_with(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");
        if text.is_none() && !is_zip && !is_cfb {
            skipped_files += 1;
            continue;
        }
        for round in 0..rounds {
            let seed = 0x5eed_0000 + (*index as u64) * 1009 + round as u64;
            let mut rng = Rng(seed);
            let mutated = match &text {
                Some(text) => Some(mutate_text(text, round, &mut rng).into_bytes()),
                None if is_zip => mutate_zip(&source.bytes, round, &mut rng),
                // A container without strings gives no mutant on one round
                // and may on the next (a stream is picked one time in two).
                None => match mutate_cfb(&source.bytes, &mut rng) {
                    Some(bytes) => Some(bytes),
                    None => continue,
                },
            };
            let Some(bytes) = mutated else { break };
            mutants += 1;
            let mutant =
                SourceDocument::from_bytes(source.name.clone(), source.format, bytes.clone());
            if let Some(message) = panic_of(mutant) {
                if let Some(dir) = &dump {
                    let _ = std::fs::create_dir_all(dir);
                    let _ = std::fs::write(dir.join(format!("{seed:x}-{}", source.name)), &bytes);
                }
                failures.push(format!(
                    "{} (round {round}, seed {seed:#x}): {message}",
                    path.strip_prefix(&root).unwrap_or(path).display()
                ));
                // One report per file is enough to find the site.
                break;
            }
        }
    }
    assert!(
        only.is_some() || mutants > 500,
        "only {mutants} mutants ran ({skipped_files} files skipped)"
    );
    assert!(
        failures.is_empty(),
        "{} of {mutants} mutants panicked the converter:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The inputs the bug class was reported with — each used to panic
/// `DocumentConverter::convert` with its defaults.
#[test]
fn the_reported_multibyte_inputs_convert() {
    let mhtml = |headers: &str| {
        format!(
            "MIME-Version: 1.0\r\n{headers}\r\n\r\n--b\r\nContent-Type: text/html\r\n\
             Content-Location: file:///page.html\r\n\r\n<p>Body</p>\r\n--b--\r\n"
        )
    };
    let cases: Vec<(&str, InputFormat, Vec<u8>)> = vec![
        // `field.split_at(1)` on a field that opens with a two-byte character.
        (
            "cells.slk",
            InputFormat::Sylk,
            "ID;P\nC;é\nC;X1;Y1;K\"a\"\nE\n".into(),
        ),
        // `id[..4]` on a `start=` content id whose fourth byte is mid-character.
        (
            "start.mhtml",
            InputFormat::Mhtml,
            mhtml("Content-Type: multipart/related; boundary=\"b\"; start=\"é日\"").into(),
        ),
        // `&s[i + 1..i + 3]` after a `%` followed by a three-byte character.
        (
            "location.mhtml",
            InputFormat::Mhtml,
            mhtml(
                "Content-Type: multipart/related; boundary=\"b\"\r\n\
                 Content-Location: file:///%日a",
            )
            .into(),
        ),
        (
            "percent.md",
            InputFormat::Md,
            "![x](a%日b.png) [y](%é)\n".into(),
        ),
        (
            "cid.html",
            InputFormat::Html,
            "<p><img src=\"é日x\"><img src=\"cid\"></p>".into(),
        ),
    ];
    for (name, format, bytes) in cases {
        let panicked = panic_of(SourceDocument::from_bytes(name, format, bytes));
        assert_eq!(panicked, None, "{name}");
    }
}

/// Found by the pass above (a `-` of a nested Markdown list mutated into
/// `#`): a heading inside nested lists resets the tree walk's level, and the
/// lists closing after it subtracted past zero.
#[test]
fn a_heading_inside_nested_lists_converts() {
    let cases: [(&str, InputFormat, &str); 3] = [
        (
            "nested.md",
            InputFormat::Md,
            "- a\n\t- b\n\t\t- c\n\t\t\t# d\n\t\t\t- e\n- f\n\nAfter.\n",
        ),
        (
            "nested.html",
            InputFormat::Html,
            "<ul><li>a<ul><li>b<ul><li><h1>c</h1></li><li>d</li></ul></li></ul></li></ul><p>After.</p>",
        ),
        (
            "ordered.html",
            InputFormat::Html,
            "<ol><li><ol><li><h2>c</h2><h1>d</h1></li></ol></li></ol><ul><li>e</li></ul>",
        ),
    ];
    for (name, format, text) in cases {
        let source = SourceDocument::from_bytes(name, format, text.as_bytes().to_vec());
        assert_eq!(panic_of(source), None, "{name}");
        let document = DocumentConverter::new()
            .convert(SourceDocument::from_bytes(
                name,
                format,
                text.as_bytes().to_vec(),
            ))
            .expect("conversion")
            .document;
        // The text after the lists is still there, in both exports.
        let last = if name == "ordered.html" {
            "e"
        } else {
            "After."
        };
        assert!(document.export_to_markdown().contains(last), "{name}");
        assert!(document.export_to_json().contains(last), "{name}");
    }
}

/// Found by the pass above: a CALS table entry ending at column 0
/// (`nameend="0"`) indexed the column offsets at `usize::MAX`.
#[test]
fn a_table_entry_ending_at_column_zero_converts() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/uspto/sources/ipa20180000016.xml");
    let text = std::fs::read_to_string(&path).expect("the USPTO fixture");
    let at = text.find("nameend=\"").expect("a spanning entry") + "nameend=\"".len();
    let end = at + text[at..].find('"').expect("the attribute's end");
    for value in ["0", "00", "-1", "٣"] {
        let mutant = format!("{}{value}{}", &text[..at], &text[end..]);
        let source = SourceDocument::from_bytes(
            "ipa20180000016.xml",
            InputFormat::XmlUspto,
            mutant.into_bytes(),
        );
        assert_eq!(panic_of(source), None, "nameend={value:?}");
    }
}

/// The mutators reach what the corpus' first pass could not (#1441): an
/// iCalendar property's parameters, a MIME part's `Content-ID` past the head
/// of the file, and a content line's value after its parameters.
#[test]
fn named_values_reach_parameters_and_part_headers() {
    let filler = "x".repeat(9000);
    let text = format!(
        "BEGIN:VEVENT\r\nDTSTART;TZID=Europe/Berlin:20261110T093000\r\n\
         ATTENDEE;ROLE=REQ-PARTICIPANT;CN=\"Dan\":mailto:dan@example.com\r\n\
         END:VEVENT\r\n{filler}\r\n\r\n--b\r\nContent-Type: image/png; name=x.png\r\n\
         Content-ID: <chart@example.com>\r\n\r\nNot: a header\r\n"
    );
    let values = named_values(text.as_bytes());
    let value_of = |name: &str| {
        values
            .iter()
            .find(|(n, ..)| n == name.as_bytes())
            .map(|&(_, a, b)| &text[a..b])
    };
    assert_eq!(value_of("DTSTART;TZID"), Some("Europe/Berlin"));
    assert_eq!(value_of("DTSTART"), Some("20261110T093000"));
    assert_eq!(value_of("ATTENDEE;ROLE"), Some("REQ-PARTICIPANT"));
    assert_eq!(value_of("ATTENDEE"), Some("mailto:dan@example.com"));
    assert_eq!(value_of("Content-ID"), Some("<chart@example.com>"));
    assert_eq!(value_of("Content-Type;name"), Some("x.png"));
    // A part's body is not its header block.
    assert_eq!(value_of("Not"), None);
}

/// A CFB mutant is the same container with non-ASCII characters in its
/// strings: it opens, its streams keep their lengths, and a UTF-16 string or
/// an 8-bit one has changed.
#[test]
fn a_cfb_mutant_keeps_its_structure() {
    let wide: Vec<u8> = "Hello wide world"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut body = vec![0u8, 1, 2, 3];
    body.extend_from_slice(&wide);
    body.extend_from_slice(&[0xff, 0xfe]);
    body.extend_from_slice(b"Hello narrow world");
    // Larger than the mini-stream cutoff too, so both kinds of sector move.
    let big: Vec<u8> = b"Table text, ".repeat(600);
    let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).expect("create");
    file.create_storage("/Storage").expect("storage");
    file.create_stream("/Storage/Small")
        .expect("stream")
        .write_all(&body)
        .expect("write");
    file.create_stream("/Big")
        .expect("stream")
        .write_all(&big)
        .expect("write");
    file.flush().expect("flush");
    let original = file.into_inner().into_inner();

    let mut mutated = None;
    for seed in 0..32 {
        if let Some(bytes) = mutate_cfb(&original, &mut Rng(seed)) {
            mutated = Some(bytes);
            break;
        }
    }
    let mutated = mutated.expect("a mutant within 32 seeds");
    assert_eq!(mutated.len(), original.len(), "nothing moved");
    let mut reopened = cfb::CompoundFile::open(Cursor::new(mutated)).expect("still a CFB");
    let mut changed = false;
    for (path, before) in [("/Storage/Small", &body), ("/Big", &big)] {
        let mut after = Vec::new();
        reopened
            .open_stream(path)
            .expect("the stream is still there")
            .read_to_end(&mut after)
            .expect("read");
        assert_eq!(after.len(), before.len(), "{path}");
        changed |= &after != before;
    }
    assert!(changed, "no string was mutated");
}
