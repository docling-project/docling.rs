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

use crate::limits::BoundedStream as _;
use crate::textparse::PredefinedCMap;

/// A codespace range: the code length and, per byte, its low and high bound
/// (9.7.6.2 — a code is in the range when each byte is, not when its value
/// lies between the two ends).
type Range = (usize, [u8; 4], [u8; 4]);

/// How deep a `/UseCMap` chain is followed: Adobe's own chains are two long,
/// and a stream that names itself must not recurse.
const MAX_CHAIN: usize = 8;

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
        let Ok(data) = stream.decoded() else {
            return CMap::identity_h();
        };
        let mut c = CMap::parse(&data);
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
        let mut c = CMap::empty();
        // The code length the first mapping implies, for a CMap that
        // declares no codespace and has no parent to take one from.
        let mut implied: Option<usize> = None;
        let toks = tokenize(data);
        let mut i = 0;
        while i < toks.len() {
            match &toks[i] {
                Tok::Kw(k) if k == "begincodespacerange" => {
                    i += 1;
                    while i + 1 < toks.len() {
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
                    while i + 2 < toks.len() {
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
        if let Some(parent) = c.parent.take() {
            c.set_parent(*parent);
        }
        c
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
        for &(lo, hi, cid) in &self.ranges {
            if code >= lo && code <= hi {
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
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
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
}
