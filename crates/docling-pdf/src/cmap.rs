//! CMaps for composite fonts (ISO 32000-1, 9.7.5): the byte-length codespace
//! ranges that split a string into codes, and the `cidchar` / `cidrange`
//! entries that map codes to CIDs — one reading for the text parser and the
//! page renderer (#1440).
//!
//! An embedded CMap stream is read in full, its `usecmap` parent included:
//! the `/UseCMap` of the stream dictionary (a name or another stream) or the
//! `/Name usecmap` operator in its body. A predefined CMap is `Identity`,
//! one of the Unicode families (`Uni*-UCS2`, `Uni*-UTF16`: the code is the
//! text, the CID unknown) or one of Adobe's code → CID CMaps of the four CJK
//! collections (`textparse::PredefinedCMap`, the `cid-collections` feature —
//! without it such a CMap splits its strings as two-byte codes and maps
//! nothing, as every non-Identity CMap did before).

use std::collections::HashMap;

use lopdf::{Dictionary, Document, Object, Stream};

use crate::textparse::PredefinedCMap;

/// A codespace range: the code length and, per byte, its low and high bound
/// (9.7.6.2 — a code is in the range when each byte is, not when its value
/// lies between the two ends).
type Range = (usize, [u8; 4], [u8; 4]);

/// How deep a `/UseCMap` chain is followed: Adobe's own chains are two long,
/// and a stream that names itself must not recurse.
const MAX_CHAIN: usize = 8;

/// The most an embedded CMap stream may decode to: 32 MiB. Real CMaps are a
/// few kilobytes to a few megabytes; a stream past this is treated as
/// undecodable (`Identity-H`), as any CMap that fails to decode is — never
/// an error that fails the document.
const MAX_CMAP_STREAM_BYTES: usize = 32 << 20;

/// The most tokens one CMap body is tokenized into: 2 000 000. Past the cap
/// tokenizing stops and keeps what fit: an unterminated trailing tuple is
/// skipped by the parser's lookahead guards and entries in the unparsed tail
/// simply stay unmapped — graceful degradation, consistent with the crate's
/// other PDF resource caps (never a panic, never a whole-file error).
const MAX_CMAP_TOKENS: usize = 2_000_000;

/// The most `begincidrange` entries kept from one CMap: CIDs are 16-bit
/// (ISO 32000-1, 9.7.4), so 65 536 non-overlapping ranges already cover every
/// possible code of a four-byte codespace. Later ranges past the cap are
/// ignored (an unmapped code falls back to the parent / `.notdef`).
const MAX_CMAP_RANGES: usize = 65_536;

/// The most `begincodespacerange` entries kept from one CMap; later entries
/// are ignored, and the kept ones stay sorted shortest byte length first.
const MAX_CMAP_CODESPACES: usize = 256;

#[derive(Debug, Clone)]
pub struct CMap {
    /// The codespace in force, shortest code first: this CMap's own, else
    /// its parent's.
    codespace: Vec<Range>,
    /// Whether `codespace` was declared here (a `begincodespacerange`), not
    /// implied or inherited.
    declared: bool,
    single: HashMap<u32, u32>,
    /// `(lo, hi, cid_of_lo)`.
    ranges: Vec<(u32, u32, u32)>,
    /// One of Adobe's predefined code → CID tables.
    table: Option<PredefinedCMap>,
    /// The `usecmap` parent: codes this CMap does not map go through it.
    parent: Option<Box<CMap>>,
    /// The code is the CID and nothing else is mapped (`Identity-H/V`, or a
    /// stream that only names one as its parent).
    pub identity: bool,
    /// The codes are Unicode (UCS-2 / UTF-16 BE) — a predefined `Uni*` CMap,
    /// or a stream on top of one.
    pub unicode_codes: bool,
    pub vertical: bool,
    /// The character collection's `/Ordering` (`Japan1`, `GB1`, …), when the
    /// CMap states one: the collection whose CID → Unicode table reads a CID
    /// the font's own `CIDSystemInfo` does not place.
    ordering: Option<Vec<u8>>,
}

const TWO_BYTE: Range = (2, [0; 4], [0xff; 4]);

