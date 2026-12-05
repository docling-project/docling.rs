//! Writes Adobe's CID -> Unicode tables (data/mapping-resources-pdf/) in the
//! compact form `textparse::collection_text` reads, and Adobe's predefined
//! code -> CID CMaps (data/cmap-resources/) in the form
//! `textparse::PredefinedCMap` reads (#1292 P8).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::{env, fs};

#[path = "src/tounicode.rs"]
mod tounicode;

fn main() {
    let dir = Path::new("data/mapping-resources-pdf/pdf2unicode");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/tounicode.rs");
    println!("cargo:rerun-if-changed={}", dir.display());
    println!("cargo:rerun-if-changed=data/cmap-resources");
    if env::var_os("CARGO_FEATURE_CID_COLLECTIONS").is_none() {
        return;
    }
    let out = env::var_os("OUT_DIR").expect("OUT_DIR");
    predefined_cmaps(Path::new("data/cmap-resources"), Path::new(&out));
    for name in [
        "Adobe-Japan1-UCS2",
        "Adobe-GB1-UCS2",
        "Adobe-CNS1-UCS2",
        "Adobe-Korea1-UCS2",
        "Adobe-KR-UCS2",
    ] {
        let cmap = fs::read(dir.join(name)).expect("pdf2unicode table");
        fs::write(
            Path::new(&out).join(name),
            compact(&tounicode::parse_tounicode(&cmap)),
        )
        .expect("write table");
    }
}

/// The CID count, three bytes per CID (0 for none, a code point, or 0x110000 +
/// an offset into the strings), then the length-prefixed UTF-8 strings.
fn compact(table: &HashMap<u32, String>) -> Vec<u8> {
    let n = table.keys().max().map_or(0, |&m| m + 1);
    let mut out = n.to_le_bytes().to_vec();
    let mut strings = Vec::new();
    for cid in 0..n {
        let value = match table.get(&cid).and_then(|s| text(s)) {
            None => 0,
            Some(s) if s.chars().count() == 1 => s.chars().next().unwrap() as u32,
            Some(s) => {
                let at = 0x110000 + strings.len() as u32;
                assert!(s.len() < 256 && at < 1 << 24);
                strings.push(s.len() as u8);
                strings.extend_from_slice(s.as_bytes());
                at
            }
        };
        out.extend_from_slice(&value.to_be_bytes()[1..]);
    }
    out.extend(strings);
    out
}

/// Adobe adds variation selectors for glyph variants, and maps CIDs without a
/// character to U+0000, U+FFFD or a control code.
fn text(s: &str) -> Option<String> {
    let s: String = s
        .chars()
        .filter(|c| !matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}'))
        .collect();
    (!s.is_empty() && !s.chars().any(|c| c.is_control() || c == '\u{FFFD}')).then_some(s)
}

/// One parsed CMap file: its collection, `usecmap` parent, codespace ranges
/// (byte length, low bytes, high bytes) and `(length, code) -> CID` entries.
#[derive(Default)]
struct CMapFile {
    ordering: Option<String>,
    parent: Option<String>,
    codespace: Vec<(usize, Vec<u8>, Vec<u8>)>,
    cids: BTreeMap<(usize, u32), u32>,
}

/// The tokens of a CMap program that matter here: hex strings, numbers,
/// names, `(strings)` and keywords; `%` comments dropped.
fn cmap_tokens(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let line = line.split('%').next().unwrap_or("");
        let mut rest = line;
        while let Some(start) = rest.find(|c: char| !c.is_whitespace()) {
            rest = &rest[start..];
            let end = match rest.as_bytes()[0] {
                b'<' if !rest.starts_with("<<") => rest.find('>').map_or(rest.len(), |e| e + 1),
                b'(' => rest.find(')').map_or(rest.len(), |e| e + 1),
                _ => rest[1..]
                    .find(|c: char| c.is_whitespace() || "<([/".contains(c))
                    .map_or(rest.len(), |e| e + 1),
            };
            out.push(rest[..end].to_string());
            rest = &rest[end..];
        }
    }
    out
}

/// `<8140>` -> its bytes.
fn hex_bytes(tok: &str) -> Vec<u8> {
    let hex = tok.trim_start_matches('<').trim_end_matches('>');
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("CMap hex"))
        .collect()
}

fn code_value(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |v, &b| (v << 8) | b as u32)
}

