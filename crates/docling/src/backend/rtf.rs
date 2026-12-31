//! RTF backend (issue #209) — native, where Python docling reads RTF through
//! LibreOffice (a path it gained after this backend landed). That LibreOffice
//! route publishes groundtruth, so there *is* a reference now, if a narrow
//! one: `legacy_sample` is byte-exact against it (#387). Everything the
//! upstream corpus does not cover follows the DOCX backend's shapes.
//!
//! RTF is a plain-text control-word format (`\b`, `\par`, `\trowd`, …) with
//! `{}` groups scoping formatting state, so this is a hand-rolled tokenizer in
//! the spirit of the AsciiDoc/LaTeX backends — no external parser crate, pure
//! Rust, wasm-clean. What it covers:
//!
//! - paragraphs, `**bold**` / `*italic*` / `~~strike~~` runs (baked into the
//!   text, the docling.rs convention), `\line` breaks, `\page` page breaks
//! - headings from `\outlinelevel` or the stylesheet (`\sN` whose stylesheet
//!   name is "heading N")
//! - lists via the `\listtext`/`\pntext` compatibility markers (`·`-style
//!   markers → bullets, `1.`-style → ordered items with their number)
//! - tables: `\trowd` … `\cell` … `\row` rows, ragged rows padded; nested
//!   groups inside cells contribute their text
//! - embedded pictures: `\pict` with `\pngblip`/`\jpegblip` hex data becomes a
//!   [`Node::Picture`] with the decoded bytes, as does raw `\binN` data
//!   (#1605 — the N bytes are data to every brace scanner of the reader);
//!   `\emfblip`/`\wmetafile` ones are rendered to PNG (`{\nonshppict}`
//!   fallback copies are skipped)
//! - equations: `{\mmath{\*\moMath …}}` — OMML in control-word form — is
//!   rebuilt as OMML and converted to LaTeX by the DOCX backend's `omml.rs`
//!   (inline `$…$`, or a formula when the paragraph holds nothing else); the
//!   `{\mmathPict}` fallback picture is skipped (#578)
//! - encodings: `\'xx` bytes through the code page of the current font
//!   (`\fcharset` / `\cpg`), else the document's `\ansicpg` (1252 default),
//!   double-byte pages included (#1517); `\uN` unicode with the `\uc` skip
//!   protocol
//!
//! Page headers and footers (`\header`, `\footerf`, …) are read onto the
//! furniture layer after the body (#1608). Info/font/color destinations are
//! skipped, as are unknown
//! `{\*\…}` destinations (per spec, a reader that does not understand a
//! starred destination must ignore it). Fields keep their `\fldrslt` (the
//! last rendered result) and drop the instruction.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

use docling_core::{DoclingDocument, Node, PictureImage, Table};

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// A control word or symbol of the font table: the three that matter with
/// their number.
static FONT_WORD: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"\\(?:(f|fcharset|cpg)(\d{1,9})|[a-z]+|[^a-z])")
        .expect("font table regex")
});

pub struct RtfBackend;

impl DeclarativeBackend for RtfBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        // RTF is 7-bit ASCII by design (non-ASCII travels as \'xx / \uN), but
        // real files are sometimes saved with raw high bytes — parse the raw
        // bytes directly so each high byte goes through the document codepage
        // instead of failing UTF-8 validation or double-encoding as UTF-8.
        if !source.bytes.trim_ascii_start().starts_with(b"{\\rtf") {
            return Err(ConversionError::Parse("rtf: missing {\\rtf header".into()));
        }
        let mut doc = DoclingDocument::new(&source.name);
        let mut parser = Parser::new(&source.bytes);
        parser.run(&mut doc);
        // The headers and footers (#1608), after the body and ahead of the
        // notes, shaped as the `.doc` and DOCX readers shape theirs: a
        // furniture `section` group named `page header` / `page footer`
        // per story. Markdown leaves them out unless asked for furniture.
        for (footer, texts) in parser.furniture {
            doc.push(Node::Group {
                label: "section".into(),
                name: Some(if footer { "page footer" } else { "page header" }.into()),
                layer: Some(docling_core::ContentLayer::Furniture),
                children: texts
                    .into_iter()
                    .map(|text| Node::Paragraph { text })
                    .collect(),
            });
        }
        // After the body, as the `.doc` reader's (#1521).
        for text in parser.notes {
            doc.push(Node::FurnitureText {
                label: "footnote".into(),
                text,
            });
        }
        // The comments (#1554), after the notes as the `.doc` reader's: a
        // notes-layer `comment_section` each, named `comment-{i}`, which the
        // paragraph holding the reference mark points at.
        for (i, text) in parser.comments.into_iter().enumerate() {
            doc.push(Node::CommentSection {
                name: format!("comment-{i}"),
                text,
                refs_note_text: false,
                grouped: true,
            });
        }
        Ok(doc)
    }
}

/// Per-group state, cloned on `{` and restored on `}` (RTF's scoping rule).
#[derive(Clone, Default)]
struct GroupState {
    bold: bool,
    italic: bool,
    strike: bool,
    /// Inside a destination whose content must not become body text
    /// (fonttbl, info, header, an unknown `{\*\…}`, …).
    skip: bool,
    /// `\ucN`: how many fallback characters follow each `\uN`.
    uc: usize,
    /// `\intbl`: this paragraph belongs to the current table row.
    in_table: bool,
    /// `\sN` style handle (heading lookup via the stylesheet).
    style: Option<i32>,
    /// `\outlinelevelN` (0-based).
    outline: Option<u8>,
    /// `\ilvlN` list nesting level (0-based).
    ilvl: u8,
    /// `\lsN`: the list override the paragraph belongs to — Word's list
    /// identity, what `numId` is in DOCX. Writers that emit only the
    /// `\listtext` compatibility markers leave it unset.
    ls: Option<i32>,
    /// `\fN`; unset, the document's default font.
    font: Option<i64>,
    /// Inside `{\nonshppict …}`: the WMF copy Word writes for readers that
    /// predate `\shppict`, of a picture already read from the `\shppict`.
    nonshppict: bool,
}

/// One formatted run of paragraph text.
struct Run {
    text: String,
    bold: bool,
    italic: bool,
    strike: bool,
    /// An equation: `text` is its LaTeX, rendered `$…$` inline (or `$$…$$`
    /// when the paragraph holds nothing else).
    math: bool,
    /// A nested field's result: Markdown already, markers and all — its
    /// text takes no literal marks and no run is merged into it.
    baked: bool,
}

/// The pending `\listtext`/`\pntext` marker for the paragraph being built:
/// `(ordered, display number, marker, multilevel prefix)`. A multilevel
/// number ("1.1.") renders as a bullet with the prefix baked into the text —
/// the DOCX backend's docling convention.
type ListMarker = (bool, u64, String, Option<String>);

/// Maximum nesting depth for recursive `\field` / `\fldrslt` parsing.
const MAX_FIELD_DEPTH: usize = 16;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    field_depth: usize,
    stack: Vec<GroupState>,
    state: GroupState,
    codepage: u32,
    /// The code page of each font whose table entry gives one.
    font_pages: Rc<HashMap<i64, u32>>,
    /// `\deffN`.
    default_font: i64,
    /// Text bytes not decoded yet: in a double-byte page two of them, each
    /// its own `\'xx`, are one character.
    pending: Vec<u8>,
    /// The first half of a character `\u` spells as two surrogates.
    high_surrogate: Option<u32>,
    /// Style handle → heading level, from `{\stylesheet …}` names.
    heading_styles: Vec<(i32, u8)>,
    runs: Vec<Run>,
    list_marker: Option<ListMarker>,
    /// The text of each footnote and endnote, in document order.
    notes: Vec<String>,
    /// The page headers and footers (#1608): `(footer, paragraphs)` per
    /// story, each paragraph once per kind — a header is repeated at every
    /// section, and the first-page / left / right variants mostly agree.
    furniture: Vec<(bool, Vec<String>)>,
    furniture_seen: std::collections::HashSet<(bool, String)>,
    /// The text of each comment (`{\*\annotation …}`, #1554), in document
    /// order: docling's `[author: {name} ({initials}), time: {date}]: {text}`.
    comments: Vec<String>,
    /// The comments anchored since the last item was written, each with
    /// whether its mark sits in a table: the paragraph (or the table) that
    /// is written next points at them.
    anchored: Vec<(usize, bool)>,
    /// `{\*\atnid …}` / `{\*\atnauthor …}`: the initials and the name of
    /// the reviewer of the comment that follows.
    atn_id: String,
    atn_author: String,
    /// Reading a note, whose node holds plain text: no Markdown markers.
    plain: bool,
    /// Reading a page header or footer (#1608): a page-number field
    /// (`PAGE`, `NUMPAGES`, `SECTIONPAGES`) holds whatever page Word drew
    /// last, not content, and is left out — docling keeps nothing of
    /// `word_sample.docx`'s page-number footer either.
    page_furniture: bool,
    prev_was_list: bool,
    /// The previous list item's `(\ls, ordered, level)`, for the list-boundary
    /// flag (#385): a different `\ls` is a different list; without `\ls` on
    /// both sides, a marker-kind flip at the top level is.
    prev_list_key: Option<(Option<i32>, bool, u8)>,
    /// The `\ilvl` the current list opened at: docling's Word backend
    /// (`_add_list_item`'s `level_at_new_list`) nests relative to it, so a
    /// list whose first paragraph sits at `\ilvl1` is a top-level list,
    /// not a sub-list without a parent item (which Markdown would hang on
    /// an empty item, docling-core#883).
    list_base: u8,
    /// The table being assembled: completed rows (cells + their defs) and
    /// the current row's cells.
    rows: Vec<(Vec<String>, Vec<CellDef>)>,
    cells: Vec<String>,
    /// Per-cell definitions from the row prelude (`\cellx` closes one):
    /// right boundary in twips + merge-continuation flags. LibreOffice
    /// expresses horizontal merges as one *wide* cell, so the boundary grid
    /// is what recovers the column structure; Word-style `\clmrg` flags are
    /// carried too.
    cell_defs: Vec<CellDef>,
    pending_hmerge: bool,
    pending_vmerge: bool,
    /// The token being read is the first of its group, where a `\*` marks
    /// the destination that follows.
    group_head: bool,
}

/// One `\cellx` definition from a row prelude.
#[derive(Clone, Copy)]
struct CellDef {
    right: i64,
    hcont: bool,
    vcont: bool,
}