impl CMap {
    fn empty() -> CMap {
        CMap {
            codespace: Vec::new(),
            declared: false,
            single: HashMap::new(),
            ranges: Vec::new(),
            table: None,
            parent: None,
            identity: false,
            unicode_codes: false,
            vertical: false,
            ordering: None,
        }
    }

    pub fn identity_h() -> CMap {
        CMap {
            codespace: vec![TWO_BYTE],
            identity: true,
            ..CMap::empty()
        }
    }

    /// A predefined CMap by name.
    pub fn predefined(name: &[u8]) -> CMap {
        let s = String::from_utf8_lossy(name);
        let vertical = s.ends_with("-V");
        let mut c = CMap::identity_h();
        c.vertical = vertical;
        if s.starts_with("Identity") {
            return c;
        }
        c.identity = false;
        // The Unicode families tell the codes and their byte lengths; their
        // CIDs stay unknown (the code is read as text instead).
        c.unicode_codes = s.contains("UCS2") || s.contains("UTF16");
        if s.contains("UTF16") {
            c.codespace = vec![
                (2, [0; 4], [0xd7, 0xff, 0, 0]),
                (2, [0xe0, 0, 0, 0], [0xff; 4]),
                (4, [0xd8, 0, 0xdc, 0], [0xdb, 0xff, 0xdf, 0xff]),
            ];
        }
        if let Some((table, ordering)) = PredefinedCMap::named_with_ordering(name) {
            c.codespace = table
                .codespace()
                .into_iter()
                .filter(|r| (1..=4).contains(&r.0))
                .map(|(n, lo, hi)| {
                    let (mut l, mut h) = ([0; 4], [0; 4]);
                    l[..n].copy_from_slice(lo);
                    h[..n].copy_from_slice(hi);
                    (n, l, h)
                })
                .collect();
            c.codespace.sort_by_key(|r| r.0);
            c.table = Some(table);
            c.ordering = Some(ordering.to_vec());
        }
        c.declared = true;
        c
    }

    /// An embedded CMap stream — a composite font's `/Encoding` — with the
    /// `/WMode`, `/UseCMap` and `/CIDSystemInfo` of its dictionary. A stream
    /// that does not decode is `Identity-H`, as a missing `/Encoding` is.
    pub fn from_stream(doc: &Document, stream: &Stream) -> CMap {
        Self::from_stream_at(doc, stream, 0)
    }

    fn from_stream_at(doc: &Document, stream: &Stream, depth: usize) -> CMap {
        // Decode and tokenize inside a block so both the decoded bytes and
        // the token vector are dropped before a `/UseCMap` parent stream is
        // decoded and parsed (up to `MAX_CHAIN` deep).
        let mut c = {
            let Ok(data) = stream.decompressed_content_with_limit(MAX_CMAP_STREAM_BYTES) else {
                return CMap::identity_h();
            };
            CMap::parse(&data)
        };
        let d = &stream.dict;
        if c.parent.is_none() && depth < MAX_CHAIN {
            let parent = match entry(doc, d, b"UseCMap") {
                Some(Object::Name(n)) => Some(CMap::predefined(n)),
                Some(Object::Stream(s)) => Some(Self::from_stream_at(doc, s, depth + 1)),
                _ => None,
            };
            if let Some(parent) = parent {
                c.set_parent(parent);
            }
        }
        if let Some(Ok(wmode)) = entry(doc, d, b"WMode").map(Object::as_i64) {
            c.vertical = wmode == 1;
        }
        let info = match entry(doc, d, b"CIDSystemInfo") {
            Some(Object::Array(a)) => a.first().and_then(|o| resolve(doc, o)),
            other => other,
        };
        if let Some(Object::Dictionary(info)) = info {
            if let Some(Ok(ordering)) = entry(doc, info, b"Ordering").map(Object::as_str) {
                c.ordering = Some(ordering.to_vec());
            }
        }
        c
    }

    /// Parse the body of an embedded CMap stream.
    pub fn parse(data: &[u8]) -> CMap {
        let toks = tokenize(data);
        Self::parse_tokens(&toks)
    }