fn parse_cmap(src: &str) -> CMapFile {
    let toks = cmap_tokens(src);
    let mut cmap = CMapFile::default();
    let mut i = 0;
    while i < toks.len() {
        match toks[i].as_str() {
            "usecmap" if i > 0 => cmap.parent = Some(toks[i - 1].trim_start_matches('/').into()),
            "/Ordering" => {
                cmap.ordering = toks
                    .get(i + 1)
                    .map(|t| t.trim_matches(&['(', ')'][..]).into())
            }
            "begincodespacerange" => {
                while toks[i + 1] != "endcodespacerange" {
                    let (lo, hi) = (hex_bytes(&toks[i + 1]), hex_bytes(&toks[i + 2]));
                    cmap.codespace.push((lo.len(), lo, hi));
                    i += 2;
                }
            }
            "begincidrange" => {
                while toks[i + 1] != "endcidrange" {
                    let (lo, hi) = (hex_bytes(&toks[i + 1]), hex_bytes(&toks[i + 2]));
                    let cid: u32 = toks[i + 3].parse().expect("cidrange CID");
                    for (k, code) in (code_value(&lo)..=code_value(&hi)).enumerate() {
                        cmap.cids.insert((lo.len(), code), cid + k as u32);
                    }
                    i += 3;
                }
            }
            "begincidchar" => {
                while toks[i + 1] != "endcidchar" {
                    let code = hex_bytes(&toks[i + 1]);
                    let cid: u32 = toks[i + 2].parse().expect("cidchar CID");
                    cmap.cids.insert((code.len(), code_value(&code)), cid);
                    i += 2;
                }
            }
            _ => {}
        }
        i += 1;
    }
    cmap
}

/// Every predefined CMap under `dir/<collection>/`, its `usecmap` chain
/// resolved (the child's entries override its parent's, an absent codespace
/// is inherited, at lookup time), written as `<name>.cmap`: the codespace count, then per
/// range its byte length and low/high bytes; the range count (u32 LE), then
/// `lo, hi, cid` (u32 LE each) per run of consecutive codes on consecutive
/// CIDs, sorted by code. `predefined_cmaps.rs` maps each name to its
/// collection's ordering, its `usecmap` parent and that table.
fn predefined_cmaps(dir: &Path, out: &Path) {
    let mut files: BTreeMap<String, CMapFile> = BTreeMap::new();
    let mut collections: Vec<_> = fs::read_dir(dir)
        .expect("cmap-resources")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.path())
        .collect();
    collections.sort();
    for collection in collections {
        for entry in fs::read_dir(&collection)
            .expect("CMap dir")
            .filter_map(Result::ok)
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            let src = fs::read(entry.path()).expect("CMap");
            files.insert(name, parse_cmap(&String::from_utf8_lossy(&src)));
        }
    }
    let mut arms = String::new();
    for (name, cmap) in &files {
        // The full chain, for the checks: its collection, a codespace, and
        // no code mapped in two lengths (the runtime looks a code up by its
        // value alone).
        let mut chain = vec![cmap];
        while let Some(parent) = chain.last().unwrap().parent.as_deref() {
            chain.push(
                files
                    .get(parent)
                    .unwrap_or_else(|| panic!("{name}: usecmap {parent}")),
            );
        }
        let ordering = chain
            .iter()
            .find_map(|c| c.ordering.clone())
            .expect("Ordering");
        assert!(
            chain.iter().any(|c| !c.codespace.is_empty()),
            "{name}: no codespace"
        );
        let mut resolved: BTreeMap<(usize, u32), u32> = BTreeMap::new();
        for c in chain.iter().rev() {
            resolved.extend(c.cids.iter().map(|(&k, &v)| (k, v)));
        }
        let mut values = std::collections::HashSet::new();
        for (_, code) in resolved.keys() {
            assert!(
                values.insert(*code),
                "{name}: code {code:#x} in two lengths"
            );
        }
        // The table holds the file's own entries; a `usecmap` child (the
        // `-V` CMaps over their `-H`) defers the rest, and an absent
        // codespace, to its parent at lookup time — half the bytes.
        let mut runs: Vec<(u32, u32, u32)> = Vec::new();
        for (&(_, code), &cid) in &cmap.cids {
            match runs.last_mut() {
                Some((lo, hi, start)) if *hi + 1 == code && *start + (code - *lo) == cid => {
                    *hi = code
                }
                _ => runs.push((code, code, cid)),
            }
        }
        let mut blob = vec![cmap.codespace.len() as u8];
        for (len, lo, hi) in &cmap.codespace {
            blob.push(*len as u8);
            blob.extend(lo);
            blob.extend(hi);
        }
        blob.extend((runs.len() as u32).to_le_bytes());
        for (lo, hi, cid) in runs {
            for v in [lo, hi, cid] {
                blob.extend(v.to_le_bytes());
            }
        }
        fs::write(out.join(format!("{name}.cmap")), blob).expect("write CMap table");
        let parent = cmap
            .parent
            .as_deref()
            .map_or("None".to_string(), |p| format!("Some(b\"{p}\")"));
        arms.push_str(&format!(
            "        b\"{name}\" => (b\"{ordering}\", {parent}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{name}.cmap\"))),\n"
        ));
    }
    fs::write(
        out.join("predefined_cmaps.rs"),
        format!(
            "/// A predefined CMap's collection ordering, `usecmap` parent and own code -> CID table.\n\
             #[allow(clippy::type_complexity)]\n\
             pub(crate) fn predefined_cmap_table(name: &[u8]) -> Option<(&'static [u8], Option<&'static [u8]>, &'static [u8])> {{\n    Some(match name {{\n{arms}        _ => return None,\n    }})\n}}\n"
        ),
    )
    .expect("write predefined_cmaps.rs");
}