impl<'a> Parser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Parser {
            bytes,
            pos: 0,
            field_depth: 0,
            stack: Vec::new(),
            state: GroupState {
                uc: 1,
                ..GroupState::default()
            },
            codepage: 1252,
            font_pages: Rc::default(),
            default_font: 0,
            pending: Vec::new(),
            high_surrogate: None,
            heading_styles: Vec::new(),
            runs: Vec::new(),
            list_marker: None,
            notes: Vec::new(),
            furniture: Vec::new(),
            furniture_seen: Default::default(),
            comments: Vec::new(),
            anchored: Vec::new(),
            atn_id: String::new(),
            atn_author: String::new(),
            plain: false,
            page_furniture: false,
            prev_was_list: false,
            prev_list_key: None,
            list_base: 0,
            rows: Vec::new(),
            cells: Vec::new(),
            cell_defs: Vec::new(),
            pending_hmerge: false,
            pending_vmerge: false,
            group_head: false,
        }
    }

    fn run(&mut self, doc: &mut DoclingDocument) {
        let mut opened = false;
        while let Some(b) = self.next_byte() {
            // A line break between the `{` and its first token is nothing.
            let newline = matches!(b, b'\r' | b'\n');
            self.group_head = opened;
            opened = b == b'{' || (opened && newline);
            match b {
                b'{' => {
                    self.flush_bytes();
                    self.stack.push(self.state.clone());
                }
                b'}' => {
                    self.flush_bytes();
                    if let Some(prev) = self.stack.pop() {
                        self.state = prev;
                    }
                }
                b'\\' => self.control(doc),
                b'\r' | b'\n' => {} // literal newlines are insignificant
                _ => self.text_byte(b),
            }
        }
        self.flush_bytes();
        self.flush_paragraph(doc);
        self.flush_table(doc);
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.bytes.get(self.pos).copied();
        if b.is_some() {
            self.pos += 1;
        }
        b
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// A control word (`\word` + optional signed integer + one optional
    /// delimiting space) or control symbol (single non-alphabetic byte).
    fn control(&mut self, doc: &mut DoclingDocument) {
        let Some(b) = self.peek() else { return };
        if !b.is_ascii_alphabetic() {
            self.pos += 1;
            self.control_symbol(b, doc);
            return;
        }
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        let word: String = self.bytes[start..self.pos]
            .iter()
            .map(|&b| b as char)
            .collect();
        let mut param: Option<i64> = None;
        let num_start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos > num_start {
            param = String::from_utf8_lossy(&self.bytes[num_start..self.pos])
                .parse()
                .ok();
        }
        // The single space after a control word is part of the control word.
        if self.peek() == Some(b' ') {
            self.pos += 1;
        }
        self.flush_bytes();
        self.control_word(&word, param, doc);
    }

    fn control_symbol(&mut self, b: u8, doc: &mut DoclingDocument) {
        match b {
            b'\'' => {
                // \'xx — one byte in the current code page.
                let hex: String = (0..2)
                    .filter_map(|_| self.next_byte().map(|b| b as char))
                    .collect();
                if let Ok(v) = u8::from_str_radix(&hex, 16) {
                    self.text_byte(v);
                }
            }
            b'*' => {
                // {\*\dest …}: ignorable destination. The known ones we *do*
                // read re-enable themselves in control_word. Further into a
                // group it marks nothing: StarWriter writes one before a
                // character style, `{\i0\*\cs7 text}` (#1511).
                self.state.skip |= self.group_head;
            }
            b'~' => self.push_char('\u{00A0}'),
            b'-' => {} // optional hyphen
            b'_' => self.push_char('-'),
            // A byte like any other: these are second bytes in Shift_JIS,
            // GBK and Big5.
            b'\\' | b'{' | b'}' => self.text_byte(b),
            // A backslash at the end of a line is a `\par` — how macOS
            // TextEdit ends every paragraph (#1519). Of a CR LF the second
            // byte is an insignificant line break.
            b'\r' | b'\n' => {
                self.flush_bytes();
                self.control_word("par", None, doc);
            }
            _ => {}
        }
    }

    fn control_word(&mut self, word: &str, param: Option<i64>, doc: &mut DoclingDocument) {
        match word {
            // The paragraphs of a skipped destination end no body paragraph.
            "par" if self.state.skip => {}
            "ansicpg" => {
                if let Some(cp) = param {
                    self.codepage = cp as u32;
                }
            }
            "deff" => self.default_font = param.unwrap_or(0),
            "f" => self.state.font = param,
            "uc" => self.state.uc = param.unwrap_or(1).max(0) as usize,
            "u" => {
                if let Some(v) = param {
                    // Signed 16-bit: negative values wrap (e.g. -3999 → 61537).
                    let cp = if v < 0 { v + 65536 } else { v } as u32;
                    if let Some(ch) = unicode_char(cp, &mut self.high_surrogate) {
                        self.push_char(ch);
                    }
                    self.skip_unicode_fallback();
                }
            }
            // Formatting toggles: \b on, \b0 off.
            "b" => self.state.bold = param != Some(0),
            "i" => self.state.italic = param != Some(0),
            "strike" => self.state.strike = param != Some(0),
            "plain" => {
                self.state.bold = false;
                self.state.italic = false;
                self.state.strike = false;
                self.state.font = None;
            }
            "s" => self.state.style = param.map(|p| p as i32),
            "outlinelevel" => self.state.outline = param.map(|p| p.clamp(0, 8) as u8),
            "ilvl" => self.state.ilvl = param.unwrap_or(0).clamp(0, 8) as u8,
            "ls" => self.state.ls = param.map(|p| p as i32),
            "pard" => {
                // Paragraph-default reset clears paragraph-scoped properties.
                self.state.style = None;
                self.state.outline = None;
                self.state.in_table = false;
                self.state.ilvl = 0;
                self.state.ls = None;
            }
            "intbl" => self.state.in_table = true,
            // Row prelude: \trowd starts the cell definitions, each \cellx
            // closes one carrying any pending merge-continuation flags.
            "trowd" => {
                self.cell_defs.clear();
                self.pending_hmerge = false;
                self.pending_vmerge = false;
            }
            "clmrg" => self.pending_hmerge = true,
            "clvmrg" => self.pending_vmerge = true,
            "cellx" => {
                self.cell_defs.push(CellDef {
                    right: param.unwrap_or(0),
                    hcont: self.pending_hmerge,
                    vcont: self.pending_vmerge,
                });
                self.pending_hmerge = false;
                self.pending_vmerge = false;
            }
            "par" => self.flush_paragraph(doc),
            "line" => self.push_char('\n'),
            "tab" => self.push_char('\t'),
            // Typographic entities Word/LibreOffice write as control words.
            "emdash" => self.push_char('\u{2014}'),
            "endash" => self.push_char('\u{2013}'),
            "bullet" => self.push_char('\u{2022}'),
            "lquote" => self.push_char('\u{2018}'),
            "rquote" => self.push_char('\u{2019}'),
            "ldblquote" => self.push_char('\u{201C}'),
            "rdblquote" => self.push_char('\u{201D}'),
            "enspace" | "emspace" | "qmspace" => self.push_char(' '),
            "zwnj" => self.push_char('\u{200C}'),
            "zwj" => self.push_char('\u{200D}'),
            "page" => {
                self.flush_paragraph(doc);
                self.flush_table(doc);
                doc.push(Node::PageBreak);
            }
            "cell" => self.end_cell(),
            "row" => self.end_row(),
            "nestcell" | "nestrow" => {} // nested tables flatten into the cell
            "stylesheet" => self.read_stylesheet(),
            // `\binN`: the N bytes after it are data, never RTF — a brace
            // among them would open or close a group (#1605).
            "bin" => {
                self.take_binary(param);
            }
            "pict" if !self.state.nonshppict => self.read_picture(doc),
            // `{\mmathPict …}` is the picture of the equation that precedes
            // it, for readers without math support — skipped like a
            // `\nonshppict` copy (#578; it used to surface as an image
            // placeholder ahead of the paragraph).
            "nonshppict" | "mmathPict" => {
                self.state.skip = true;
                self.state.nonshppict = true;
            }
            // `{\mmath …}`: an equation (RTF's spelling of OMML, #578).
            "mmath" => self.read_math(),
            "fonttbl" => self.read_font_table(),
            "colortbl" | "info" | "listtable" | "listoverridetable" | "ftnsep" | "ftnsepc" => {
                self.state.skip = true;
            }
            "header" | "headerl" | "headerr" | "headerf" => self.read_header_footer(false),
            "footer" | "footerl" | "footerr" | "footerf" => self.read_header_footer(true),
            "footnote" => self.read_note(),
            // A comment (#1554): who wrote it comes first, the text in the
            // `{\*\annotation}` destination after the reference mark.
            "atnid" => self.atn_id = self.capture_group_text().trim().to_string(),
            "atnauthor" => self.atn_author = self.capture_group_text().trim().to_string(),
            "annotation" => self.read_annotation(),
            // Text inside a shape (`{\shp{\*\shpinst …{\shptxt …}}}`) is body
            // content — re-enable it inside the otherwise-skipped shape
            // destination, the way docling renders DOCX textboxes.
            "shptxt" => self.state.skip = false,
            // A field: HYPERLINK instructions become `[result](url)` (the
            // docling DOCX convention); any other field keeps its \fldrslt
            // (the last rendered result) and drops the instruction.
            "field" => self.read_field(),
            // Fallbacks for a bare \fldinst/\fldrslt outside a \field group
            // (malformed writers): machinery skipped, result kept.
            "fldinst" => self.state.skip = true,
            "fldrslt" => self.state.skip = false,
            // The list-marker compatibility text: capture it to type the
            // paragraph, but keep it out of the body text.
            "listtext" | "pntext" => {
                let marker = self.capture_group_text();
                self.list_marker = Some(classify_marker(&marker));
            }
            _ => {} // unknown control words are ignored per spec
        }
    }

    /// `{\fonttbl{\f0\fcharset204 Arial Cyr;}…}` (the entries' own braces
    /// are optional): the code page each font's bytes are in. Consumes the
    /// group up to its `}`.
    fn read_font_table(&mut self) {
        let end = group_end(self.bytes, self.pos);
        let table = self.bytes.get(self.pos..end).unwrap_or_default();
        self.pos = end;
        let mut pages = HashMap::new();
        let mut font = None;
        for m in FONT_WORD.captures_iter(table) {
            let (Some(name), Some(value)) = (m.get(1), m.get(2)) else {
                continue;
            };
            let value: u32 = std::str::from_utf8(value.as_bytes())
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            match (name.as_bytes(), font) {
                (b"f", _) => font = Some(i64::from(value)),
                // `\cpg` is the more exact of the two, whichever is first.
                (b"cpg", Some(f)) if value != 0 => {
                    pages.insert(f, value);
                }
                (b"fcharset", Some(f)) => {
                    if let Some(page) = charset_code_page(value) {
                        pages.entry(f).or_insert(page);
                    }
                }
                _ => {}
            }
        }
        self.font_pages = Rc::new(pages);
    }

    /// `{\mmath{\*\moMath …}}` — read the rest of the group, rebuild the
    /// OMML it spells (see [`rtf_math_to_omml`]) and push each equation's
    /// LaTeX as a math run, through the converter the DOCX backend uses.
    /// A group with no equation in it — LibreOffice writes
    /// `{\mmath {\*\shppict …}}` for a formula it could only keep as a
    /// picture — is left to the main loop, so that picture still surfaces.
    fn read_math(&mut self) {
        if self.state.skip {
            return;
        }
        let start = self.pos;
        let end = group_end(self.bytes, start);
        let xml = rtf_math_to_omml(&self.bytes[start..end], self.codepage);
        let Ok(tree) = roxmltree::Document::parse(&xml) else {
            return;
        };
        let equations: Vec<String> = tree
            .descendants()
            .filter(|n| n.has_tag_name("oMath"))
            .map(crate::backend::omml::to_latex)
            .filter(|latex| !latex.is_empty())
            .collect();
        if equations.is_empty() {
            return;
        }
        self.pos = end; // the closing `}` is left to the main loop
        self.runs.extend(equations.into_iter().map(|text| Run {
            text,
            bold: false,
            italic: false,
            strike: false,
            math: true,
            baked: false,
        }));
    }

    /// After `\uN`, skip the next `uc` fallback characters (each `\'xx`
    /// counts as one).
    fn skip_unicode_fallback(&mut self) {
        let mut left = self.state.uc;
        while left > 0 {
            // A raw line break is no character of the fallback (#1543):
            // Word wraps its lines anywhere, `\u12293` and its `\'81\'58`
            // included.
            if matches!(self.peek(), Some(b'\r' | b'\n')) {
                self.pos += 1;
                continue;
            }
            left -= 1;
            match self.peek() {
                Some(b'\\') if self.bytes.get(self.pos + 1) == Some(&b'\'') => {
                    self.pos += 4; // \'xx
                }
                Some(b'{') | Some(b'}') | Some(b'\\') | None => break,
                _ => self.pos += 1,
            }
        }
    }

    /// Consume the rest of the current group (after `\listtext`-style words)
    /// and return its plain text; formatting and destinations inside are
    /// dropped. Assumes the group's `{` was already consumed.
    fn capture_group_text(&mut self) -> String {
        let mut depth = 0usize;
        let mut out = String::new();
        while let Some(b) = self.next_byte() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    if depth == 0 {
                        // Re-run the group close on the main loop's stack.
                        self.pos -= 1;
                        break;
                    }
                    depth -= 1;
                }
                b'\\' => {
                    // Only \'xx and \tab contribute text inside a marker.
                    if self.peek() == Some(b'\'') {
                        self.pos += 1;
                        let hex: String = (0..2)
                            .filter_map(|_| self.next_byte().map(|b| b as char))
                            .collect();
                        if let Ok(v) = u8::from_str_radix(&hex, 16) {
                            out.push(decode_byte(v, self.codepage));
                        }
                    } else {
                        while self
                            .peek()
                            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'-')
                        {
                            self.pos += 1;
                        }
                        if self.peek() == Some(b' ') {
                            self.pos += 1;
                        }
                    }
                }
                b'\r' | b'\n' => {}
                _ => out.push(b as char),
            }
        }
        out
    }

    /// `{\stylesheet {\s1 …heading 1;}{\s2 …heading 2;}…}`: map style handles
    /// whose *name* (the trailing plain text before `;`) is "heading N".
    fn read_stylesheet(&mut self) {
        let mut depth = 0usize;
        let mut style: Option<i32> = None;
        let mut name = String::new();
        while let Some(b) = self.next_byte() {
            match b {
                b'{' => {
                    depth += 1;
                    style = None;
                    name.clear();
                }
                b'}' => {
                    if depth == 0 {
                        self.pos -= 1; // main loop pops the stylesheet group
                        break;
                    }
                    depth -= 1;
                }
                b';' => {
                    if let (Some(s), Some(level)) = (style, heading_level(&name)) {
                        self.heading_styles.push((s, level));
                    }
                }
                b'\\' => {
                    let start = self.pos;
                    while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
                        self.pos += 1;
                    }
                    let word: String = self.bytes[start..self.pos]
                        .iter()
                        .map(|&b| b as char)
                        .collect();
                    let num_start = self.pos;
                    if self.peek() == Some(b'-') {
                        self.pos += 1;
                    }
                    while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        self.pos += 1;
                    }
                    if word == "s" && self.pos > num_start {
                        style = String::from_utf8_lossy(&self.bytes[num_start..self.pos])
                            .parse()
                            .ok();
                    }
                    if self.peek() == Some(b' ') {
                        self.pos += 1;
                    }
                }
                b'\r' | b'\n' => {}
                _ => name.push(b as char),
            }
        }
    }

    /// `{\pict \pngblip|\jpegblip … <hex>}` → a picture node with the decoded
    /// bytes. A metafile (`\emfblip`, `\wmetafileN` — a WMF without its
    /// placeable header, sized by `\picwgoal`/`\pichgoal` twips) is rendered
    /// to PNG (#536). The data is the hexadecimal digits directly in the
    /// group — not those of a nested `{\*\picprop …}` or `{\*\blipuid …}`,
    /// whose property names spell digits too (#1540) — or the raw bytes of
    /// a `\binN` (#1605).
    fn read_picture(&mut self, doc: &mut DoclingDocument) {
        let mut depth = 0usize;
        let mut mimetype: Option<&'static str> = None;
        let mut metafile = false;
        let mut goal: (Option<i64>, Option<i64>) = (None, None);
        let mut hex = String::new();
        let mut binary: Vec<u8> = Vec::new();
        while let Some(b) = self.next_byte() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    if depth == 0 {
                        self.pos -= 1;
                        break;
                    }
                    depth -= 1;
                }
                b'\\' => {
                    let start = self.pos;
                    while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
                        self.pos += 1;
                    }
                    let word: String = self.bytes[start..self.pos]
                        .iter()
                        .map(|&b| b as char)
                        .collect();
                    let num = self.pos;
                    while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'-') {
                        self.pos += 1;
                    }
                    let param: Option<i64> = std::str::from_utf8(&self.bytes[num..self.pos])
                        .ok()
                        .and_then(|n| n.parse().ok());
                    if self.peek() == Some(b' ') {
                        self.pos += 1;
                    }
                    match word.as_str() {
                        "pngblip" => mimetype = Some("image/png"),
                        "jpegblip" => mimetype = Some("image/jpeg"),
                        "emfblip" | "wmetafile" => metafile = true,
                        "picwgoal" => goal.0 = param,
                        "pichgoal" => goal.1 = param,
                        "bin" => {
                            let data = self.take_binary(param);
                            if depth == 0 {
                                binary.extend_from_slice(data);
                            }
                        }
                        _ => {}
                    }
                }
                b if depth == 0 && b.is_ascii_hexdigit() => hex.push(b as char),
                _ => {}
            }
        }
        if (hex.is_empty() && binary.is_empty()) || (mimetype.is_none() && !metafile) {
            return;
        }
        let data: Vec<u8> = if binary.is_empty() {
            hex.as_bytes()
                .chunks_exact(2)
                .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
                .collect()
        } else {
            binary
        };
        let Some(mimetype) = mimetype else {
            // 15 twips per pixel at 96 dpi.
            let hint = match goal {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some((w as f64 / 15.0, h as f64 / 15.0)),
                _ => None,
            };
            if let Some(image) = super::metafile::render(&data, hint) {
                doc.push(Node::Picture {
                    caption: None,
                    caption_href: None,
                    image: Some(image),
                    classification: None,
                    description: None,
                    caption_parent: Default::default(),
                    caption_location: None,
                });
            }
            return;
        };
        let (width, height) = image_size(mimetype, &data).unwrap_or((0, 0));
        doc.push(Node::Picture {
            caption: None,
            caption_href: None,
            image: Some(PictureImage {
                dpi: PictureImage::DEFAULT_DPI,
                mimetype: mimetype.to_string(),
                width,
                height,
                data,
                display_size: None,
            }),
            classification: None,
            description: None,
            caption_parent: Default::default(),
            caption_location: None,
        });
    }

    /// The data of a `\binN` whose control word was just read: the next N
    /// bytes, as they are, cut at the end of the input. The parser moves
    /// past them.
    fn take_binary(&mut self, len: Option<i64>) -> &'a [u8] {
        let bytes = self.bytes;
        let end = binary_end(bytes.len(), self.pos, len);
        let data = bytes.get(self.pos..end).unwrap_or_default();
        self.pos = end;
        data
    }

    /// Consume the whole `{\field …}` group (its `{` already handled by the
    /// main loop): a HYPERLINK instruction wraps the rendered `\fldrslt` as a
    /// Markdown link; other instructions (PAGEREF, TOC, …) keep the result
    /// text alone. The result is inline RTF, so it runs through a nested
    /// parser — formatting inside the link stays baked (`[**docs**](url)`).
    fn read_field(&mut self) {
        // Too deep for one more nested parser: the group is left to the main
        // loop, which skips a bare `\fldinst` and reads a bare `\fldrslt` as
        // text — the words survive, the link around them does not. (Not in
        // a skipped destination, where `\fldrslt` would switch text back on.)
        if self.field_depth >= MAX_FIELD_DEPTH && !self.state.skip {
            return;
        }
        let start = self.pos;
        let mut depth = 0usize;
        while let Some(b) = self.next_byte() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    if depth == 0 {
                        self.pos -= 1; // main loop pops the field group
                        break;
                    }
                    depth -= 1;
                }
                b'\\' => {
                    // Escaped braces must not distort the depth count, nor
                    // the braces of `\binN` data (#1605).
                    if matches!(self.peek(), Some(b'{') | Some(b'}') | Some(b'\\')) {
                        self.pos += 1;
                    } else if let Some(end) = skip_bin(self.bytes, self.pos - 1) {
                        self.pos = end;
                    }
                }
                _ => {}
            }
        }
        if self.state.skip {
            return;
        }
        let raw = &self.bytes[start..self.pos];
        if self.page_furniture && is_page_number_field(raw) {
            return;
        }
        let Some(inner) = extract_group(raw, b"fldrslt") else {
            return;
        };
        let result = self
            .read_nested(inner, self.plain)
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } | Node::Heading { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        // The nested parser trims its paragraphs, so the spaces at the edges
        // of the result are read off its source (#1615): a field per word,
        // the space between two words a field of its own, joined the words
        // ("the" " " "manual" → "themanual"). They go around the link, as
        // a space never belongs inside `[…]`.
        let plain = group_text(inner);
        let lead = plain.starts_with(char::is_whitespace);
        let trail = plain.ends_with(char::is_whitespace);
        if result.is_empty() {
            if lead {
                self.push_space_run();
            }
            return;
        }
        if lead {
            self.push_space_run();
        }
        // Inside a table cell docling renders a hyperlink as its plain text
        // (the DOCX backend's cell convention); body text gets the Markdown
        // link.
        let text = match field_instruction_url(raw) {
            Some(url) if !self.state.in_table && !self.plain => {
                docling_core::hyperlink::markdown_link(&result, &url)
            }
            _ => result,
        };
        // The nested parser already baked the formatting — append verbatim.
        self.runs.push(Run {
            text,
            bold: false,
            italic: false,
            strike: false,
            math: false,
            baked: true,
        });
        if trail {
            self.push_space_run();
        }
    }

    /// One space as a plain run — the edge of a field's result (#1615).
    fn push_space_run(&mut self) {
        self.runs.push(Run {
            text: " ".to_string(),
            bold: false,
            italic: false,
            strike: false,
            math: false,
            baked: true,
        });
    }

    /// Convert a part of the file on its own, with the fonts and code page
    /// of this parser; the notes in it are this one's.
    fn read_nested(&mut self, rtf: &[u8], plain: bool) -> DoclingDocument {
        let mut doc = DoclingDocument::new("nested");
        let mut nested = Parser::new(rtf);
        nested.plain = plain;
        nested.page_furniture = self.page_furniture;
        nested.codepage = self.codepage;
        nested.font_pages = self.font_pages.clone();
        nested.default_font = self.default_font;
        nested.state.font = self.state.font;
        nested.field_depth = self.field_depth + 1;
        nested.run(&mut doc);
        self.notes.append(&mut nested.notes);
        doc
    }

    /// `{\footnote …}`, an endnote with `\ftnalt` in it (#1521): the note's
    /// paragraphs, joined with a space like the DOCX backend's. Consumes the
    /// group up to its `}`; the text around it goes on as if it were not
    /// there.
    fn read_note(&mut self) {
        let start = self.pos;
        self.pos = group_end(self.bytes, start);
        if self.state.skip || self.field_depth >= MAX_FIELD_DEPTH {
            return;
        }
        let bytes = self.bytes;
        let note = self.read_nested(bytes.get(start..self.pos).unwrap_or_default(), true);
        let mut parts: Vec<&str> = Vec::new();
        for node in note.nodes() {
            match node {
                Node::Paragraph { text }
                | Node::Heading { text, .. }
                | Node::ListItem { text, .. } => parts.push(text),
                Node::Formula { latex, .. } => parts.push(latex),
                Node::Table(table) => parts.extend(table.rows.iter().flatten().map(String::as_str)),
                _ => {}
            }
        }
        parts.retain(|p| !p.trim().is_empty());
        if !parts.is_empty() {
            self.notes.push(parts.join(" "));
        }
    }

    /// A `{\header …}` / `{\footer …}` group and its first-page, left and
    /// right variants (#1608): its paragraphs (a table's cells one by one)
    /// join the furniture, each distinct text once per kind. Consumes the
    /// group up to its `}`. A note inside a header is not a note of the
    /// document: what the nested read gathered is dropped.
    fn read_header_footer(&mut self, footer: bool) {
        let start = self.pos;
        self.pos = group_end(self.bytes, start);
        if self.state.skip || self.field_depth >= MAX_FIELD_DEPTH {
            return;
        }
        let bytes = self.bytes;
        let notes = self.notes.len();
        let outer = std::mem::replace(&mut self.page_furniture, true);
        let part = self.read_nested(bytes.get(start..self.pos).unwrap_or_default(), true);
        self.page_furniture = outer;
        self.notes.truncate(notes);
        let mut texts: Vec<String> = Vec::new();
        for node in part.nodes() {
            match node {
                Node::Paragraph { text }
                | Node::Heading { text, .. }
                | Node::ListItem { text, .. } => texts.push(text.clone()),
                Node::Table(table) => texts.extend(table.rows.iter().flatten().cloned()),
                _ => {}
            }
        }
        texts.retain(|t| !t.trim().is_empty() && self.furniture_seen.insert((footer, t.clone())));
        if !texts.is_empty() {
            self.furniture.push((footer, texts));
        }
    }

    /// The `{\*\annotation …}` group (#1554): the comment's paragraphs,
    /// joined with a space like a note's, behind docling's head — the
    /// reviewer from the `\atnid` / `\atnauthor` before it, the date from
    /// its `{\*\atndate N}` (a `DTTM`, as in a `.doc`). The `\*` before it
    /// skipped the group; whether it is in a skipped destination is the
    /// enclosing group's state.
    fn read_annotation(&mut self) {
        let start = self.pos;
        self.pos = group_end(self.bytes, start);
        let initials = std::mem::take(&mut self.atn_id);
        let author = std::mem::take(&mut self.atn_author);
        let skipped = self.stack.last().is_some_and(|s| s.skip);
        if skipped || self.field_depth >= MAX_FIELD_DEPTH {
            return;
        }
        let bytes = self.bytes;
        let raw = bytes.get(start..self.pos).unwrap_or_default();
        let note = self.read_nested(raw, true);
        let mut parts: Vec<&str> = Vec::new();
        for node in note.nodes() {
            match node {
                Node::Paragraph { text }
                | Node::Heading { text, .. }
                | Node::ListItem { text, .. } => parts.push(text),
                Node::Formula { latex, .. } => parts.push(latex),
                Node::Table(table) => parts.extend(table.rows.iter().flatten().map(String::as_str)),
                _ => {}
            }
        }
        parts.retain(|p| !p.trim().is_empty());
        let text = parts.join(" ");
        let date = extract_group(raw, b"atndate")
            .and_then(|d| std::str::from_utf8(d).ok()?.trim().parse::<i64>().ok())
            // A long, written signed by some writers.
            .and_then(|v| crate::backend::doc::dttm_to_iso(v as u32));
        let mut head: Vec<String> = Vec::new();
        match (author.is_empty(), initials.is_empty()) {
            (false, false) => head.push(format!("author: {author} ({initials})")),
            (false, true) => head.push(format!("author: {author}")),
            (true, false) => head.push(format!("author: {initials}")),
            (true, true) => {}
        }
        if let Some(date) = date {
            head.push(format!("time: {date}"));
        }
        let text = if head.is_empty() {
            text
        } else {
            format!("[{}]: {text}", head.join(", "))
        };
        self.anchored
            .push((self.comments.len(), self.state.in_table));
        self.comments.push(text);
    }

    /// Point the item just written (if any was) at the comments anchored
    /// in it (#1554): docling's `comments` back-references, as the DOCX
    /// and `.doc` backends write them.
    fn attach_comments(&mut self, doc: &mut DoclingDocument, before: usize, table: bool) {
        if doc.nodes().len() <= before || !self.anchored.iter().any(|&(_, t)| t == table) {
            return;
        }
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.anchored)
            .into_iter()
            .partition(|&(_, t)| t == table);
        self.anchored = rest;
        if let Some(inner) = doc.nodes_mut().pop() {
            doc.push(Node::Commented {
                comments: mine.into_iter().map(|(i, _)| i).collect(),
                inner: Box::new(inner),
            });
        }
    }

    fn push_char(&mut self, ch: char) {
        self.flush_bytes();
        self.append(ch);
    }

    fn append(&mut self, ch: char) {
        self.high_surrogate = None;
        if self.state.skip {
            return;
        }
        let (bold, italic, strike) = (self.state.bold, self.state.italic, self.state.strike);
        match self.runs.last_mut() {
            Some(run)
                if !run.math
                    && !run.baked
                    && run.bold == bold
                    && run.italic == italic
                    && run.strike == strike =>
            {
                run.text.push(ch);
            }
            _ => self.runs.push(Run {
                text: ch.to_string(),
                bold,
                italic,
                strike,
                math: false,
                baked: false,
            }),
        }
    }

    fn text_byte(&mut self, b: u8) {
        if !self.state.skip {
            self.pending.push(b);
        }
    }

    /// Decode the text bytes gathered since the last control word or brace,
    /// all of them in the font and formatting still in force.
    fn flush_bytes(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.pending);
        let font = self.state.font.unwrap_or(self.default_font);
        let page = self.font_pages.get(&font).copied();
        for ch in decode_bytes(&bytes, page.unwrap_or(self.codepage)).chars() {
            self.append(ch);
        }
    }

    /// Render the accumulated runs as one Markdown-baked string (the docling.rs
    /// convention — `**bold**`, `*italic*`, `~~strike~~`), keeping run-edge
    /// whitespace outside the markers so the Markdown stays valid.
    fn take_text(&mut self) -> String {
        let mut out = String::new();
        // The last thing written is a field's edge space (#1615), which the
        // text's own space after it replaces — one space, not two.
        let mut edge_space = false;
        for run in self.runs.drain(..) {
            if run.baked && run.text == " " {
                if !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                    edge_space = true;
                }
                continue;
            }
            if std::mem::take(&mut edge_space) && run.text.starts_with(char::is_whitespace) {
                out.pop();
            }
            if run.math {
                // The DOCX backend's inline-equation spacing (docling joins
                // the paragraph's text and formula parts with a space, so a
                // word run's own trailing space doubles up) — the same
                // equation as `.docx` reads `Synthetic equation:  $E=mc^{2}$`.
                out.push_str(&format!(" ${}$ ", run.text));
                continue;
            }
            let trimmed = run.text.trim();
            if trimmed.is_empty() {
                out.push_str(&run.text);
                continue;
            }
            let lead = &run.text[..run.text.len() - run.text.trim_start().len()];
            let trail = &run.text[run.text.trim_end().len()..];
            // The run's own `*` / `[` … before a marker goes around it. A
            // nested field's result is baked already (`baked`).
            let mut s = if run.baked {
                trimmed.to_string()
            } else {
                crate::backend::markdown::literal(trimmed)
            };
            if run.bold && !self.plain {
                s = format!("**{s}**");
            }
            if run.italic && !self.plain {
                s = format!("*{s}*");
            }
            if run.strike && !self.plain {
                s = format!("~~{s}~~");
            }
            out.push_str(lead);
            out.push_str(&s);
            out.push_str(trail);
        }
        out.trim().to_string()
    }

    fn end_cell(&mut self) {
        let text = self.take_text();
        self.cells.push(text);
        self.list_marker = None;
    }

    fn end_row(&mut self) {
        if self.cells.is_empty() {
            return;
        }
        let cells = std::mem::take(&mut self.cells);
        self.rows.push((cells, self.cell_defs.clone()));
    }

    fn flush_table(&mut self, doc: &mut DoclingDocument) {
        let before = doc.nodes().len();
        self.write_table(doc);
        self.attach_comments(doc, before, true);
    }

    fn write_table(&mut self, doc: &mut DoclingDocument) {
        self.end_row();
        if self.rows.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.rows);
        // Column grid = the union of every row's cell boundaries; a cell
        // whose span covers several grid columns replicates its text into
        // each (docling's merged-cell convention). Rows whose defs don't
        // line up with their cells (malformed writer) stay as-is.
        let mut bounds: Vec<i64> = raw
            .iter()
            .flat_map(|(_, defs)| defs.iter().map(|d| d.right))
            .collect();
        bounds.sort_unstable();
        bounds.dedup();
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(raw.len());
        let mut vconts: Vec<Vec<bool>> = Vec::with_capacity(raw.len());
        for (cells, defs) in &raw {
            if defs.len() != cells.len() || bounds.is_empty() {
                rows.push(cells.clone());
                vconts.push(vec![false; cells.len()]);
                continue;
            }
            let mut expanded = Vec::with_capacity(bounds.len());
            let mut vc = Vec::with_capacity(bounds.len());
            let mut prev = i64::MIN;
            for (cell, def) in cells.iter().zip(defs) {
                let span = bounds
                    .iter()
                    .filter(|&&b| b > prev && b <= def.right)
                    .count()
                    .max(1);
                for _ in 0..span {
                    expanded.push(cell.clone());
                    vc.push(def.vcont);
                }
                prev = def.right;
            }
            rows.push(expanded);
            vconts.push(vc);
        }
        // Word-style vertical merges (\clvmrg): an empty continuation cell
        // takes the text of the cell above it.
        for r in 1..rows.len() {
            for c in 0..rows[r].len() {
                if vconts[r].get(c).copied().unwrap_or(false) && rows[r][c].is_empty() {
                    if let Some(above) = rows.get(r - 1).and_then(|row| row.get(c)) {
                        rows[r][c] = above.clone();
                    }
                }
            }
        }
        // Word-style horizontal continuations (\clmrg) replicate leftward.
        for ((_, defs), row) in raw.iter().zip(rows.iter_mut()) {
            if defs.len() != row.len() {
                continue;
            }
            for c in 1..row.len() {
                if defs[c].hcont && row[c].is_empty() {
                    row[c] = row[c - 1].clone();
                }
            }
        }
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        for row in &mut rows {
            row.resize(width, String::new());
        }
        doc.push(Node::Table(Table {
            exact_cell_boxes: None,
            cell_anchors: Vec::new(),
            footnotes: Vec::new(),
            footnotes_as_runs: false,
            rows,
            location: None,
            structure: None,
            cell_blocks: None,
            cells: None,
            caption: None,
            caption_parent: Default::default(),
            caption_location: None,
            document_index: false,
        }));
        self.prev_was_list = false;
    }

    fn flush_paragraph(&mut self, doc: &mut DoclingDocument) {
        // The table this paragraph ends takes its own comments first.
        if !self.state.in_table {
            self.flush_table(doc);
        }
        let before = doc.nodes().len();
        self.write_paragraph(doc);
        self.attach_comments(doc, before, false);
    }

    fn write_paragraph(&mut self, doc: &mut DoclingDocument) {
        if self.state.in_table {
            // \par inside a cell is a soft break within that cell's text.
            self.push_char('\n');
            return;
        }
        // Leaving the table region: emit the assembled table first.
        self.flush_table(doc);

        // A paragraph of equations alone: standalone `$$…$$` formulas, as the
        // DOCX backend renders an OMML-only paragraph.
        if self.runs.iter().any(|r| r.math)
            && self.runs.iter().all(|r| r.math || r.text.trim().is_empty())
        {
            self.list_marker = None;
            for run in self.runs.drain(..).filter(|r| r.math) {
                doc.push(Node::Formula {
                    orig: run.text.clone(),
                    latex: run.text,
                    location: None,
                });
            }
            self.prev_was_list = false;
            return;
        }
        let marker = self.list_marker.take();
        let text = self.take_text();
        if text.is_empty() {
            // An empty paragraph (spacing) must not split a list in two —
            // dropping it silently keeps `first_in_list` accurate.
            return;
        }
        // docling's DOCX convention: Title renders as `#`, Heading N as
        // `#`×(N+1) — outline level 0 *is* Heading 1, so it maps to 2.
        let heading = self
            .state
            .outline
            .map(|o| o + 2)
            .or_else(|| {
                let style = self.state.style?;
                self.heading_styles
                    .iter()
                    .find(|(s, _)| *s == style)
                    .map(|(_, level)| *level)
            })
            .map(|level| level.clamp(1, 6));
        if let Some(level) = heading {
            doc.push(Node::Heading { level, text });
            self.prev_was_list = false;
            return;
        }
        if let Some((ordered, number, marker, prefix)) = marker {
            let level = self.state.ilvl;
            // A new list starts after non-list content, or at a list-identity
            // change: another `\ls` override, or — for `\listtext`-only files
            // — a marker-kind flip between two top-level items. An empty
            // spacing paragraph in between breaks nothing (it is dropped above).
            let key = (self.state.ls, ordered, level);
            let first_in_list = !self.prev_was_list
                || match (self.prev_list_key, key) {
                    (Some((Some(prev_ls), _, _)), (Some(ls), _, _)) => prev_ls != ls,
                    (Some((_, prev_ordered, prev_level)), (_, ordered, level)) => {
                        level == 0 && prev_level == 0 && prev_ordered != ordered
                    }
                    (None, _) => true,
                };
            self.prev_list_key = Some(key);
            // Only a list opening after other content takes a new base: a
            // `\ls` change right after another list's item continues the
            // nesting there, as docling's does.
            if !self.prev_was_list {
                self.list_base = level;
            }
            let level = level.saturating_sub(self.list_base);
            let text = match &prefix {
                Some(p) => format!("{p} {text}"),
                None => text,
            };
            if ordered {
                doc.push(Node::ListItem {
                    ordered,
                    number,
                    first_in_list,
                    text,
                    level,
                    marker: Some(marker),
                    location: None,
                    split: None,
                    anchors: Vec::new(),
                    dclx: None,
                    href: None,
                    layer: None,
                });
            } else {
                doc.push(Node::ListItem {
                    ordered: false,
                    number: 0,
                    first_in_list,
                    text,
                    level,
                    marker: None,
                    location: None,
                    split: None,
                    anchors: Vec::new(),
                    dclx: None,
                    href: None,
                    layer: None,
                });
            }
            self.prev_was_list = true;
            return;
        }
        doc.push(Node::Paragraph { text });
        self.prev_was_list = false;
    }
}