    fn parse_tokens(toks: &[Tok]) -> CMap {
        let mut c = CMap::empty();
        // The code length the first mapping implies, for a CMap that
        // declares no codespace and has no parent to take one from.
        let mut implied: Option<usize> = None;
        let mut i = 0;
        while i < toks.len() {
            match &toks[i] {
                Tok::Kw(k) if k == "begincodespacerange" => {
                    i += 1;
                    while i + 1 < toks.len() && c.codespace.len() < MAX_CMAP_CODESPACES {
                        match (&toks[i], &toks[i + 1]) {
                            (Tok::Hex(lo), Tok::Hex(hi)) => {
                                let n = lo.len().clamp(1, 4);
                                c.codespace.push((n, bytes4(lo), bytes4(hi)));
                                c.declared = true;
                                i += 2;
                            }
                            _ => break,
                        }
                    }
                }
                Tok::Kw(k) if k == "begincidrange" => {
                    i += 1;
                    while i + 2 < toks.len() && c.ranges.len() < MAX_CMAP_RANGES {
                        match (&toks[i], &toks[i + 1], &toks[i + 2]) {
                            (Tok::Hex(lo), Tok::Hex(hi), Tok::Num(cid)) => {
                                c.ranges.push((be(lo), be(hi), *cid as u32));
                                implied.get_or_insert(lo.len().clamp(1, 4));
                                i += 3;
                            }
                            _ => break,
                        }
                    }
                }
                Tok::Kw(k) if k == "begincidchar" => {
                    i += 1;
                    while i + 1 < toks.len() {
                        match (&toks[i], &toks[i + 1]) {
                            (Tok::Hex(code), Tok::Num(cid)) => {
                                c.single.insert(be(code), *cid as u32);
                                implied.get_or_insert(code.len().clamp(1, 4));
                                i += 2;
                            }
                            _ => break,
                        }
                    }
                }
                Tok::Kw(k) if k == "usecmap" => {
                    // `/90ms-RKSJ-H usecmap`: the parent's codes and, where
                    // this CMap declares none, its codespace.
                    if let Some(Tok::Name(n)) = toks.get(i.wrapping_sub(1)) {
                        c.parent = Some(Box::new(CMap::predefined(n.as_bytes())));
                    }
                    i += 1;
                }
                Tok::Kw(k) if k == "def" => {
                    if let (Some(Tok::Name(n)), Some(Tok::Num(v))) =
                        (toks.get(i.wrapping_sub(2)), toks.get(i.wrapping_sub(1)))
                    {
                        if n == "WMode" && *v == 1.0 {
                            c.vertical = true;
                        }
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        if !c.declared {
            c.codespace = match implied {
                Some(n) => vec![(n, [0; 4], [0xff; 4])],
                None => vec![TWO_BYTE],
            };
        }
        // Shortest byte length first, so a one-byte range wins over a
        // two-byte one that happens to contain the same leading byte.
        c.codespace.sort_by_key(|r| r.0);
        c.normalize_ranges();
        if let Some(parent) = c.parent.take() {
            c.set_parent(*parent);
        }
        c
    }

    /// Put `ranges` into disjoint, ascending-`lo` intervals for binary
    /// search. PDF expects `cidrange` codes to be disjoint (9.7.4); on a
    /// hostile or broken overlap the rule is deterministic:
    /// - sort stably by `lo` (ties keep declaration order), keep only the
    ///   first-declared range for each `lo`;
    /// - clamp an overlapping `hi` to `next.lo - 1` of the next range.
    ///
    /// Every kept interval then starts strictly after the previous one and
    /// ends strictly before it, so binary search needs no overlap handling.
    fn normalize_ranges(&mut self) {
        self.ranges.sort_by_key(|&(lo, _, _)| lo);
        let mut write = 0;
        for read in 0..self.ranges.len() {
            if write > 0 && self.ranges[write - 1].0 == self.ranges[read].0 {
                continue;
            }
            self.ranges.swap(write, read);
            write += 1;
        }
        self.ranges.truncate(write);
        for i in 0..self.ranges.len().saturating_sub(1) {
            let next_lo = self.ranges[i + 1].0;
            if self.ranges[i].1 >= next_lo {
                // `next_lo > self.ranges[i].0` (strictly ascending `lo`), so
                // `next_lo >= 1` and the clamped range stays non-empty.
                self.ranges[i].1 = next_lo - 1;
            }
        }
    }

    fn set_parent(&mut self, parent: CMap) {
        if !self.declared {
            self.codespace.clone_from(&parent.codespace);
        }
        self.unicode_codes |= parent.unicode_codes;
        self.identity = parent.identity && self.single.is_empty() && self.ranges.is_empty();
        if self.ordering.is_none() {
            self.ordering.clone_from(&parent.ordering);
        }
        self.parent = Some(Box::new(parent));
    }

    /// Split `bytes` into `(code, byte length)` pairs (9.7.6.2): the
    /// shortest code a codespace range matches byte by byte; a byte sequence
    /// no range matches is consumed as one code of the shortest length
    /// (pdf.js and docling-parse do likewise), so a malformed string cannot
    /// stall the scan.
    pub fn split(&self, bytes: &[u8]) -> Vec<(u32, usize)> {
        let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
        let mut i = 0;
        while i < bytes.len() {
            let mut taken = None;
            for &(n, lo, hi) in &self.codespace {
                if i + n > bytes.len() {
                    continue;
                }
                let at = &bytes[i..i + n];
                if !(0..n).all(|k| (lo[k]..=hi[k]).contains(&at[k])) {
                    continue;
                }
                let code = be(at);
                if !(self.unicode_codes
                    && n == 4
                    && crate::textparse::unicode_cmap_char(code).is_none())
                {
                    taken = Some((code, n));
                    break;
                }
            }
            let (code, n) = taken.unwrap_or_else(|| {
                let n = self
                    .codespace
                    .first()
                    .map_or(1, |r| r.0)
                    .min(bytes.len() - i);
                (be(&bytes[i..i + n]), n)
            });
            out.push((code, n));
            i += n;
        }
        out
    }

    /// The CID `code` selects, through the `usecmap` chain; `None` for a
    /// code nothing in it maps.
    pub fn mapped_cid(&self, code: u32) -> Option<u32> {
        if let Some(c) = self.single.get(&code) {
            return Some(*c);
        }
        // Disjoint intervals with ascending `lo` (`normalize_ranges`):
        // find the last range starting at or before `code` and check `hi`.
        let idx = self.ranges.partition_point(|&(lo, _, _)| lo <= code);
        if idx > 0 {
            let (lo, hi, cid) = self.ranges[idx - 1];
            if code <= hi {
                // `code >= lo` holds by `partition_point`, so no underflow.
                return Some(cid.saturating_add(code - lo));
            }
        }
        if let Some(cid) = self.table.and_then(|t| t.cid(code)) {
            return Some(cid);
        }
        if self.identity {
            return Some(code);
        }
        self.parent.as_ref().and_then(|p| p.mapped_cid(code))
    }

    /// Whether the chain maps no code at all — a predefined CMap whose table
    /// is not in the build, a Unicode one, an empty stream.
    fn maps_nothing(&self) -> bool {
        !self.identity
            && self.single.is_empty()
            && self.ranges.is_empty()
            && self.table.is_none()
            && self.parent.as_ref().is_none_or(|p| p.maps_nothing())
    }

    /// The CID of `code`: an unmapped code is `.notdef` (CID 0), and under a
    /// CMap that maps nothing the code itself.
    pub fn cid(&self, code: u32) -> u32 {
        self.mapped_cid(code)
            .unwrap_or(if self.maps_nothing() { code } else { 0 })
    }

    /// Whether `code` is a one-byte code of the codespace.
    pub fn one_byte(&self, code: u32) -> bool {
        code <= 0xff
            && self
                .codespace
                .iter()
                .any(|&(n, lo, hi)| n == 1 && (lo[0]..=hi[0]).contains(&(code as u8)))
    }

    /// The `/Ordering` of the character collection the CMap maps into.
    pub fn ordering(&self) -> Option<&[u8]> {
        self.ordering.as_deref()
    }
}

/// `dict[key]`, a reference followed.
fn entry<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    resolve(doc, dict.get(key).ok()?)
}

fn resolve<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

/// The first four bytes of a codespace bound, left-aligned.
fn bytes4(bytes: &[u8]) -> [u8; 4] {
    let mut out = [0; 4];
    for (o, b) in out.iter_mut().zip(bytes) {
        *o = *b;
    }
    out
}

fn be(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .take(4)
        .fold(0u32, |a, &b| (a << 8) | u32::from(b))
}

enum Tok {
    Hex(Vec<u8>),
    Num(f64),
    Name(String),
    Kw(String),
}

fn tokenize(data: &[u8]) -> Vec<Tok> {
    tokenize_capped(data, MAX_CMAP_TOKENS)
}

fn tokenize_capped(data: &[u8], cap: usize) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() && out.len() < cap {
        let b = data[i];
        match b {
            b'%' => {
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
            }
            b'<' => {
                if data.get(i + 1) == Some(&b'<') {
                    i += 2;
                    continue;
                }
                let end = data[i..]
                    .iter()
                    .position(|&c| c == b'>')
                    .map(|p| i + p)
                    .unwrap_or(data.len());
                let mut bytes = Vec::new();
                let mut hi: Option<u8> = None;
                for &c in &data[i + 1..end] {
                    let v = match c {
                        b'0'..=b'9' => c - b'0',
                        b'a'..=b'f' => c - b'a' + 10,
                        b'A'..=b'F' => c - b'A' + 10,
                        _ => continue,
                    };
                    match hi.take() {
                        None => hi = Some(v),
                        Some(h) => bytes.push((h << 4) | v),
                    }
                }
                if let Some(h) = hi {
                    bytes.push(h << 4);
                }
                out.push(Tok::Hex(bytes));
                i = end + 1;
            }
            b'/' => {
                let start = i + 1;
                let mut j = start;
                while j < data.len()
                    && !data[j].is_ascii_whitespace()
                    && !b"/<>[](){}%".contains(&data[j])
                {
                    j += 1;
                }
                out.push(Tok::Name(
                    String::from_utf8_lossy(&data[start..j]).into_owned(),
                ));
                i = j;
            }
            b'[' | b']' | b'{' | b'}' | b'>' | b'(' | b')' => i += 1,
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                let start = i;
                while i < data.len()
                    && !data[i].is_ascii_whitespace()
                    && !b"/<>[](){}%".contains(&data[i])
                {
                    i += 1;
                }
                let s = String::from_utf8_lossy(&data[start..i]).into_owned();
                match s.parse::<f64>() {
                    Ok(v) => out.push(Tok::Num(v)),
                    Err(_) => out.push(Tok::Kw(s)),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cmap_ranges_and_codespaces() {
        let src = b"%!PS\n/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <00> <80> <8140> <9ffc> endcodespacerange\n2 begincidrange <20> <7e> 1 <8140> <817e> 633 endcidrange\n1 begincidchar <80> 97 endcidchar\nendcmap";
        let c = CMap::parse(src);
        assert_eq!(
            c.split(b"\x41\x81\x41\x80"),
            vec![(0x41, 1), (0x8141, 2), (0x80, 1)]
        );
        assert_eq!(c.cid(0x41), 1 + 0x21);
        assert_eq!(c.cid(0x8141), 634);
        assert_eq!(c.cid(0x80), 97);
    }

    #[test]
    fn identity_is_two_byte() {
        let c = CMap::predefined(b"Identity-H");
        assert_eq!(c.split(b"\x00\x41\x12\x34"), vec![(0x41, 2), (0x1234, 2)]);
        assert_eq!(c.cid(0x1234), 0x1234);
        assert!(CMap::predefined(b"UniGB-UCS2-H").unicode_codes);
    }

    #[test]
    fn utf16_pairs_are_four_byte_codes_only_in_utf16_cmaps() {
        let bytes = b"\x65\xe5\xd8\x42\xdf\xb7\x8a\x9e";
        for name in [b"UniJIS-UTF16-H".as_slice(), b"UniJIS-UTF16-V"] {
            assert_eq!(
                CMap::predefined(name).split(bytes),
                vec![(0x65e5, 2), (0xd842dfb7, 4), (0x8a9e, 2)]
            );
        }
        for name in [b"Identity-H".as_slice(), b"UniJIS-UCS2-H"] {
            assert_eq!(
                CMap::predefined(name).split(bytes),
                vec![(0x65e5, 2), (0xd842, 2), (0xdfb7, 2), (0x8a9e, 2)]
            );
        }
        let c = CMap::predefined(b"UniJIS-UTF16-H");
        assert_eq!(c.split(b"\xd8\x42\x65\xe5"), vec![(0xd842, 2), (0x65e5, 2)]);
        assert_eq!(c.split(b"\xd8\x42"), vec![(0xd842, 2)]);
    }

    /// 9.7.6.2: a code is in a codespace range when each of its bytes is —
    /// `82 FF` lies between `<8140>` and `<9ffc>` as a number, but `FF` is
    /// outside the second byte's `40..FC`.
    #[test]
    fn a_codespace_range_is_matched_byte_by_byte() {
        let c = CMap::parse(
            b"2 begincodespacerange <00> <80> <8140> <9ffc> endcodespacerange\n\
              1 begincidrange <00> <80> 0 endcidrange",
        );
        assert_eq!(
            c.split(b"\x82\xff\x41"),
            vec![(0x82, 1), (0xff, 1), (0x41, 1)]
        );
        assert!(c.one_byte(0x20));
        assert!(!c.one_byte(0x81));
    }

    /// A stream on `Identity-H` that remaps one code keeps every other code
    /// as its own CID (they used to all become `.notdef`).
    #[test]
    fn codes_a_stream_does_not_map_go_to_its_parent() {
        let c = CMap::parse(b"/Identity-H usecmap\n1 begincidchar <0041> 7 endcidchar");
        assert!(!c.identity);
        assert_eq!(c.split(b"\x00\x41\x12\x34"), vec![(0x41, 2), (0x1234, 2)]);
        assert_eq!(c.cid(0x41), 7);
        assert_eq!(c.cid(0x1234), 0x1234);
        // Nothing but the parent: still the identity.
        assert!(CMap::parse(b"/Identity-V usecmap").identity);
        // A stream with mappings and no parent: an unmapped code is `.notdef`.
        let c = CMap::parse(b"1 begincidchar <0041> 7 endcidchar");
        assert_eq!(c.cid(0x42), 0);
    }

    #[test]
    #[cfg(feature = "cid-collections")]
    fn predefined_cmaps_know_their_cids() {
        let c = CMap::predefined(b"90ms-RKSJ-H");
        assert_eq!(
            c.split(b"\x41\x93\xfa\x93"),
            vec![(0x41, 1), (0x93fa, 2), (0x93, 1)]
        );
        assert_eq!(c.cid(0x93fa), 3284);
        assert_eq!(c.ordering(), Some(b"Japan1".as_slice()));
        // The vertical CMap holds only its own forms and defers the rest.
        let v = CMap::predefined(b"90ms-RKSJ-V");
        assert!(v.vertical);
        assert_eq!(v.cid(0x93fa), 3284);
        let child = CMap::parse(b"/90ms-RKSJ-H usecmap\n1 begincidchar <41> 3284 endcidchar");
        assert_eq!(child.split(b"\x41\x93\xfa"), vec![(0x41, 1), (0x93fa, 2)]);
        assert_eq!(child.cid(0x41), 3284);
        assert_eq!(child.cid(0x42), c.cid(0x42));
    }

    #[test]
    fn binary_search_matches_expected_across_thousands_of_ranges() {
        let n: u32 = 20_000;
        let mut src =
            String::from("1 begincodespacerange <00000000> <ffffffff> endcodespacerange\n");
        src.push_str(&format!("{n} begincidrange\n"));
        // Emit in a permuted (non-sorted) declaration order; 7919 is coprime
        // with 20 000, so `k * 7919 % n` visits every index once.
        for k in 0..n {
            let i = (k * 7919) % n;
            let lo = 100 + i * 3;
            src.push_str(&format!("<{lo:04x}> <{:04x}> {}\n", lo + 1, 1000 + i));
        }
        src.push_str("endcidrange\n");
        let c = CMap::parse(src.as_bytes());
        assert_eq!(c.ranges.len(), n as usize);

        for i in 0..n {
            let lo = 100 + i * 3;
            assert_eq!(c.mapped_cid(lo), Some(1000 + i), "first code of range {i}");
            assert_eq!(
                c.mapped_cid(lo + 1),
                Some(1001 + i),
                "last code of range {i}"
            );
            if i + 1 < n {
                assert_eq!(c.mapped_cid(lo + 2), None, "gap after range {i}");
            }
        }
        assert_eq!(c.mapped_cid(99), None, "below the first range");
        assert_eq!(c.mapped_cid(100 + n * 3), None, "above the last range");

        // CID offset arithmetic saturates rather than wrapping.
        let sat = CMap::parse(b"1 begincidrange <ffe0> <ffff> 4294967280 endcidrange");
        assert_eq!(sat.mapped_cid(0xffe0), Some(4_294_967_280));
        assert_eq!(sat.mapped_cid(0xffff), Some(u32::MAX));
    }

    /// Overlap policy (documented on `normalize_ranges`): stable sort by
    /// `lo`, first-declared kept for duplicate `lo`, an overlapping `hi`
    /// clamped to `next.lo - 1`.
    #[test]
    fn overlapping_ranges_have_deterministic_disjoint_precedence() {
        let c =
            CMap::parse(b"3 begincidrange <10> <1f> 100 <10> <18> 500 <25> <35> 200 endcidrange");
        // Duplicate `lo` 0x10: the first-declared range (`<10> <1f>`, cid 100)
        // is kept intact; the duplicate is dropped.
        assert_eq!(c.mapped_cid(0x10), Some(100));
        assert_eq!(c.mapped_cid(0x19), Some(100 + 9));
        assert_eq!(c.mapped_cid(0x1f), Some(100 + 15));
        // `0x20..0x24` is unmapped (gap between the kept ranges), and
        // `0x25` starts the next range cleanly.
        assert_eq!(c.mapped_cid(0x24), None);
        assert_eq!(c.mapped_cid(0x25), Some(200));

        // Overlap across distinct `lo`s: sorted by `lo`, `hi` of the earlier
        // range is clamped to `next.lo - 1`, so intervals never overlap.
        let c = CMap::parse(b"2 begincidrange <20> <2f> 100 <25> <35> 200 endcidrange");
        assert_eq!(c.mapped_cid(0x24), Some(104));
        assert_eq!(c.mapped_cid(0x25), Some(200));
        assert_eq!(c.mapped_cid(0x2e), Some(200 + 9));

        // Declared high-to-low still sorts into ascending disjoint `lo`.
        let c = CMap::parse(b"2 begincidrange <30> <3f> 100 <20> <35> 200 endcidrange");
        assert_eq!(c.mapped_cid(0x2f), Some(200 + 15));
        assert_eq!(c.mapped_cid(0x30), Some(100));
    }

    #[test]
    fn entry_and_token_caps_degrade_cleanly_without_panicking() {
        // Range list past `MAX_CMAP_RANGES`.
        let mut src = String::from("begincidrange\n");
        for i in 0..(MAX_CMAP_RANGES + 100) {
            src.push_str(&format!("<{i:04x}> <{i:04x}> {i}\n"));
        }
        src.push_str("endcidrange\n");
        let c = CMap::parse(src.as_bytes());
        assert_eq!(c.ranges.len(), MAX_CMAP_RANGES);
        assert_eq!(c.mapped_cid(0), Some(0));
        assert_eq!(
            c.mapped_cid((MAX_CMAP_RANGES - 1) as u32),
            Some((MAX_CMAP_RANGES - 1) as u32)
        );
        // One past the cap was never parsed.
        assert_eq!(c.mapped_cid(MAX_CMAP_RANGES as u32), None);

        // Codespace list past `MAX_CMAP_CODESPACES`.
        let mut cs = String::from("begincodespacerange\n");
        for _ in 0..(MAX_CMAP_CODESPACES + 50) {
            cs.push_str("<00> <ff>\n");
        }
        cs.push_str("endcodespacerange\n");
        let c = CMap::parse(cs.as_bytes());
        assert_eq!(c.codespace.len(), MAX_CMAP_CODESPACES);

        // Token cap helper stops at `cap` tokens.
        let toks = tokenize_capped(b"1 2 3 4 5 6 7 8 9 10", 7);
        assert_eq!(toks.len(), 7);

        // A token stream cut off mid-tuple (as a `MAX_CMAP_TOKENS` cut can
        // leave it) keeps the complete leading entries and ignores the
        // partial tail without panicking.
        let src = b"3 begincidchar <01> 10 <02> 20 <03> 30 endcidchar";
        let full = tokenize(src);
        for cut in 0..full.len() {
            let partial = CMap::parse_tokens(&full[..cut]);
            assert_eq!(partial.mapped_cid(1).is_some(), cut >= 4);
            assert_eq!(partial.mapped_cid(2).is_some(), cut >= 6);
            assert_eq!(partial.mapped_cid(3).is_some(), cut >= 8);
        }
    }

    #[test]
    fn use_cmap_stream_chain_deeper_than_max_terminates() {
        let mut doc = Document::with_version("1.7");
        let mut next: Option<Object> = None;
        for depth in 0..(MAX_CHAIN + 6) {
            let body = format!("1 begincidchar <{depth:02x}> {} endcidchar", 10 + depth);
            let mut dict = lopdf::dictionary! {};
            if let Some(parent) = next.take() {
                dict.set("UseCMap", parent);
            }
            next = Some(Object::Reference(
                doc.add_object(Stream::new(dict, body.into_bytes())),
            ));
        }
        // `/UseCMap` on a single self-referencing stream also terminates.
        let self_id = doc.new_object_id();
        let self_stream = Stream::new(
            lopdf::dictionary! { "UseCMap" => self_id },
            b"1 begincidchar <01> 7 endcidchar".to_vec(),
        );
        doc.objects.insert(self_id, Object::Stream(self_stream));

        let root = match next {
            Some(Object::Reference(id)) => match doc.get_object(id).unwrap() {
                Object::Stream(s) => s,
                _ => panic!("expected stream"),
            },
            _ => unreachable!(),
        };
        let c = CMap::from_stream(&doc, root);
        let outer_depth = (MAX_CHAIN + 5) as u32;
        assert_eq!(
            c.mapped_cid(outer_depth),
            Some(10 + outer_depth),
            "outermost mapping wins"
        );
        assert_eq!(
            c.mapped_cid(0),
            None,
            "leaf past MAX_CHAIN links is not followed"
        );
        let mut links = 0;
        let mut cur = &c;
        while let Some(p) = &cur.parent {
            links += 1;
            cur = p;
        }
        assert_eq!(links, MAX_CHAIN, "chain depth capped at MAX_CHAIN links");

        let self_ref = match doc.get_object(self_id).unwrap() {
            Object::Stream(s) => s,
            _ => panic!("expected self-referencing stream"),
        };
        let self_cmap = CMap::from_stream(&doc, self_ref);
        assert_eq!(self_cmap.mapped_cid(1), Some(7), "own mapping survives");
        assert_eq!(parent_chain_len(&self_cmap), MAX_CHAIN);
    }

    #[test]
    fn embedded_cmap_stream_decode_is_bounded_by_stream_bytes() {
        use std::io::Write as _;

        // A valid small Flate CMap decodes and maps normally through `from_stream`.
        let body = b"1 begincidchar <0041> 42 endcidchar";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
        enc.write_all(body).unwrap();
        let compressed = enc.finish().unwrap();
        let small = Stream::new(lopdf::dictionary! { "Filter" => "FlateDecode" }, compressed);
        let doc = Document::with_version("1.7");
        assert_eq!(CMap::from_stream(&doc, &small).mapped_cid(0x41), Some(42));

        // A tiny Flate bomb that inflates past `MAX_CMAP_STREAM_BYTES` is
        // rejected before parsing and degrades to `Identity-H`.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
        let chunk = vec![0u8; 1 << 20];
        for _ in 0..(MAX_CMAP_STREAM_BYTES >> 20) + 1 {
            enc.write_all(&chunk).unwrap();
        }
        let bomb = Stream::new(
            lopdf::dictionary! { "Filter" => "FlateDecode" },
            enc.finish().unwrap(),
        );
        let c = CMap::from_stream(&doc, &bomb);
        assert!(c.identity);
        assert!(c.ranges.is_empty() && c.single.is_empty());
        assert_eq!(c.cid(0x1234), 0x1234);
    }

    fn parent_chain_len(c: &CMap) -> usize {
        let mut n = 0;
        let mut cur = c;
        while let Some(p) = &cur.parent {
            n += 1;
            cur = p;
        }
        n
    }
}