/// End of the data of a `\binN` whose data starts at `start`: N bytes
/// later, or the end of the input when fewer are left.
fn binary_end(input_len: usize, start: usize, len: Option<i64>) -> usize {
    let len = usize::try_from(len.unwrap_or(0)).unwrap_or(0);
    start
        .saturating_add(len)
        .min(input_len)
        .max(start.min(input_len))
}

/// When `bytes[i..]` is a `\binN` control word, the position after its
/// data: the control word, its one delimiting space and the N raw bytes,
/// which a scanner of braces must step over (#1605) — a picture's bytes are
/// any bytes.
fn skip_bin(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = bytes.get(i..)?;
    let after = rest.strip_prefix(b"\\bin")?;
    if after.first().is_some_and(u8::is_ascii_alphabetic) {
        return None; // `\binfsxn` and the like
    }
    let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
    let mut start = i + 4 + digits;
    let len = std::str::from_utf8(&after[..digits])
        .ok()
        .and_then(|d| d.parse::<i64>().ok());
    if bytes.get(start) == Some(&b' ') {
        start += 1;
    }
    Some(binary_end(bytes.len(), start, len))
}

/// Position of the `}` closing the group whose content starts at `start`
/// (or the end of input), stepping over escaped braces and `\binN` data.
fn group_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if let Some(end) = skip_bin(bytes, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'\\' => i += 1,
            b'{' => depth += 1,
            b'}' if depth == 0 => return i,
            b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// OMML elements whose text content is math text (a bare string becomes an
/// `<m:r>` run); in every other element text is the property's value.
const MATH_CONTAINERS: &[&str] = &[
    "oMathPara",
    "oMath",
    "e",
    "num",
    "den",
    "sub",
    "sup",
    "deg",
    "fName",
    "lim",
];

/// Rebuild the OMML an RTF math group spells. RTF's math destinations are
/// OMML transliterated (RTF 1.9.1, "Math"): every element `m:X` is a group
/// `{\mX …}` (often starred, `{\*\moMath …}`), a run's text sits directly in
/// its `{\mr …}` group, a property's value is either the group's text
/// (`{\mbegChr (}`, `{\mchr \u8721?}`) or a control-word parameter
/// (`\msty2`), and character-formatting groups (`{\rtlch\f34 …}`) are
/// interleaved freely — transparent here. Element nesting is capped at the
/// XML depth limit (deeper elements are flattened into their parent).
fn rtf_math_to_omml(raw: &[u8], codepage: u32) -> String {
    /// One open RTF group: the element it opened (if its head was `\mX`),
    /// where that element's start tag ends in `out` (for a late `m:val`),
    /// the property text it gathered, and the `\uc` in force.
    struct Frame {
        elem: Option<String>,
        tag_end: usize,
        val: String,
        uc: usize,
    }
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }
    let limit = crate::backend::xml_depth::max_depth().saturating_sub(2);
    let mut out = String::from(
        r#"<m:root xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">"#,
    );
    let mut frames: Vec<Frame> = vec![Frame {
        elem: None,
        tag_end: 0,
        val: String::new(),
        uc: 1,
    }];
    let mut open_elems = 0usize;
    // The innermost open element's name.
    let current =
        |frames: &[Frame]| -> Option<String> { frames.iter().rev().find_map(|f| f.elem.clone()) };
    let push_text =
        |frames: &mut Vec<Frame>, out: &mut String, text: &str| match current(frames).as_deref() {
            Some("r") => out.push_str(&format!("<m:t>{}</m:t>", esc(text))),
            Some(e) if MATH_CONTAINERS.contains(&e) => {
                if !text.trim().is_empty() {
                    out.push_str(&format!("<m:r><m:t>{}</m:t></m:r>", esc(text)));
                }
            }
            Some(_) => {
                if let Some(f) = frames.iter_mut().rev().find(|f| f.elem.is_some()) {
                    f.val.push_str(text);
                }
            }
            None => {}
        };
    let mut i = 0;
    let mut text = String::new();
    let mut high_surrogate = None;
    let mut group_head = false;
    while i < raw.len() {
        let b = raw[i];
        if !matches!(b, b'{' | b'}' | b'\\' | b'\r' | b'\n') {
            text.push(decode_byte(b, codepage));
            i += 1;
            continue;
        }
        // A `\'xx` byte continues the text it sits in; anything else ends it.
        let hex_byte = b == b'\\' && raw.get(i + 1) == Some(&b'\'');
        if !text.is_empty() && !hex_byte {
            push_text(&mut frames, &mut out, &std::mem::take(&mut text));
        }
        match b {
            b'{' => {
                let uc = frames.last().map_or(1, |f| f.uc);
                frames.push(Frame {
                    elem: None,
                    tag_end: 0,
                    val: String::new(),
                    uc,
                });
                group_head = true;
                i += 1;
                continue;
            }
            b'}' => {
                if frames.len() > 1 {
                    let f = frames.pop().expect("non-root frame");
                    if let Some(name) = f.elem {
                        let val = f.val.trim();
                        if !val.is_empty() {
                            out.insert_str(f.tag_end - 1, &format!(r#" m:val="{}""#, esc(val)));
                        }
                        out.push_str(&format!("</m:{name}>"));
                        open_elems -= 1;
                    }
                }
                group_head = false;
                i += 1;
                continue;
            }
            b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            _ => {}
        }
        // A control word or symbol.
        i += 1;
        let Some(&c) = raw.get(i) else { break };
        if !c.is_ascii_alphabetic() {
            i += 1;
            match c {
                b'\'' => {
                    let hex =
                        std::str::from_utf8(raw.get(i..i + 2).unwrap_or_default()).unwrap_or("");
                    if let Ok(v) = u8::from_str_radix(hex, 16) {
                        text.push(decode_byte(v, codepage));
                    }
                    i += 2;
                }
                b'\\' | b'{' | b'}' => text.push(c as char),
                b'~' => text.push('\u{00A0}'),
                // `\*` keeps the group-head position for the word after it.
                b'*' => continue,
                _ => {}
            }
            group_head = false;
            continue;
        }
        let start = i;
        while raw.get(i).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
        }
        let word = std::str::from_utf8(&raw[start..i]).unwrap_or("");
        let num_start = i;
        if raw.get(i) == Some(&b'-') {
            i += 1;
        }
        while raw.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let param: Option<i64> = std::str::from_utf8(&raw[num_start..i])
            .ok()
            .and_then(|p| p.parse().ok());
        if raw.get(i) == Some(&b' ') {
            i += 1;
        }
        let head = std::mem::replace(&mut group_head, false);
        match (word, param) {
            ("u", Some(v)) => {
                let v = if v < 0 { v + 65536 } else { v } as u32;
                if let Some(ch) = unicode_char(v, &mut high_surrogate) {
                    text.push(ch);
                }
                // Skip the `\uc` fallback characters (`\'xx` counts as one,
                // a raw line break as none, #1543).
                let mut left = frames.last().map_or(1, |f| f.uc);
                while left > 0 {
                    if matches!(raw.get(i), Some(b'\r' | b'\n')) {
                        i += 1;
                        continue;
                    }
                    left -= 1;
                    match raw.get(i) {
                        Some(b'\\') if raw.get(i + 1) == Some(&b'\'') => i += 4,
                        Some(b'{' | b'}' | b'\\') | None => break,
                        _ => i += 1,
                    }
                }
            }
            ("uc", p) => {
                if let Some(f) = frames.last_mut() {
                    f.uc = p.unwrap_or(1).max(0) as usize;
                }
            }
            (w, p) if w.len() > 1 && w.starts_with('m') => {
                let name = &w[1..];
                if head && open_elems < limit {
                    out.push_str(&format!("<m:{name}>"));
                    let f = frames.last_mut().expect("a frame per open group");
                    f.elem = Some(name.to_string());
                    f.tag_end = out.len();
                    if let Some(p) = p {
                        f.val = p.to_string();
                    }
                    open_elems += 1;
                } else if let Some(p) = p {
                    // `\msty2`-style: a property of the enclosing element.
                    out.push_str(&format!(r#"<m:{name} m:val="{p}"/>"#));
                }
            }
            _ => {} // character formatting and the like
        }
    }
    if !text.is_empty() {
        push_text(&mut frames, &mut out, &text);
    }
    // Close whatever an unterminated group left open.
    while let Some(f) = frames.pop() {
        if let Some(name) = f.elem {
            out.push_str(&format!("</m:{name}>"));
        }
    }
    out.push_str("</m:root>");
    out
}

/// Markdown heading level from a style name, matching the DOCX backend's
/// docling mapping: Title → `#` (1), Subtitle → `##`, "heading N" → N+1.
fn heading_level(style_name: &str) -> Option<u8> {
    let name = style_name.trim().to_ascii_lowercase();
    match name.as_str() {
        "title" => return Some(1),
        "subtitle" => return Some(2),
        _ => {}
    }
    let rest = name.strip_prefix("heading ")?;
    rest.parse::<u8>()
        .ok()
        .filter(|n| (1..=9).contains(n))
        .map(|n| n + 1)
}

/// The inner source of the first `{\<dest> …}` / `{\*\<dest> …}` group inside
/// a raw field group, brace-balanced.
fn extract_group<'a>(raw: &'a [u8], dest: &[u8]) -> Option<&'a [u8]> {
    let mut i = 0usize;
    let content_start = loop {
        let &b = raw.get(i)?;
        if b == b'\\' {
            let word_start = i + 1;
            // Step over escaped backslashes so `\\fldrslt` is not matched.
            if raw.get(word_start) == Some(&b'\\') {
                i += 2;
                continue;
            }
            let end_word = word_start + dest.len();
            if raw.get(word_start..end_word) == Some(dest)
                && !raw.get(end_word).is_some_and(u8::is_ascii_alphabetic)
            {
                break if raw.get(end_word) == Some(&b' ') {
                    end_word + 1
                } else {
                    end_word
                };
            }
        }
        i += 1;
    };
    let mut depth = 0usize;
    let mut pos = content_start;
    while let Some(&b) = raw.get(pos) {
        if let Some(end) = skip_bin(raw, pos) {
            pos = end;
            continue;
        }
        match b {
            b'\\' if matches!(raw.get(pos + 1), Some(b'{' | b'}' | b'\\')) => {
                pos += 2;
            }
            b'{' => {
                depth += 1;
                pos += 1;
            }
            b'}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    raw.get(content_start..pos)
}

/// The plain text of a part of a field: control words stripped, groups
/// flattened, a control symbol (`\\\\`, `\\{`, `\\'hh`) its character —
/// enough to read an instruction's argument and the spaces at the edges of
/// a result, not to render text.
fn group_text(inst: &[u8]) -> String {
    let mut text = String::new();
    let mut i = 0usize;
    while let Some(&b) = inst.get(i) {
        if let Some(end) = skip_bin(inst, i) {
            i = end;
            continue;
        }
        i += 1;
        match b {
            // A control symbol is its character (#1552): Word writes the
            // field's `\\` as `\\\\`, and reading the second backslash as
            // the start of a control word dropped the folder name after it
            // (`..\\Folder\\File.doc` → `...doc`).
            b'\\' if matches!(inst.get(i), Some(b'\\' | b'{' | b'}')) => {
                text.push(inst[i] as char);
                i += 1;
            }
            b'\\' if inst.get(i) == Some(&b'\'') => {
                let hex = inst
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok());
                if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    text.push(byte as char);
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'\\' => {
                while inst
                    .get(i)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'-')
                {
                    i += 1;
                }
                if inst.get(i) == Some(&b' ') {
                    i += 1;
                }
            }
            // Line breaks in the source are not text in RTF.
            b'{' | b'}' | b'\r' | b'\n' => {}
            _ => text.push(b as char),
        }
    }
    text
}

/// The URL of a `HYPERLINK "…"` field instruction, if that is what the field
/// is (`\l` local anchors and non-HYPERLINK instructions → `None`).
fn field_instruction_url(raw: &[u8]) -> Option<String> {
    let text = group_text(extract_group(raw, b"fldinst")?);
    let rest = text.trim().strip_prefix("HYPERLINK")?.trim();
    if rest.starts_with("\\l") {
        // A local anchor (`HYPERLINK \\l "bookmark"`), not a target.
        return None;
    }
    let url = if let Some(quoted) = rest.strip_prefix('"') {
        // A field argument is a string of its own: `\\` is one backslash
        // and `\\"` a quote (#1552).
        let mut url = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => url.extend(chars.next()),
                c => url.push(c),
            }
        }
        url
    } else {
        rest.split_whitespace().next()?.to_string()
    };
    if url.is_empty() || url.starts_with("\\l") {
        return None;
    }
    // A Windows path (`..\\Folder\\File.doc`) is written with slashes, as
    // a URL is: a backslash would reach the Markdown as `%5C`, which no
    // browser takes for a folder separator. docling (LibreOffice) writes
    // the same path with `/`, resolved against the source's folder.
    let has_scheme = url.split_once(':').is_some_and(|(s, _)| {
        s.len() > 1
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    });
    Some(if has_scheme {
        url
    } else {
        url.replace('\\', "/")
    })
}

/// A `PAGE` / `NUMPAGES` / `SECTIONPAGES` field (#1608), by the first word
/// of its instruction.
fn is_page_number_field(raw: &[u8]) -> bool {
    extract_group(raw, b"fldinst").is_some_and(|inst| {
        let text = group_text(inst);
        let word = text.split_whitespace().next().unwrap_or_default();
        ["PAGE", "NUMPAGES", "SECTIONPAGES"]
            .iter()
            .any(|w| word.eq_ignore_ascii_case(w))
    })
}

/// Type a `\listtext` marker: `1.` / `12)` → ordered with that number;
/// a multilevel number (`1.1.`) → bullet with the number kept as a text
/// prefix (the DOCX backend's docling convention); a letter or roman
/// numeral closed by `.` or `)` (`a)`, `B.`, `iv.`, `(c)`) → bullet with
/// the marker kept, as written, as a text prefix (#1612) — docling, which
/// reads RTF through LibreOffice, writes `- a) Apples`, and a sentence that
/// refers to "item b" needs it; anything else (`·`, `-`, `o`, Symbol-font
/// bullets) → plain bullet. The closing punctuation is what tells the
/// letter `o` of Word's Courier "o" bullet from an item `o)`, without the
/// `\levelnfc` of a list table a `\listtext`-only writer does not have.
fn classify_marker(marker: &str) -> ListMarker {
    let trimmed = marker.trim();
    let m = trimmed.trim_end_matches(['.', ')']);
    if let Ok(n) = m.parse::<u64>() {
        return (true, n, format!("{n}."), None);
    }
    if !m.is_empty() && m.split('.').all(|p| p.parse::<u64>().is_ok()) {
        // "1.1" / "2.3.4" (with or without the trailing dot).
        return (false, 0, String::new(), Some(format!("{m}.")));
    }
    if is_letter_marker(trimmed) {
        return (false, 0, String::new(), Some(trimmed.to_string()));
    }
    (false, 0, String::new(), None)
}

/// `a)`, `B.`, `iv.`, `(c)`, `XII)`: one or two letters, or a roman
/// numeral, closed by a `.` or a `)` (#1612).
fn is_letter_marker(marker: &str) -> bool {
    let core = match marker.strip_prefix('(') {
        Some(rest) => match rest.strip_suffix(')') {
            Some(core) => core,
            None => return false,
        },
        None => match marker.strip_suffix(['.', ')']) {
            Some(core) => core,
            None => return false,
        },
    };
    let roman = |c: char| "ivxlcdmIVXLCDM".contains(c);
    !core.is_empty()
        && core.chars().all(|c| c.is_ascii_alphabetic())
        && (core.len() <= 2 || (core.len() <= 8 && core.chars().all(roman)))
}

/// The character of one `\uN`: past U+FFFF — an emoji, a math italic — RTF
/// writes two of them, a surrogate pair, and the first is kept in `high`
/// until the second comes. A half without its other is nothing.
fn unicode_char(unit: u32, high: &mut Option<u32>) -> Option<char> {
    match (unit, high.take()) {
        (0xD800..=0xDBFF, _) => {
            *high = Some(unit);
            None
        }
        (0xDC00..=0xDFFF, Some(h)) => {
            char::from_u32(0x10000 + ((h - 0xD800) << 10) + (unit - 0xDC00))
        }
        _ => char::from_u32(unit),
    }
}

/// The Windows code page of a `\fcharset`. `None` for a charset that names
/// no script: ANSI (0) and default (1), under which many writers put text of
/// the document's own code page, and symbol (2).
pub(super) fn charset_code_page(charset: u32) -> Option<u32> {
    Some(match charset {
        77 => 10000,
        128 => 932,
        129 => 949,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        _ => return None,
    })
}

/// Text bytes in `codepage`; one that is unknown reads as Windows-1252.
fn decode_bytes(bytes: &[u8], codepage: u32) -> String {
    use super::dos_codepage::{decode, CP437, CP852};
    let encoding = match codepage {
        1250..=1252 => None,
        437 => return decode(bytes, &CP437),
        852 => return decode(bytes, &CP852),
        cp => super::msg::code_page_encoding(cp),
    };
    match encoding {
        Some(encoding) => encoding.decode_without_bom_handling(bytes).0.into_owned(),
        None => bytes.iter().map(|&b| decode_byte(b, codepage)).collect(),
    }
}

/// One byte → char through the document codepage. ASCII is universal; the
/// supported high-byte pages are Windows-1252 (default), -1250 and -1251.
pub(crate) fn decode_byte(b: u8, codepage: u32) -> char {
    if b < 0x80 {
        return b as char;
    }
    let table: &[u16; 128] = match codepage {
        1250 => &CP1250,
        1251 => &CP1251,
        _ => &CP1252,
    };
    char::from_u32(table[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}')
}

/// PNG IHDR / JPEG SOF dimensions, best-effort (`None` → 0×0 metadata).
pub(crate) fn image_size(mimetype: &str, data: &[u8]) -> Option<(u32, u32)> {
    match mimetype {
        "image/png" => {
            if data.len() < 24 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
                return None;
            }
            let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            Some((be(&data[16..20]), be(&data[20..24])))
        }
        "image/jpeg" => {
            // Walk the segment chain to the first SOFn frame header.
            let mut i = 2usize;
            while i + 9 < data.len() {
                if data[i] != 0xFF {
                    return None;
                }
                let marker = data[i + 1];
                let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
                if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                    let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                    let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
                    return Some((w, h));
                }
                i += 2 + len;
            }
            None
        }
        _ => None,
    }
}

/// Windows-1252, upper half (0x80–0xFF).
const CP1252: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178, 0x00A0, 0x00A1, 0x00A2, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00BF, 0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7,
    0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF, 0x00D0, 0x00D1, 0x00D2, 0x00D3,
    0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF,
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB,
    0x00EC, 0x00ED, 0x00EE, 0x00EF, 0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7,
    0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
];

/// Windows-1250 (Central European), upper half.
const CP1250: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0083, 0x201E, 0x2026, 0x2020, 0x2021, 0x0088, 0x2030, 0x0160, 0x2039,
    0x015A, 0x0164, 0x017D, 0x0179, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x0161, 0x203A, 0x015B, 0x0165, 0x017E, 0x017A, 0x00A0, 0x02C7, 0x02D8, 0x0141,
    0x00A4, 0x0104, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x015E, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x017B,
    0x00B0, 0x00B1, 0x02DB, 0x0142, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x0105, 0x015F, 0x00BB,
    0x013D, 0x02DD, 0x013E, 0x017C, 0x0154, 0x00C1, 0x00C2, 0x0102, 0x00C4, 0x0139, 0x0106, 0x00C7,
    0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E, 0x0110, 0x0143, 0x0147, 0x00D3,
    0x00D4, 0x0150, 0x00D6, 0x00D7, 0x0158, 0x016E, 0x00DA, 0x0170, 0x00DC, 0x00DD, 0x0162, 0x00DF,
    0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7, 0x010D, 0x00E9, 0x0119, 0x00EB,
    0x011B, 0x00ED, 0x00EE, 0x010F, 0x0111, 0x0144, 0x0148, 0x00F3, 0x00F4, 0x0151, 0x00F6, 0x00F7,
    0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];

/// Windows-1251 (Cyrillic), upper half.
const CP1251: [u16; 128] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039,
    0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408,
    0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB,
    0x0458, 0x0405, 0x0455, 0x0457, 0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F, 0x0420, 0x0421, 0x0422, 0x0423,
    0x0424, 0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043A, 0x043B,
    0x043C, 0x043D, 0x043E, 0x043F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn convert(rtf: &str) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t.rtf", InputFormat::Rtf, rtf.as_bytes().to_vec());
        RtfBackend.convert(&src).unwrap()
    }

    #[test]
    fn paragraphs_and_inline_formatting() {
        let doc = convert(r"{\rtf1\ansi Plain {\b bold} and \i slanted\i0  text.\par}");
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "Plain **bold** and *slanted* text.".into()
            }]
        );
    }

    #[test]
    fn headings_from_stylesheet_and_outline() {
        let doc = convert(
            r"{\rtf1\ansi{\stylesheet{\s0 Normal;}{\s1\b heading 1;}}\pard\s1\b Title\b0\par \pard\outlinelevel1 Sub\par \pard Body\par}",
        );
        // docling's mapping: "heading 1" renders as ## (level 2), outline
        // level 1 (= Heading 2) as ### (level 3).
        assert_eq!(
            doc.nodes(),
            vec![
                Node::Heading {
                    level: 2,
                    text: "**Title**".into()
                },
                Node::Heading {
                    level: 3,
                    text: "Sub".into()
                },
                Node::Paragraph {
                    text: "Body".into()
                },
            ]
        );
    }

    #[test]
    fn table_rows_and_cells() {
        let doc = convert(
            r"{\rtf1\ansi\trowd\intbl a\cell b\cell\row \trowd\intbl 1\cell 2\cell\row \pard After\par}",
        );
        let Node::Table(t) = &doc.nodes()[0] else {
            panic!("expected a table, got {:?}", doc.nodes())
        };
        assert_eq!(t.rows, vec![vec!["a", "b"], vec!["1", "2"]]);
        assert_eq!(
            doc.nodes()[1],
            Node::Paragraph {
                text: "After".into()
            }
        );
    }

    #[test]
    fn lists_from_listtext_markers() {
        let doc = convert(
            r"{\rtf1\ansi\pard{\listtext \'b7\tab}First\par\pard{\listtext \'b7\tab}Second\par\pard{\listtext 1.\tab}Num\par}",
        );
        assert!(matches!(
            &doc.nodes()[0],
            Node::ListItem { ordered: false, first_in_list: true, text, .. } if text == "First"
        ));
        assert!(matches!(
            &doc.nodes()[1],
            Node::ListItem { ordered: false, first_in_list: false, text, .. } if text == "Second"
        ));
        // #385: without `\ls`, a marker-kind flip between top-level items is
        // the list boundary — a numbered item after bullets opens a new list.
        assert!(matches!(
            &doc.nodes()[2],
            Node::ListItem { ordered: true, number: 1, first_in_list: true, text, .. } if text == "Num"
        ));
    }

    /// #1612: a list numbered with letters or roman numerals keeps its
    /// markers as written, as docling's `- a) Apples`; a bullet sign that
    /// is a letter (Word's Courier `o`) is still a bullet.
    #[test]
    fn letter_and_roman_markers_are_kept() {
        let md = |rtf: &str| convert(rtf).export_to_markdown();
        assert_eq!(
            md(concat!(
                r"{\rtf1\ansi\pard{\listtext a)\tab}Apples\par{\listtext b)\tab}Pears\par",
                r"{\listtext c)\tab}Plums\par\pard See item b above.\par}"
            )),
            "- a) Apples\n- b) Pears\n- c) Plums\n\nSee item b above.\n"
        );
        assert_eq!(
            md(concat!(
                r"{\rtf1\ansi\pard{\listtext I.\tab}One\par{\listtext II.\tab}Two\par",
                r"{\listtext III.\tab}Three\par}"
            )),
            "- I. One\n- II. Two\n- III. Three\n"
        );
        assert_eq!(
            md(r"{\rtf1\ansi\pard{\listtext 1.\tab}One\par{\listtext 2.\tab}Two\par}"),
            "1. One\n2. Two\n"
        );
        assert_eq!(
            md(r"{\rtf1\ansi\pard{\listtext\f2 o\tab}One\par{\listtext (iv)\tab}Two\par}"),
            "- One\n- (iv) Two\n"
        );
        for (marker, kept) in [
            ("a)", true),
            ("B.", true),
            ("(c)", true),
            ("xviii.", true),
            ("o", false),
            ("-", false),
            ("abc.", false),
            ("(a", false),
        ] {
            assert_eq!(super::is_letter_marker(marker), kept, "{marker}");
        }
    }

    /// #1608: page headers and footers are kept on the furniture layer,
    /// after the body and ahead of the notes, each text once per kind.
    #[test]
    fn headers_and_footers_are_furniture() {
        let doc = convert(concat!(
            r"{\rtf1\ansi{\header\pard Report of the north office\par}",
            r"{\footer\pard Internal use only{\footnote gone}\par",
            r"\pard{\field{\*\fldinst { PAGE }}{\fldrslt 2}}\par}",
            r"{\headerf\pard Report of the north office\par}",
            r"\pard Body text{\footnote Note.}.\par\sect",
            r"{\header\pard Report of the north office\par}\pard More.\par}"
        ));
        assert_eq!(doc.export_to_markdown(), "Body text.\n\nMore.\n");
        let all = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::ALL,
            ..Default::default()
        };
        assert_eq!(
            doc.export_to_markdown_with_options(&all).0,
            "Body text.\n\nMore.\n\nReport of the north office\n\nInternal use only\n\nNote.\n"
        );
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let names: Vec<&str> = json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g["content_layer"] == "furniture")
            .filter_map(|g| g["name"].as_str())
            .collect();
        assert_eq!(names, ["page header", "page footer"]);
    }

    /// A list that opens at `\ilvl1` is a top-level list (docling's Word
    /// rule nests relative to the level a list opens at), not an orphan
    /// sub-list the Markdown would hang on an empty item (#1288,
    /// docling-core#883); a deeper item still nests under it.
    #[test]
    fn a_list_opening_below_level_zero_is_top_level() {
        let doc = convert(concat!(
            r"{\rtf1\ansi",
            r"\pard Lead\par",
            r"\pard\ls1\ilvl1{\listtext \'b7\tab}One\par",
            r"\pard\ls1\ilvl1{\listtext \'b7\tab}Two\par",
            r"\pard\ls1\ilvl2{\listtext \'b7\tab}Deep\par}",
        ));
        assert_eq!(
            doc.export_to_markdown(),
            "Lead\n\n- One\n- Two\n    - Deep\n"
        );
    }

    /// #385: `\lsN` is Word's list identity (DOCX's `numId`). Items of one
    /// override are one list whatever their marker kinds — a nested bullet
    /// under a numbered item, a numbered item after them — and a different
    /// override starts a new one; an empty spacing paragraph breaks nothing.
    #[test]
    fn ls_overrides_identify_lists() {
        let doc = convert(concat!(
            r"{\rtf1\ansi",
            r"\pard\ls1\ilvl0{\listtext 1.\tab}One\par",
            r"\pard\ls1\ilvl1{\listtext \'b7\tab}Sub\par",
            r"\pard\ls1\ilvl0{\listtext 2.\tab}Two\par",
            r"\pard\par",
            r"\pard\ls1\ilvl0{\listtext 3.\tab}Three\par",
            r"\pard\ls2\ilvl0{\listtext 1.\tab}Other\par}",
        ));
        let flags: Vec<(&str, bool)> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::ListItem {
                    text,
                    first_in_list,
                    ..
                } => Some((text.as_str(), *first_in_list)),
                _ => None,
            })
            .collect();
        assert_eq!(
            flags,
            vec![
                ("One", true),
                ("Sub", false),
                ("Two", false),
                ("Three", false),
                ("Other", true),
            ]
        );
    }

    #[test]
    fn unicode_escapes_and_codepages() {
        // \uN with a \'3f fallback that must be skipped; cp1252 \'e9 = é.
        let doc = convert(
            r"{\rtf1\ansi\ansicpg1252 caf\'e9 \u1055\'3f\u1088\'3f\u1080\'3f\u1074\'3f\u1077\'3f\u1090\'3f\par}",
        );
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "café Привет".into()
            }]
        );
    }

    fn paragraphs(rtf: &str) -> Vec<String> {
        let doc = convert(rtf);
        let texts = doc.nodes().iter().map(|n| match n {
            Node::Paragraph { text } => text.clone(),
            other => format!("{other:?}"),
        });
        texts.collect()
    }

    /// #1511: `\*` marks a destination as the first token of its group only.
    #[test]
    fn a_star_inside_a_group_skips_nothing() {
        assert_eq!(
            paragraphs(
                "{\\rtf1\\ansi{\\*\\generator X;}{\n\\*\\unknown gone}{\\i0\\b0\\*\\cs7\\cf0 The quick fox} kept\\par}"
            ),
            ["The quick fox kept"]
        );
    }

    /// #1519: a backslash at the end of a line ends the paragraph, whatever
    /// the line break; in a skipped destination it ends none.
    #[test]
    fn a_backslash_at_the_end_of_a_line_is_a_paragraph_mark() {
        assert_eq!(
            paragraphs("{\\rtf1\\ansi one\\\ntwo\\\r\nthree\\\rfo{\\ftnsep a\\\nb\\par}ur\\par}"),
            ["one", "two", "three", "four"]
        );
        let doc = convert(
            "{\\rtf1\\ansi\\pard\\ls1\\ilvl0{\\listtext\t\\'95\t}a\\\n{\\listtext\t\\'95\t}b\\\n}",
        );
        let items: Vec<&str> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::ListItem { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(items, ["a", "b"]);
    }

    /// #1517: a byte is in the code page of its font, else the document's;
    /// two bytes of a double-byte page are one character, the second one
    /// raw, escaped or hexadecimal.
    #[test]
    fn bytes_follow_the_charset_of_their_font() {
        let fonts = "\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0 Arial;}{\\f1\\fcharset204 Arial Cyr;}\
                     {\\f2\\fnil\\fcharset128 MS Mincho{\\*\\falt \\'82\\'6c};}{\\f3\\fcharset0\\cpg1250 X;}}";
        let read = |body: &str| paragraphs(&format!("{{\\rtf1{fonts}{body}\\par}}")).join("|");
        assert_eq!(
            read("\\f1 \\'cf\\'f0\\'e8\\'ec\\'e5\\'f0 {\\f0 \\'e9}\\'e9\\plain \\'e9"),
            "Пример éйé"
        );
        assert_eq!(read("\\f2 a\\'93\\'fa\n\\'96\\'7b b"), "a日本 b");
        assert_eq!(read("\\f2\\b \\'83\\\\\\'83A\\b0 \\'94\\}x"), "**ソア**媒x");
        assert_eq!(read("\\f3 \\'e8"), "č");
        // The font of a link's text, and the one around the field.
        let link = "{\\field{\\*\\fldinst HYPERLINK \"http://x\"}{\\fldrslt \\'cf{\\f3 \\'e8}}}";
        assert_eq!(read(&format!("\\f1 {link}")), "[Пč](http://x)");

        for (header, body, text) in [
            ("\\ansicpg932", "\\'93\\'fa\\'96\\'7b", "日本"),
            ("\\ansicpg936", "\\'c4\\'e3", "你"),
            ("\\ansicpg1253", "\\'e1", "α"),
            ("\\ansicpg437", "\\'82", "é"),
            ("\\ansicpg65001", "\\'c3\\'a9", "é"),
            // Unknown, and the default font's charset without `\deff`.
            ("\\ansicpg99999", "\\'e9", "é"),
            (
                "{\\fonttbl\\f0\\fcharset238 A;\\f1\\fcharset0 B;}",
                "\\'e8",
                "č",
            ),
            // A font without a script takes the document's page.
            ("\\ansicpg1251{\\fonttbl{\\f0\\fcharset0 A;}}", "\\'cf", "П"),
        ] {
            let rtf = format!("{{\\rtf1\\ansi{header}\\pard {body}\\par}}");
            assert_eq!(paragraphs(&rtf), [text], "{header}");
        }
    }

    /// A HYPERLINK target written with Word's escaped backslashes keeps its
    /// folders (#1552), as slashes; a URL and a local anchor are untouched.
    #[test]
    fn hyperlink_target_keeps_backslashed_folders() {
        let field = |inst: &str| {
            let rtf = format!(
                "{{\\rtf1\\ansi\\ansicpg1252\\deff0{{\\fonttbl{{\\f0 Arial;}}}}\n\\pard\\f0 See {{\\field{{\\*\\fldinst {inst}}}{{\\fldrslt Link text}}}}.\\par}}"
            );
            paragraphs(&rtf)
        };
        assert_eq!(
            field(r#"HYPERLINK "..\\\\Folder\\\\File.doc""#),
            ["See [Link text](../Folder/File.doc)."]
        );
        assert_eq!(
            field(r#"HYPERLINK "../Folder/File.doc""#),
            ["See [Link text](../Folder/File.doc)."]
        );
        // Tika's testRTFHyperlinkAndStyles.rtf.
        assert_eq!(
            field(r#"HYPERLINK "..\\\\..\\\\SAUCES\\\\Dips\\\\Dip, Caesar.doc""#),
            ["See [Link text](../../SAUCES/Dips/Dip,%20Caesar.doc)."]
        );
        assert_eq!(
            field(r#"HYPERLINK "https://example.org/a?b=1" \\o "tip""#),
            ["See [Link text](https://example.org/a?b=1)."]
        );
        assert_eq!(field(r#"HYPERLINK \\l "_Toc1""#), ["See Link text."]);
    }

    /// A field whose result is a space is that space (#1615), and the
    /// spaces at the edges of a result stay outside the link, once.
    #[test]
    fn space_only_field_result_keeps_the_words_apart() {
        let link = |word: &str| {
            format!("{{\\field{{\\*\\fldinst HYPERLINK \"https://example.org/x\"}}{{\\fldrslt {word}}}}}")
        };
        let rtf = format!(
            "{{\\rtf1\\ansi\\pard Read {}{}{} first.\\par}}",
            link("the"),
            link(" "),
            link("manual")
        );
        assert_eq!(
            paragraphs(&rtf),
            ["Read [the](https://example.org/x) [manual](https://example.org/x) first."]
        );
        // Edge spaces: outside the link, never doubled by the text's own.
        let rtf = format!("{{\\rtf1\\ansi\\pard Read{} first.\\par}}", link("  the  "));
        assert_eq!(
            paragraphs(&rtf),
            ["Read [the](https://example.org/x) first."]
        );
        // A plain field (no link) whose result is a space.
        let rtf = "{\\rtf1\\ansi\\pard a{\\field{\\*\\fldinst SYMBOL 32}{\\fldrslt  }}b\\par}";
        assert_eq!(paragraphs(rtf), ["a b"]);
    }

    /// #1554: a `{\*\annotation}` is a notes-layer comment after the body,
    /// headed by its reviewer and date, which the paragraph (or the table)
    /// holding its mark points at; it is no text of the body.
    #[test]
    fn annotations_are_comments_of_their_paragraph() {
        let doc = convert(
            "{\\rtf1\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0 Arial;}}\n\\pard\\f0 Body text{\\*\\atnid R}{\\*\\atnauthor Reviewer}\\chatn{\\*\\annotation\\pard\\plain Text of the comment.}.\\par\n\\pard Plain.\\par\n\\trowd\\cellx1000\\pard\\intbl Cell{\\*\\atnid JE}{\\*\\atnauthor Jane}\\chatn{\\*\\annotation{\\*\\atnref 1}{\\*\\atndate 132194672}\\pard\\plain In a cell.}\\cell\\row\n\\pard After{\\*\\atnid }{\\*\\atnauthor }\\chatn{\\*\\annotation\\pard Anonymous.}\\par}",
        );
        let nodes = doc.nodes();
        assert!(
            matches!(&nodes[0], Node::Commented { comments, inner }
                if comments == &[0] && matches!(&**inner, Node::Paragraph { text } if text == "Body text.")),
            "{nodes:?}"
        );
        assert!(matches!(&nodes[1], Node::Paragraph { text } if text == "Plain."));
        assert!(
            matches!(&nodes[2], Node::Commented { comments, inner }
                if comments == &[1] && matches!(&**inner, Node::Table(_))),
            "{nodes:?}"
        );
        assert!(
            matches!(&nodes[3], Node::Commented { comments, inner }
                if comments == &[2] && matches!(&**inner, Node::Paragraph { text } if text == "After")),
            "{nodes:?}"
        );
        let sections: Vec<(&str, &str)> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::CommentSection { name, text, .. } => Some((name.as_str(), text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sections,
            [
                ("comment-0", "[author: Reviewer (R)]: Text of the comment."),
                (
                    "comment-1",
                    "[author: Jane (JE), time: 2026-01-04T05:48:00.000]: In a cell."
                ),
                ("comment-2", "Anonymous."),
            ]
        );
        // On the notes layer: the Markdown is the body alone.
        let md = doc.export_to_markdown();
        assert!(!md.contains("Text of the"), "{md}");
    }

    /// A character past U+FFFF is two `\u`, signed or not; half of one is
    /// nothing.
    #[test]
    fn surrogate_pairs_are_one_character() {
        assert_eq!(
            paragraphs(
                "{\\rtf1\\ansi a \\u55357\\'3f\\u56832\\'3f b {\\uc0\\u-10179 \\u-8704 } \\u-10179?c\\u-8704?d\\par}"
            ),
            ["a 😀 b 😀 cd"]
        );
        let math = convert("{\\rtf1\\ansi{\\mmath{\\*\\moMath{\\mr\\u-10187?\\u-9115?}}}\\par}");
        assert!(
            matches!(&math.nodes()[0], Node::Formula { latex, .. } if !latex.trim().is_empty()),
            "{:?}",
            math.nodes()
        );
    }

    /// #1521: a footnote's or endnote's text is kept on the furniture layer,
    /// after the body; the paragraph around it is not disturbed.
    #[test]
    fn footnotes_are_kept_after_the_body() {
        let doc = convert(
            "{\\rtf1\\ansi{\\fonttbl{\\f0 A;}{\\f1\\fcharset204 B;}}\\pard Body{\\super\\chftn{\\footnote\\pard\\plain \
             {\\super\\chftn} The {\\b note}.\\par Second \\f1\\'cf.}}, on\
             {\\field{\\fldinst X}{\\fldrslt e{\\footnote\\ftnalt End \\{1\\}.}}}{\\ftnsep h{\\footnote no}}.\\par Next\\par}",
        );
        let note = |text: &str| Node::FurnitureText {
            label: "footnote".into(),
            text: text.into(),
        };
        let para = |text: &str| Node::Paragraph { text: text.into() };
        assert_eq!(
            doc.nodes(),
            [
                para("Body, one."),
                para("Next"),
                note("The note. Second П."),
                note("End {1}."),
            ]
        );
        assert_eq!(doc.export_to_markdown(), "Body, one.\n\nNext\n");
        let all = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::ALL,
            ..Default::default()
        };
        assert_eq!(
            doc.export_to_markdown_with_options(&all).0,
            "Body, one.\n\nNext\n\nThe note. Second П.\n\nEnd {1}.\n"
        );
    }

    #[test]
    fn skips_furniture_destinations() {
        let doc = convert(
            r"{\rtf1\ansi{\fonttbl{\f0 Arial;}}{\colortbl;\red0\green0\blue0;}{\info{\title secret}}{\*\generator Word}Visible\par}",
        );
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "Visible".into()
            }]
        );
    }

    #[test]
    fn field_keeps_result_drops_instruction() {
        let doc = convert(
            r#"{\rtf1\ansi{\field{\*\fldinst HYPERLINK "http://x"}{\fldrslt docling.rs}} rules\par}"#,
        );
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "[docling.rs](http://x) rules".into()
            }]
        );
    }

    /// #1543: a raw line break between `\uN` and its `\uc` fallback is
    /// no fallback character — Word wraps lines anywhere — in text and in
    /// an equation's runs.
    #[test]
    fn line_break_is_no_unicode_fallback_character() {
        let doc = convert(
            "{\\rtf1\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0 Arial;}}\n\\pard\\f0 \\uc2 Before \\u12293\n\\'81\\'58 after\\par\n\\uc1 One\\u8212\r\n- two\\par}",
        );
        assert_eq!(
            doc.nodes(),
            vec![
                Node::Paragraph {
                    text: "Before \u{3005} after".into()
                },
                Node::Paragraph {
                    text: "One\u{2014} two".into()
                },
            ]
        );
        let omml = rtf_math_to_omml(b"{\\mr \\uc2\\u12293\n\\'81\\'58x}", 1252);
        assert!(omml.contains("\u{3005}x"), "{omml}");
        assert!(!omml.contains('X'), "{omml}");
    }

    #[test]
    fn decodes_embedded_png_picture() {
        // A 1×1 PNG, hex-encoded the way Word embeds it.
        let png_hex = "89504e470d0a1a0a0000000d494844520000000100000001080600000\
                       01f15c4890000000d49444154789c626001000000ffff03000006000\
                       557bfabd40000000049454e44ae426082";
        let rtf = format!(r"{{\rtf1\ansi{{\pict\pngblip\picw1\pich1 {png_hex}}}\par Text\par}}");
        let doc = convert(&rtf);
        let Node::Picture {
            image: Some(img), ..
        } = &doc.nodes()[0]
        else {
            panic!("expected a picture, got {:?}", doc.nodes())
        };
        assert_eq!(img.mimetype, "image/png");
        assert_eq!((img.width, img.height), (1, 1));
        assert_eq!(&img.data[..8], b"\x89PNG\r\n\x1a\n");
    }

    /// A 1×1 PNG, as bytes.
    fn one_pixel_png() -> Vec<u8> {
        let hex = "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4\
                   890000000d49444154789c626001000000ffff03000006000557bfabd4000000\
                   0049454e44ae426082";
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn picture_data(doc: &DoclingDocument) -> Vec<Vec<u8>> {
        doc.nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Picture {
                    image: Some(img), ..
                } => Some(img.data.clone()),
                _ => None,
            })
            .collect()
    }

    fn doc_paragraphs(doc: &DoclingDocument) -> Vec<String> {
        doc.nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// #1540: the property names of Word's `{\*\picprop …}` group (and the
    /// digits of a `{\*\blipuid …}`) are not picture data.
    #[test]
    fn picture_properties_are_not_picture_data() {
        let png = one_pixel_png();
        let hex: String = png.iter().map(|b| format!("{b:02x}")).collect();
        let rtf = format!(
            r"{{\rtf1\ansi{{\pict{{\*\picprop\shplid1025{{\sp{{\sn shapeType}}{{\sv 75}}}}{{\sp{{\sn fFlipH}}{{\sv 0}}}}}}\pngblip\picw1\pich1{{\*\blipuid 0123456789abcdef0123456789abcdef}}{hex}}}\par Text\par}}"
        );
        let doc = convert(&rtf);
        assert_eq!(picture_data(&doc), vec![png]);
        assert_eq!(doc_paragraphs(&doc), vec!["Text".to_string()]);
    }

    /// #1605: the N bytes after `\binN` are the picture, whatever braces,
    /// backslashes or control-word-like bytes they hold; the text after the
    /// picture is read.
    #[test]
    fn binary_picture_data_is_data() {
        let mut png = one_pixel_png();
        // Bytes the parser must not read: an opening brace, a closing one,
        // a `\par`, a `\bin` and a backslash (PNG readers ignore trailing
        // bytes after IEND; the test only compares bytes).
        png.extend_from_slice(b"{\\par}}\\bin9 {{\\");
        for (prefix, suffix) in [("", ""), (r"{\*\shppict", "}")] {
            let mut rtf = format!(
                r"{{\rtf1\ansi Before the picture.\par {prefix}{{\pict\pngblip\picw1\pich1\bin{} ",
                png.len()
            )
            .into_bytes();
            rtf.extend_from_slice(&png);
            rtf.extend_from_slice(
                format!(r"}}{suffix}\par After the picture.\par Last line.\par}}").as_bytes(),
            );
            let src = SourceDocument::from_bytes("t.rtf", InputFormat::Rtf, rtf);
            let doc = RtfBackend.convert(&src).unwrap();
            assert_eq!(picture_data(&doc), vec![png.clone()]);
            assert_eq!(
                doc_paragraphs(&doc),
                vec!["Before the picture.", "After the picture.", "Last line."]
            );
        }
    }

    /// #1605: a skipped picture (`\nonshppict`) and the groups scanned for
    /// their end — a field, a footnote — step over `\binN` data too.
    #[test]
    fn binary_data_does_not_end_groups() {
        let data = b"}}}{\\par x";
        let mut rtf = br"{\rtf1\ansi One{\nonshppict{\pict\wmetafile8\bin10 ".to_vec();
        rtf.extend_from_slice(data);
        rtf.extend_from_slice(br"}} two{\footnote Note{\pict\pngblip\bin10 ");
        rtf.extend_from_slice(data);
        rtf.extend_from_slice(br"} end.} three {\field{\*\fldinst HYPERLINK http://x{\pict\bin10 ");
        rtf.extend_from_slice(data);
        rtf.extend_from_slice(br"}}{\fldrslt link}} four.\par Next.\par}");
        let src = SourceDocument::from_bytes("t.rtf", InputFormat::Rtf, rtf);
        let doc = RtfBackend.convert(&src).unwrap();
        let paras = doc_paragraphs(&doc);
        assert_eq!(paras.len(), 2, "{paras:?}");
        assert!(paras[0].starts_with("One two"), "{paras:?}");
        assert!(
            paras[0].contains("three [link](http://x) four."),
            "{paras:?}"
        );
        assert_eq!(paras[1], "Next.");
    }

    /// A `\wmetafile8` picture renders to PNG at its `\picwgoal`/`\pichgoal`
    /// size; the `{\nonshppict}` WMF fallback of a `\shppict` PNG does not
    /// add a second picture.
    #[cfg(feature = "metafile")]
    #[test]
    fn renders_metafile_pictures_once() {
        let wmf = crate::backend::metafile::tests::wmf(
            None,
            &crate::backend::metafile::tests::wmf_body(),
        );
        let hex: String = wmf.iter().map(|b| format!("{b:02x}")).collect();
        let rtf = format!(
            r"{{\rtf1\ansi{{\pict\wmetafile8\picw1000\pich500\picwgoal1800\pichgoal900 {hex}}}\par}}"
        );
        let doc = convert(&rtf);
        let Node::Picture {
            image: Some(img), ..
        } = &doc.nodes()[0]
        else {
            panic!("expected a picture, got {:?}", doc.nodes())
        };
        assert_eq!(
            (img.mimetype.as_str(), img.width, img.height),
            ("image/png", 120, 60)
        );

        let rtf = format!(
            r"{{\rtf1\ansi{{\*\shppict{{\pict\wmetafile8 {hex}}}}}{{\nonshppict{{\pict\wmetafile8 {hex}}}}}\par}}"
        );
        let pictures = convert(&rtf)
            .nodes()
            .iter()
            .filter(|n| matches!(n, Node::Picture { .. }))
            .count();
        assert_eq!(pictures, 1);
    }

    /// #578: an `\mmath` group is OMML spelled in control words — inline in
    /// a sentence it is `$…$` (the DOCX backend's spacing), the
    /// `\mmathPict` picture after it is the fallback rendering and dropped.
    #[test]
    fn inline_math_becomes_latex_and_its_picture_is_skipped() {
        let doc = convert(concat!(
            r"{\rtf1\ansi{\mmathPr\mmathFont34\mbrkBin0}{Synthetic equation: }",
            r"{\mmath{\*\moMath{\rtlch\i\f34 {\mr\mscr0\msty2 E}}{\mr =}{\mr m}",
            r"{\msSup{\msSupPr{\mctrlPr\i\f34 }}{\me{\mr c}}{\msup{\mr 2}}}}}",
            r"{\mmathPict{\*\shppict{\pict\pngblip 89504e47}}{\nonshppict{\pict\wmetafile8 0100}}}",
            r"\par}"
        ));
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "Synthetic equation:  $E=mc^{2}$".into()
            }]
        );
    }

    /// A paragraph of equations alone yields one display formula each, and
    /// the structures + property values (`\mchr \u8721`, `\mbegChr`) reach
    /// the shared OMML converter.
    #[test]
    fn display_math_structures() {
        let doc = convert(concat!(
            r"{\rtf1\ansi{\mmath{\*\moMath{\mnary{\mnaryPr{\mchr \u8721\'3f}}",
            r"{\msub{\mr k}{\mr =}{\mr 0}}{\msup{\mr n}}{\me{\mf{\mnum{\mr 1}}{\mden{\mr k}}}}}}}",
            r"{\mmath{\*\moMath{\md{\mdPr{\mbegChr [}{\mendChr ]}}{\me{\mrad{\mradPr{\mdegHide 1}}{\mdeg}{\me{\mr x}}}}}}}",
            r"\par}"
        ));
        assert_eq!(
            doc.nodes(),
            vec![
                Node::Formula {
                    latex: r"\sum_{k=0}^{n}\frac{1}{k}".into(),
                    orig: r"\sum_{k=0}^{n}\frac{1}{k}".into(),
                    location: None,
                },
                Node::Formula {
                    latex: r"\left[\sqrt{x}\right]".into(),
                    orig: r"\left[\sqrt{x}\right]".into(),
                    location: None,
                },
            ]
        );
    }

    /// LibreOffice writes `{\mmath {\*\shppict …}}` for a formula it kept
    /// only as a picture: with no equation inside, the picture still counts.
    #[test]
    fn math_group_without_an_equation_keeps_its_picture() {
        let png = "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415478da63f8cfc0f01f0005000201a2b0b1e10000000049454e44ae426082";
        let doc = convert(&format!(
            r"{{\rtf1\ansi{{\mmath {{\*\shppict{{\pict\pngblip {png}}}}}}}\par}}"
        ));
        assert!(matches!(doc.nodes(), [Node::Picture { .. }]));
    }

    #[test]
    fn rejects_non_rtf() {
        let src = SourceDocument::from_bytes("t.rtf", InputFormat::Rtf, b"not rtf at all".to_vec());
        assert!(RtfBackend.convert(&src).is_err());
    }

    #[test]
    fn nested_unclosed_fields_with_high_bytes_do_not_explode() {
        let mut bytes = b"{\\rtf1\\ansi\\ansicpg1252 ".to_vec();
        for _ in 0..40 {
            bytes.extend_from_slice(
                br#"{\field{\*\fldinst HYPERLINK "https://example.com"}{\fldrslt "#,
            );
        }
        bytes.extend(0xC0u8..=0xFFu8);
        let src = SourceDocument::from_bytes("nested.rtf", InputFormat::Rtf, bytes);
        assert!(RtfBackend.convert(&src).is_ok());
    }

    #[test]
    fn nested_fields_beyond_depth_limit_do_not_overflow_stack() {
        let mut bytes = b"{\\rtf1\\ansi ".to_vec();
        for _ in 0..500 {
            bytes.extend_from_slice(br"{\field{\fldrslt ");
        }
        bytes.extend_from_slice(b"deep");
        for _ in 0..500 {
            bytes.extend_from_slice(b"}}");
        }
        bytes.push(b'}');
        let src = SourceDocument::from_bytes("deep_fields.rtf", InputFormat::Rtf, bytes);
        assert!(RtfBackend.convert(&src).is_ok());
    }

    #[test]
    fn field_inside_skipped_destination_is_ignored() {
        let doc = convert(concat!(
            r"{\rtf1\ansi",
            r"{\ftnsep {\field{\*\fldinst PAGE}{\fldrslt 99}}}",
            r#"{\field{\*\fldinst HYPERLINK "https://x"}{\fldrslt {\field{\fldrslt nested}}}}"#,
            r"\par}"
        ));
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "[nested](https://x)".into()
            }]
        );
    }

    #[test]
    fn text_past_the_field_depth_limit_is_kept() {
        // 20 nested hyperlink fields: the words come out, with as many links
        // as the limit allows.
        let mut bytes = b"{\\rtf1\\ansi ".to_vec();
        for _ in 0..20 {
            bytes.extend_from_slice(br#"{\field{\*\fldinst HYPERLINK "https://e/"}{\fldrslt "#);
        }
        bytes.extend_from_slice(b"deep");
        for _ in 0..20 {
            bytes.extend_from_slice(b"}}");
        }
        bytes.extend_from_slice(b"\\par}");
        let src = SourceDocument::from_bytes("deep.rtf", InputFormat::Rtf, bytes);
        let md = RtfBackend.convert(&src).unwrap().export_to_markdown();
        assert!(md.contains("deep"), "{md}");
        assert_eq!(md.matches("](https://e/)").count(), MAX_FIELD_DEPTH);
    }

    #[test]
    fn raw_high_byte_decoded_with_codepage() {
        let src = SourceDocument::from_bytes(
            "cp1252.rtf",
            InputFormat::Rtf,
            b"{\\rtf1\\ansi\\ansicpg1252 caf\xe9\\par}".to_vec(),
        );
        let doc = RtfBackend.convert(&src).unwrap();
        assert_eq!(
            doc.nodes(),
            vec![Node::Paragraph {
                text: "café".into()
            }]
        );
    }
}
