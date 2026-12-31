//! DOC (Word 97–2004 binary, [MS-DOC]) backend — issue #127.
//!
//! Native parsing, no external converter (docling proper shells out to
//! LibreOffice for these files — `docling` PR #3804). The format is a CFB
//! container ([`cfb`]) holding a `WordDocument` stream (FIB header + raw text)
//! and a `0Table`/`1Table` stream (the piece table and formatting):
//!
//! 1. The **FIB** locates the CLX in the table stream and says how long the
//!    main document text is (`ccpText`).
//! 2. The **piece table** (CLX → PlcPcd) maps character positions (CPs) to
//!    file offsets (FCs) — pieces are either 8-bit CP1252 or UTF-16LE.
//! 3. Text is split into paragraphs at the paragraph mark (`\r`) / cell mark
//!    (`0x07`); each paragraph's properties come from its **PAPX** (found via
//!    the PlcfBtePapx → FKP page for the mark's FC): the style index `istd`,
//!    `fInTable` (table cell content) and `fTtp` (table row terminator).
//! 4. The **stylesheet** (STSH) maps `istd` to the built-in style identifier
//!    `sti` — 1–9 are the Heading 1–9 styles, giving real headings.
//!
//! Scope: headings, paragraphs, list items (by list-format reference),
//! tables (cell/row marks), and embedded pictures — both inline (`0x01`
//! anchor → `sprmCPicLocation` → PICF in the Data stream) and floating
//! (`0x08` anchor → PlcfSpa → the drawing's shape → BLIP store, with
//! delay-stream data in `WordDocument`), decoded via [`officeart`]. A
//! picture anchored in a table cell makes the cell rich (#1119): its
//! paragraphs and pictures become [`docling_core::rich_cell_group`] blocks,
//! the DOCX backend's `rich_cell_group_*` in the JSON.
//!
//! The other **stories** (#535) follow the main text in the same CP space —
//! footnotes (`ccpFtn`), headers/footers (`ccpHdd`), comments, endnotes,
//! text boxes (`ccpTxbx`) — and are read too: a text box's story
//! (`PlcftxbxTxt`, linked to its shape by `lid`) is placed at the shape's
//! anchor (a `textbox` section group, or extra paragraphs of the table cell
//! it is anchored in, as the DOCX backend reads the same document); each
//! section's header/footer stories (`PlcfHdd`, after the six separator
//! stories) become `page_header` / `page_footer` furniture; footnote and
//! endnote bodies (`PlcffndTxt` / `PlcfendTxt`) `footnote` furniture after
//! the body; a header's or footer's text boxes (the `ccpHdrTxbx` story,
//! `PlcftxbxHdrTxt` + `PlcSpaHdr`, #574) join that part's furniture ahead
//! of its own paragraphs. Comments are not read.
//!
//! The FIB is read through [`Fib`], which locates `fibRgLw` and
//! `fibRgFcLcb` from the counts the stream itself declares (`csw`, `cslw`,
//! `cbRgFcLcb`) instead of fixed offsets, so a short or truncated FIB is an
//! error naming what is missing and an `fc`/`lcb` pair beyond the writer's
//! `cbRgFcLcb` reads as "structure absent" (#512).
//!
//! **Word 6.0 / Word 95** (`nFib` 101–105, the pre-97 FIB — no table stream,
//! 8-bit text) goes through the same story walker (#640, [`DocFormat`]):
//! the FIB's `fcMin`/`fcMac` bound the text in `WordDocument` (its CLX for
//! a fast-saved file), the PAPX / CHPX bin tables (2-byte page numbers,
//! 7-byte `BX`es, single-byte sprms with their own numbering) give the
//! tables, headings (the stylesheet's built-in `sti`s; its names are 8-bit
//! Pascal strings) and bold / italic — a run's 0x80 / 0x81 operands are
//! relative to the style, resolved through the based-on chain — and the
//! section table's `grpfIhdt` says which header / footer stories `PlcfHdd`
//! holds; footnotes as in Word 97; autonumber lists from `sprmPAnld`
//! (#700, #828); inline pictures from the PICF in `WordDocument` — a Word 6
//! file has no Data stream — whose WMF / EMF bits render to the picture
//! (#832), text boxes at the anchors of the drawn objects holding them
//! (`PlcfdoaMom`, #1545). Not read there: endnotes, merged cells' spans. A bin
//! table the FIB does not place leaves default properties — the
//! body-paragraph output this reader gave before. The 8-bit text decodes in
//! the code page of its font's character set ([`FontPage`], #1518) —
//! Windows-1252 where the font names no other — or as UTF-16LE when the
//! FIB's `fExtChar` is set (the Far East editions).
//!
//! **Word for Windows 1.x / 2.0** (`wIdent` 0xA59B / 0xA59C / 0xA5DB,
//! `nFib` ≤ 63, #566) is not a compound file at all: the FIB sits at byte 0
//! of a flat file, the text at `fcMin`, and the formatting in 512-byte FKP
//! pages reached through bin tables the FIB locates with 6-byte
//! (`fc`, `cb`) pairs. [`convert_word2`] reads the main story as
//! paragraphs, the tables (cell marks `\r\x07`, the row-end paragraph's
//! PAPX), bold / italic from the CHPX, and the headings from the style code
//! each PAPX opens with, resolved through the Word 2.0 stylesheet
//! ([`word2_styles`], #573) — enough to match what Word's own re-save of
//! such a file converts to; pictures and fast-saved (`fComplex`) files are
//! not read.

use docling_core::{DoclingDocument, Node, PictureImage, Table, TrackChanges};
use std::collections::{HashMap, HashSet};

use crate::backend::cfb::CompoundFile;
use crate::backend::markdown::escape_text;
use crate::backend::officeart;
use crate::backend::symbol_fonts::{self, SymbolFont};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

#[derive(Debug, Clone, Copy)]
pub struct DocBackend {
    /// How tracked changes are read (#851): `accept` leaves the deleted runs
    /// out, `reject` the inserted ones (`sprmCFRMarkDel` / `sprmCFRMark`);
    /// `None` keeps every run's text, as this reader did before #851.
    /// `all` is refused: the typed revisions it asks for are not read.
    pub track_changes: Option<TrackChanges>,
    /// A style's outline level (`sprmPOutLvl`) alone makes it a heading —
    /// docling's `use_outline_level_for_headings` (docling#4480), on by
    /// default; see [`style_outlines`].
    pub use_outline_level_for_headings: bool,
}

impl Default for DocBackend {
    fn default() -> Self {
        DocBackend {
            track_changes: None,
            use_outline_level_for_headings: true,
        }
    }
}

impl DeclarativeBackend for DocBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        if self.track_changes == Some(TrackChanges::All) {
            return Err(ConversionError::UnsupportedOption(
                "doc: track_changes=all is not implemented by the .doc reader (the typed \
                 revisions it asks for are not read); accept and reject are"
                    .into(),
            ));
        }
        let policy = self.track_changes;
        // A Word for Windows 1.x / 2.0 file is flat — no container to open.
        if is_word2(&source.bytes) {
            return convert_word2(&source.name, &source.bytes);
        }
        let cfb = CompoundFile::open(&source.bytes).ok_or_else(|| {
            ConversionError::Parse(CompoundFile::open_error("doc", &source.bytes))
        })?;
        let word = cfb
            .stream("WordDocument")
            .ok_or_else(|| ConversionError::Parse(cfb.stream_error("doc", "WordDocument")))?;
        let w_ident = u16_at(&word, 0).ok_or_else(|| {
            ConversionError::Parse(format!(
                "doc: WordDocument stream too short for a FIB ({} bytes)",
                word.len()
            ))
        })?;
        let n_fib = u16_at(&word, 2).unwrap_or(0);
        let flags = u16_at(&word, 0x0A).unwrap_or(0);
        if flags & 0x0100 != 0 {
            return Err(crate::backend::offcrypto::encrypted("doc"));
        }
        if w_ident != 0xA5EC {
            if (101..=105).contains(&n_fib) {
                return convert_word6(
                    &source.name,
                    &word,
                    flags,
                    policy,
                    self.use_outline_level_for_headings,
                );
            }
            return Err(ConversionError::Parse(format!(
                "doc: unsupported Word binary format (wIdent {w_ident:#06X}, nFib {n_fib}); \
                 Word 6.0/95 and Word 97 or later are read"
            )));
        }
        let fib = Fib::parse(&word)?;
        let table_name = if flags & 0x0200 != 0 {
            "1Table"
        } else {
            "0Table"
        };
        let table = cfb
            .stream(table_name)
            .ok_or_else(|| ConversionError::Parse(format!("doc: no {table_name} stream")))?;

        let ccp_text = fib.ccp_text as u64;
        let (fc_clx, lcb_clx) = fib.fc_lcb(Fib::CLX);
        // Two distinct failures, reported apart (#512): a CLX the FIB places
        // outside the table stream means the FIB and the table stream do not
        // belong together (or one is truncated); one inside it that does not
        // parse is a damaged piece table.
        let clx = fc_clx
            .checked_add(lcb_clx)
            .and_then(|end| table.get(fc_clx..end))
            .ok_or_else(|| {
                ConversionError::Parse(format!(
                    "doc: piece table (fcClx {fc_clx}, lcbClx {lcb_clx}) lies outside the \
                     {table_name} stream ({} bytes)",
                    table.len()
                ))
            })?;
        let pieces = parse_piece_table(clx, word.len(), None).ok_or_else(|| {
            ConversionError::Parse(format!(
                "doc: bad piece table (fcClx {fc_clx}, lcbClx {lcb_clx} in {table_name})"
            ))
        })?;

        // Styles (istd → sti) and paragraph properties (FC → PAPX).
        let stis = style_outlines(
            parse_stsh(fib.part(&table, Fib::STSHF), DocFormat::Word97),
            self.use_outline_level_for_headings,
        );
        let bte = fib.part(&table, Fib::PLCF_BTE_PAPX);
        // Character-run properties (bold/italic): PlcfBteChpx → CHPX FKPs.
        let btec = fib.part(&table, Fib::PLCF_BTE_CHPX);
        let mut chpx_cache = ChpxCache::default();

        // List tables: ilfo → numbering kind/start per level (ordered lists).
        let (fc_lst, lcb_lst) = fib.fc_lcb(Fib::PLF_LST);
        // `lcbPlfLst` covers only the LSTF array; the per-list LVL structures
        // follow it directly in the table stream, so hand `parse` the tail.
        let lists = ListTables::parse(
            table.get(fc_lst..).unwrap_or(&[]),
            lcb_lst,
            fib.part(&table, Fib::PLF_LFO),
        );

        // Pictures: the Data stream holds inline PICFs; the drawing tables
        // (fcDggInfo, in the table stream) + PlcfSpa anchor floating shapes.
        let data = cfb.stream("Data").unwrap_or_default();
        let spa = parse_plcf_spa(fib.part(&table, Fib::PLCSPA_MOM));
        let drawings = Drawings::parse(fib.part(&table, Fib::DGG_INFO), &word);
        let fonts = parse_sttbf_ffn(fib.part(&table, Fib::STTBF_FFN));

        // The stories follow each other in one CP space ([MS-DOC] 2.3.1):
        // main text, footnotes, headers, comments, endnotes, text boxes.
        let ftn_base = ccp_text;
        let hdd_base = ftn_base + fib.ccp_ftn as u64;
        let atn_base = hdd_base + fib.ccp_hdd as u64;
        let edn_base = atn_base + fib.ccp_atn as u64;
        let txbx_base = edn_base + fib.ccp_edn as u64;
        // The comments (#699): where each is anchored in the main text
        // (`PlcfandRef`), for the `comments` back-references.
        let comment_cps = comment_anchor_cps(fib.part(&table, Fib::PLCF_AND_REF), Atrd::Word97);
        let story = Story {
            format: DocFormat::Word97,
            word: &word,
            pieces: &pieces,
            bte,
            btec,
            stis: &stis,
            data: &data,
            spa: &spa,
            drawings: &drawings,
            textboxes: parse_textboxes(
                fib.part(&table, Fib::PLCF_TXBX_TXT),
                txbx_base,
                fib.ccp_txbx as u64,
            ),
            placed: Default::default(),
            fonts: &fonts,
            pages: &[],
            lists: &lists,
            comment_cps: &comment_cps,
            track_changes: policy,
            bookmarks: HashMap::new(),
            anchor_cps: Vec::new(),
        };
        // The bookmarks' destinations (#852), once the text is readable.
        let (bookmarks, anchor_cps) = story.bookmark_targets(
            &parse_sttb_strings(fib.part(&table, Fib::STTBF_BKMK)),
            &parse_plcf_bkf_starts(fib.part(&table, Fib::PLCF_BKF)),
            fib.ccp_text as u64,
        );
        let story = Story {
            bookmarks,
            anchor_cps,
            ..story
        };

        // Walk the main-document text paragraph by paragraph, assembling nodes.
        let mut doc = DoclingDocument::new(&source.name);
        // Mixed-format paragraphs are docling's inline groups of formatted
        // text items in the JSON (#1347), as the `.docx` save reads.
        doc.inline_run_items = true;
        story.walk(&mut chpx_cache, 0, ccp_text, true, &mut doc);
        story.push_unplaced_textboxes(&mut chpx_cache, &mut doc);

        // The other stories (#535): headers/footers, then the note bodies —
        // furniture, after the body, where the DOCX backend puts them. A
        // header's text boxes (#574) are a story of their own after the body
        // ones, each anchored by PlcSpaHdr at a CP of the header story.
        let header_boxes = HeaderBoxes {
            anchors: parse_plcf_spa(fib.part(&table, Fib::PLCSPA_HDR)),
            stories: parse_textboxes(
                fib.part(&table, Fib::PLCF_HDR_TXBX_TXT),
                txbx_base + fib.ccp_txbx as u64,
                fib.ccp_hdr_txbx as u64,
            ),
        };
        // Which stories Word shows (#697): the first-page pair only in a
        // section with a title page (`sprmSFTitlePage` in its SEPX), the
        // even pair only when the document has facing pages (the DOP).
        let shown = StorySelection {
            title_pages: section_title_pages(
                &word,
                fib.part(&table, Fib::PLCF_SED),
                DocFormat::Word97,
            ),
            facing_pages: dop_facing_pages(fib.part(&table, Fib::DOP)),
        };
        push_furniture_stories(
            &mut doc,
            header_footer_texts(
                &story,
                &mut chpx_cache,
                fib.part(&table, Fib::PLCF_HDD),
                hdd_base,
                fib.ccp_hdd as u64,
                &header_boxes,
                &shown,
            ),
        );
        for (refs, txt, base, len) in [
            (Fib::PLCF_FND_REF, Fib::PLCF_FND_TXT, ftn_base, fib.ccp_ftn),
            (Fib::PLCF_END_REF, Fib::PLCF_END_TXT, edn_base, fib.ccp_edn),
        ] {
            for text in note_texts(
                &story,
                &mut chpx_cache,
                fib.part(&table, refs),
                fib.part(&table, txt),
                base,
                len as u64,
            ) {
                doc.push(Node::FurnitureText {
                    label: "footnote".into(),
                    text: escape_text(&text),
                });
            }
        }
        // The comments (#699): the annotation story, each a notes-layer
        // `comment_section` after the body, as the DOCX backend's.
        push_comments(
            &mut doc,
            comment_texts(
                &story,
                &mut chpx_cache,
                fib.part(&table, Fib::PLCF_AND_REF),
                fib.part(&table, Fib::PLCF_AND_TXT),
                fib.part(&table, Fib::GRP_XST_ATN_OWNERS),
                fib.part(&table, Fib::ATRD_EXTRA),
                atn_base,
                fib.ccp_atn as u64,
                Atrd::Word97,
            ),
        );
        Ok(doc)
    }
}

/// One Word 97 document's text, for walking any of its stories: the piece
/// table over the whole CP space and the lookups a paragraph needs.
struct Story<'a> {
    /// Which binary layout the FKPs and sprms use (#640).
    format: DocFormat,
    word: &'a [u8],
    pieces: &'a [Piece],
    bte: &'a [u8],
    btec: &'a [u8],
    stis: &'a [StyleDef],
    data: &'a [u8],
    spa: &'a [(u64, u32)],
    drawings: &'a Drawings,
    /// Shape id → its text box story, as absolute CPs (`[start, end)`).
    textboxes: std::collections::HashMap<u32, (u64, u64)>,
    /// The text boxes placed at an anchor so far (shape ids).
    placed: std::cell::RefCell<std::collections::HashSet<u32>>,
    /// The font table (`SttbfFfn`): name per `ftc` (#588).
    fonts: &'a [String],
    /// A Word 6/95 file's code page per `ftc` (#1518); empty for text that
    /// is not 8-bit.
    pages: &'a [FontPage],
    lists: &'a ListTables,
    /// The main-text CP of each comment's reference mark (#699), in
    /// comment order — the paragraph holding it gets the back-reference.
    comment_cps: &'a [u64],
    /// The tracked-changes view (#851): `accept` drops a run marked deleted,
    /// `reject` one marked inserted; `None` keeps both (the pre-#851 text).
    track_changes: Option<TrackChanges>,
    /// The document's bookmarks (#852): name → the identifier its
    /// destination is written with, and each destination's start CP with
    /// that identifier, in CP order — see [`Story::bookmark_targets`].
    bookmarks: HashMap<String, String>,
    anchor_cps: Vec<(u64, String)>,
}

impl Story<'_> {
    /// A text box no anchor in the main text placed (its shape lives in a
    /// header, or the drawing tables disagree) still reaches the document:
    /// at the end of the body, in story order.
    fn push_unplaced_textboxes(&self, cache: &mut ChpxCache, doc: &mut DoclingDocument) {
        let mut unplaced: Vec<(u64, u64)> = self
            .textboxes
            .iter()
            .filter(|(spid, _)| !self.placed.borrow().contains(spid))
            .map(|(_, &range)| range)
            .collect();
        unplaced.sort_unstable();
        for (a, b) in unplaced {
            let mut inner = DoclingDocument::new("");
            self.walk(cache, a, b, false, &mut inner);
            if !inner.nodes().is_empty() {
                doc.push(Node::Group {
                    label: "section".into(),
                    name: Some("textbox".into()),
                    layer: None,
                    children: inner.into_nodes(),
                });
            }
        }
    }

    /// A `HYPERLINK` instruction's link (#852): the URL, `#id` for a
    /// bookmark of this document (resolved through [`Self::bookmarks`]; an
    /// unknown one is a `DOCLING_RS_DEBUG` diagnostic and no link), or
    /// `file#bookmark` for another file's bookmark, the file not opened.
    /// Any other field, or a malformed instruction, links nothing — its
    /// result stays plain text, as before.
    fn field_link(&self, code: &str) -> Option<String> {
        let (url, bookmark) = hyperlink_instruction(code)?;
        match (url, bookmark) {
            (Some(url), Some(bm)) => Some(format!("{url}#{bm}")),
            (Some(url), None) => Some(url),
            (None, Some(bm)) => match self.bookmarks.get(&bm) {
                Some(id) => Some(format!("#{id}")),
                None => {
                    docling_core::debug_log!("doc: HYPERLINK \\l names no bookmark {bm:?}");
                    None
                }
            },
            (None, None) => None,
        }
    }

    /// The link destinations of the document (#852): its bookmarks
    /// (`SttbfBkmk` names, `PlcfBkf` start CPs) as name → identifier and
    /// start CP → identifier. The DOCX reader's policy (#849): a bookmark
    /// in a heading takes Pandoc's auto-identifier of the heading's text
    /// (shared by every bookmark of that heading), any other its own name,
    /// sanitized; a repeated identifier gets `-1`, `-2`, …; `_GoBack` is
    /// skipped. The paragraph is read as the walk reads it (fields
    /// resolved to their results).
    fn bookmark_targets(
        &self,
        names: &[String],
        starts: &[u64],
        ccp_text: u64,
    ) -> (HashMap<String, String>, Vec<(u64, String)>) {
        let mut by_name = HashMap::new();
        let mut by_cp = Vec::new();
        let mut taken: HashSet<String> = HashSet::new();
        let mut heading_ids: HashMap<u64, String> = HashMap::new();
        let mut order: Vec<usize> = (0..names.len().min(starts.len())).collect();
        order.sort_by_key(|&i| starts[i]);
        let is_mark = |c: char| matches!(c, '\r' | '\u{0007}' | '\u{000C}');
        let mut last_para: Option<(u64, u64, bool)> = None;
        for i in order {
            let name = names[i].trim();
            if name.is_empty() || name == "_GoBack" || by_name.contains_key(name) {
                continue;
            }
            let cp = starts[i].min(ccp_text);
            // The paragraph holding the start: back to the previous mark,
            // forward to its own. Since `order` is sorted by `starts[i]`,
            // consecutive bookmarks inside one paragraph reuse the bounds.
            let (start, end, heading) = match last_para {
                Some((ps, pe, h)) if ps <= cp && cp <= pe => (ps, pe, h),
                _ => {
                    let mut s = cp;
                    while s > 0 && self.char_at(s - 1).is_some_and(|(c, _)| !is_mark(c)) {
                        s -= 1;
                    }
                    let mut e = cp;
                    while e < ccp_text && self.char_at(e).is_some_and(|(c, _)| !is_mark(c)) {
                        e += 1;
                    }
                    let h = self
                        .char_at(e)
                        .map(|(_, fc)| {
                            paragraph_props(self.word, self.bte, self.data, fc, self.format)
                        })
                        .is_some_and(|props| style_heading_level(self.stis, props.istd).is_some());
                    last_para = Some((s, e, h));
                    (s, e, h)
                }
            };
            if heading {
                if let Some(id) = heading_ids.get(&start) {
                    by_name.insert(name.to_string(), id.clone());
                    by_cp.push((cp, id.clone()));
                    continue;
                }
            }
            let base = if heading {
                let mut para = ParaAccum::default();
                self.for_each_char(start, end, |_, ch, _| para.push(ch, CharFmt::default()));
                docling_core::pandoc::auto_identifier(para.plain().trim())
            } else {
                name.chars()
                    .map(|c| {
                        if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
                            c
                        } else {
                            '-'
                        }
                    })
                    .collect()
            };
            let mut id = base.clone();
            let mut n = 0;
            while taken.contains(&id) {
                n += 1;
                id = format!("{base}-{n}");
            }
            taken.insert(id.clone());
            if heading {
                heading_ids.insert(start, id.clone());
            }
            by_name.insert(name.to_string(), id.clone());
            by_cp.push((cp, id));
        }
        (by_name, by_cp)
    }

    /// The character at absolute `cp` and its FC, via the piece table.
    fn char_at(&self, cp: u64) -> Option<(char, u64)> {
        let k = self.pieces.partition_point(|p| p.cp_end <= cp);
        let piece = self.pieces.get(k).filter(|p| p.cp_start <= cp)?;
        let i = cp - piece.cp_start;
        let ch = piece_char(self.word, piece, i)?.unwrap_or(char::REPLACEMENT_CHARACTER);
        Some((ch, piece_fc(piece, i)))
    }

    /// Yield `(cp, ch, fc)` for every readable character in `from..to` by
    /// iterating directly over the overlapping pieces, jumping over any CP
    /// gaps left when a damaged piece is clamped or skipped. A surrogate
    /// pair is one character, at the CP of its first half — the halves may
    /// lie in two pieces (a fast save) — and half a pair is U+FFFD.
    fn for_each_char(&self, from: u64, to: u64, mut f: impl FnMut(u64, char, u64)) {
        if from >= to {
            return;
        }
        let mut high: Option<(u64, u16, u64)> = None;
        let start_idx = self.pieces.partition_point(|p| p.cp_end <= from);
        for piece in &self.pieces[start_idx..] {
            if piece.cp_start >= to {
                break;
            }
            for cp in piece.cp_start.max(from)..piece.cp_end.min(to) {
                let i = cp - piece.cp_start;
                let Some(ch) = piece_char(self.word, piece, i) else {
                    break;
                };
                let fc = piece_fc(piece, i);
                if let Some((high_cp, unit, high_fc)) = high.take() {
                    let low = ch.err().filter(|_| cp == high_cp + 1);
                    let pair = low.and_then(|low| char::decode_utf16([unit, low]).next()?.ok());
                    f(
                        high_cp,
                        pair.unwrap_or(char::REPLACEMENT_CHARACTER),
                        high_fc,
                    );
                    if pair.is_some() {
                        continue;
                    }
                }
                match ch {
                    Ok(ch) => f(cp, ch, fc),
                    Err(unit @ 0xD800..=0xDBFF) => high = Some((cp, unit, fc)),
                    Err(_) => f(cp, char::REPLACEMENT_CHARACTER, fc),
                }
            }
        }
        if let Some((cp, _, fc)) = high {
            f(cp, char::REPLACEMENT_CHARACTER, fc);
        }
    }

    /// A Word 6/95 character in its font's code page (#1518): the font of
    /// the run (`sprmCFtc`), of its character style, of the paragraph style
    /// — the first whose character set says something. ANSI does not: such
    /// files declare it for text in the style's script as well, and
    /// LibreOffice reads them the same way. Everything that is not 8-bit
    /// text leaves `ch` alone.
    fn in_font_page(
        &self,
        cp: u64,
        ch: char,
        fc: u64,
        fmt: &CharFmt,
        style: &mut ParaStyle,
    ) -> char {
        if ch.is_ascii() || self.pages.is_empty() {
            return ch;
        }
        let said = |ftc: Option<u16>| {
            let page = self.pages.get(ftc? as usize)?;
            (!matches!(page, FontPage::Ansi)).then_some(page)
        };
        let page = said(fmt.ftc_ascii)
            .or_else(|| said(fmt.cistd.and_then(|i| style_font(self.stis, i))))
            .or_else(|| {
                let font = style_font(self.stis, style.istd_at(self, cp));
                said(font.or(fmt.ftc_ascii).or(Some(0)))
            });
        let byte = usize::try_from(fc).ok().and_then(|o| self.word.get(o));
        match (page, byte) {
            (Some(FontPage::Page(page)), Some(&b)) => page.decode(b),
            _ => ch,
        }
    }

    /// 8-bit text no font is given for — a reviewer's name — in the page of
    /// the default style's font (#1518).
    fn unstyled(&self, bytes: &[u8]) -> String {
        let font = style_font(self.stis, 0).unwrap_or(0);
        match self.pages.get(font as usize) {
            Some(FontPage::Page(page)) => bytes.iter().map(|&b| page.decode(b)).collect(),
            _ => bytes.iter().map(|&b| cp1252(b)).collect(),
        }
    }

    /// The CP of the mark ending the paragraph `cp` is in, and the
    /// paragraph's style — for the 8-bit text of a Word 6/95 file, whose
    /// style is needed before the walk reaches the mark (#1518).
    fn style_ahead(&self, cp: u64) -> (u64, u16) {
        let start = self.pieces.partition_point(|p| p.cp_end <= cp);
        for piece in &self.pieces[start..] {
            for cp in piece.cp_start.max(cp)..piece.cp_end {
                let fc = piece_fc(piece, cp - piece.cp_start);
                let byte = usize::try_from(fc).ok().and_then(|o| self.word.get(o));
                if matches!(byte, Some(b'\r' | 0x07 | 0x0C)) {
                    let props = paragraph_props(self.word, self.bte, self.data, fc, self.format);
                    return (cp, props.istd);
                }
            }
        }
        (u64::MAX, 0)
    }

    /// A text character into the paragraph, as Word shows it (#588): an
    /// inserted symbol (`sprmCSymbol` on its `0x28` placeholder — the `(`
    /// the text used to print) and a character set in a symbol
    /// font (`Symbol`, `Wingdings`, … through the run's `sprmCRgFtc0`/`2`)
    /// become the glyph's Unicode character, like the DOCX backend's `w:sym`
    /// and symbol-font runs. A font the table does not name, or a code with
    /// no glyph, leaves the character as it was.
    fn push_char(&self, para: &mut ParaAccum, ch: char, fmt: CharFmt) {
        // At a field's separator its instruction is complete (#852): a
        // `HYPERLINK`'s target links the result that follows.
        if ch == '\u{0014}' {
            if let Some(field) = para.field_stack.last_mut().filter(|f| !f.in_result) {
                field.link = self.field_link(&field.code);
            }
        }
        // A run the view leaves out (#851) — field marks still pair up.
        let hidden = match self.track_changes {
            Some(TrackChanges::Accept) => fmt.deleted,
            Some(TrackChanges::Reject) => fmt.inserted,
            _ => false,
        };
        if hidden && !matches!(ch, '\u{0013}' | '\u{0014}' | '\u{0015}') {
            return;
        }
        // Hidden text (#1348) is kept with its run marked, as far as the
        // run and its character style say; the paragraph's end settles the
        // rest against its style and drops or layers it ([`ParaAccum::finish`]).
        // The operands themselves are cleared so runs differing only in
        // how they came to their Hidden still merge.
        let mut fmt = fmt;
        fmt.hidden = resolve_run_hidden(self.stis, fmt.vanish, fmt.cistd);
        fmt.vanish = None;
        fmt.cistd = None;
        let font = |ftc: u16| {
            self.fonts
                .get(ftc as usize)
                .and_then(|name| SymbolFont::from_name(name))
        };
        let ch = match fmt.symbol {
            Some((ftc, code)) if ch == '(' => font(ftc)
                .and_then(|f| f.glyph(code as u32))
                .or_else(|| char::from_u32(code as u32).filter(|c| !c.is_control()))
                .unwrap_or(ch),
            _ if symbol_fonts::is_glyph_code(ch) => {
                let ftc = if (ch as u32) < 0x80 {
                    fmt.ftc_ascii.or(fmt.ftc_other)
                } else {
                    fmt.ftc_other.or(fmt.ftc_ascii)
                };
                ftc.and_then(font)
                    .and_then(|f| f.glyph(ch as u32))
                    .unwrap_or(ch)
            }
            _ => ch,
        };
        para.push(ch, fmt);
    }

    /// Walk CPs `from..to` paragraph by paragraph into `doc`. Only the main
    /// story places text boxes (`textboxes`): a text box's own story never
    /// anchors another.
    fn walk(
        &self,
        cache: &mut ChpxCache,
        from: u64,
        to: u64,
        textboxes: bool,
        doc: &mut DoclingDocument,
    ) {
        let mut builder = NodeBuilder::new(self.lists.clone());
        let mut para = ParaAccum::default();
        let mut style = ParaStyle::default();
        let mut para_start = from;
        // The comments anchored in CPs `a..=b` (#699), by index.
        let comments_in = |a: u64, b: u64| -> Vec<usize> {
            self.comment_cps
                .iter()
                .enumerate()
                // `&c`, not the `&&u64` the pattern would bind: with that,
                // `contains::<U>` got its `U = u64` only because `u64` had a
                // single `PartialOrd` impl in sight — wasm-bindgen 0.2.131
                // adds `PartialOrd<SafeInteger<u64>> for u64`, and the wasm
                // build then read `U = &u64` and stopped compiling.
                .filter(|&(_, &c)| (a..=b).contains(&c))
                .map(|(i, _)| i)
                .collect()
        };
        // The bookmarks starting in CPs `a..=b` (#852), their identifiers.
        let anchors_in = |a: u64, b: u64| -> Vec<String> {
            self.anchor_cps
                .iter()
                .filter(|(c, _)| (a..=b).contains(c))
                .map(|(_, id)| id.clone())
                .collect()
        };
        self.for_each_char(from, to, |cp, ch, fc| match ch {
            '\r' | '\u{0007}' | '\u{000C}' => {
                // Paragraph / cell / page mark: property lookup is by
                // the mark's own FC.
                let props = paragraph_props(self.word, self.bte, self.data, fc, self.format);
                para.comments = comments_in(para_start, cp);
                para.anchors = anchors_in(para_start, cp);
                para_start = cp + 1;
                para.finish(ch, props, self.stis, &mut builder, doc);
            }
            // Inline picture anchor: the run's CHPX locates the PICF —
            // unless it sits in a field's instruction, where Word
            // keeps a `HYPERLINK`'s data behind the same anchor (#852:
            // it printed a picture placeholder per link).
            '\u{0001}' if para.in_field_code() => {}
            '\u{0001}' => {
                if let Some(pic_fc) = cache.props(self.word, self.btec, fc, self.format).pic_fc {
                    para.add_picture(inline_picture(self.data, pic_fc));
                }
            }
            // Floating-shape anchor: PlcfSpa maps this CP to a shape — its
            // pictures, and its text box story (#535).
            '\u{0008}' => {
                if let Some(spid) = spa_shape_at(self.spa, cp) {
                    for image in self.drawings.shape_pictures(spid, 0) {
                        para.add_picture(image);
                    }
                    if let Some(&(a, b)) = self.textboxes.get(&spid).filter(|_| textboxes) {
                        if self.placed.borrow_mut().insert(spid) {
                            let mut inner = DoclingDocument::new("");
                            self.walk(cache, a, b, false, &mut inner);
                            if !inner.nodes().is_empty() {
                                para.textboxes.push(inner.into_nodes());
                            }
                        }
                    }
                }
            }
            _ => {
                let fmt = cache.props(self.word, self.btec, fc, self.format);
                let ch = self.in_font_page(cp, ch, fc, &fmt, &mut style);
                self.push_char(&mut para, ch, fmt);
            }
        });
        para.comments = comments_in(para_start, to);
        para.anchors = anchors_in(para_start, to);
        para.finish('\r', ParaProps::default(), self.stis, &mut builder, doc);
        builder.flush(doc);
    }

    /// The plain text of CPs `from..to`, one entry per non-empty paragraph
    /// (fields resolved to their results, note reference marks dropped) —
    /// header/footer and note bodies.
    fn paragraphs(&self, cache: &mut ChpxCache, from: u64, to: u64) -> Vec<String> {
        let mut out = Vec::new();
        let mut para = ParaAccum::default();
        let mut style = ParaStyle::default();
        self.for_each_char(from, to, |cp, ch, fc| match ch {
            '\r' | '\u{0007}' | '\u{000C}' => {
                let text = para.plain().trim().to_string();
                para.segments.clear();
                para.field_stack.clear();
                if !text.is_empty() {
                    out.push(text);
                }
            }
            _ => {
                let fmt = cache.props(self.word, self.btec, fc, self.format);
                let ch = self.in_font_page(cp, ch, fc, &fmt, &mut style);
                self.push_char(&mut para, ch, fmt);
            }
        });
        let text = para.plain().trim().to_string();
        if !text.is_empty() {
            out.push(text);
        }
        out
    }
}

/// The style of the paragraph a walk is in, looked up once per paragraph
/// ([`Story::style_ahead`]).
#[derive(Default)]
struct ParaStyle {
    /// The first CP after the paragraph `istd` is of.
    until: u64,
    istd: u16,
}

impl ParaStyle {
    fn istd_at(&mut self, story: &Story, cp: u64) -> u16 {
        if cp >= self.until {
            let (mark, istd) = story.style_ahead(cp);
            *self = Self {
                until: mark.saturating_add(1),
                istd,
            };
        }
        self.istd
    }
}

/// `PlcftxbxTxt` ([MS-DOC] 2.8.28): `n + 1` CPs into the text box story,
/// then `n` 22-byte FTXBXS whose `lid` (at byte 14) is the shape id of the
/// box showing that story — what PlcfSpa's anchors name. Word appends a
/// dummy last entry (`lid` 0 / -1), skipped. Ranges come back absolute
/// (`base` = the text box story's first CP), clamped to its `len`.
fn parse_textboxes(plc: &[u8], base: u64, len: u64) -> std::collections::HashMap<u32, (u64, u64)> {
    let mut out = std::collections::HashMap::new();
    if plc.len() < 4 {
        return out;
    }
    let n = (plc.len() - 4) / (4 + 22);
    let mut prev = 0u64;
    for i in 0..n {
        let (Some(a), Some(b)) = (u32_at(plc, i * 4), u32_at(plc, i * 4 + 4)) else {
            break;
        };
        let Some(lid) = u32_at(plc, (n + 1) * 4 + i * 22 + 14) else {
            break;
        };
        let a = (a as u64).min(len).max(prev);
        let b = (b as u64).min(len);
        if lid != 0 && lid != u32::MAX && b > a {
            prev = b;
            out.insert(lid, (base + a, base + b));
        }
    }
    out
}

/// Text box id → its story's CP range.
type TextboxStories = std::collections::HashMap<u32, (u64, u64)>;

/// The text boxes of a Word 6 / 95 file (#1545), as the anchors and stories
/// [`Story`] places: `(anchor CP, id)` and id → story range. The pre-97
/// file has no OfficeArt; its drawn objects are anchored by `PlcfdoaMom`
/// (`doa`, FIB 0x192: `n + 1` CPs, then `n` 6-byte FDOAs — the object's
/// offset, then `ctxbx`, how many text boxes it holds), and
/// `PlcftxbxTxt` (`txbx`, FIB 0x222) splits the text box story with CPs
/// alone, no FTXBXS. The stories are in the order of the objects holding
/// them — LibreOffice's reader counts them so (`nDrawTxbx`) — so an
/// object's boxes are the next `ctxbx` stories, joined into one range
/// under an id of its own. Stories no object claims (Word's dummy last
/// one among them) get ids no anchor names: the body's end takes what
/// they hold. Ranges come back absolute (`base` = the story's first CP),
/// clamped to its `len`.
fn word6_textboxes(
    doa: &[u8],
    txbx: &[u8],
    base: u64,
    len: u64,
) -> (Vec<(u64, u32)>, TextboxStories) {
    let mut ranges = Vec::new();
    let mut prev = 0u64;
    let cps: Vec<u64> = txbx
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c) as u64)
        .collect();
    for pair in cps.windows(2) {
        let a = pair[0].min(len).max(prev);
        let b = pair[1].min(len);
        prev = prev.max(b);
        ranges.push((base + a, base + b.max(a)));
    }
    let mut anchors = Vec::new();
    let mut boxes = std::collections::HashMap::new();
    let n = doa.len().saturating_sub(4) / 10;
    let mut next = 0usize;
    for i in 0..n {
        let (Some(cp), Some(count)) = (u32_at(doa, i * 4), u16_at(doa, (n + 1) * 4 + i * 6 + 4))
        else {
            break;
        };
        let held = ranges.get(next..(next + count as usize).min(ranges.len()));
        next += count as usize;
        let Some((first, last)) = held.and_then(|h| Some((h.first()?, h.last()?))) else {
            continue;
        };
        let id = i as u32 + 1;
        anchors.push((cp as u64, id));
        boxes.insert(id, (first.0, last.1));
    }
    for (k, &range) in ranges.iter().enumerate().skip(next) {
        boxes.insert(0x8000_0000 | k as u32, range);
    }
    boxes.retain(|_, (a, b)| b > a);
    (anchors, boxes)
}

/// The text boxes of the headers and footers (#574): `anchors` (PlcSpaHdr)
/// places each shape at a CP of the header story, `stories`
/// (PlcftxbxHdrTxt over the `ccpHdrTxbx` story) gives its text, by shape id.
struct HeaderBoxes {
    anchors: Vec<(u64, u32)>,
    stories: std::collections::HashMap<u32, (u64, u64)>,
}

/// Which of a section's header / footer stories Word shows (#697) — the
/// `.docx` backend's rule (`header_footer_parts`): the odd (default) pair
/// always, the first-page pair only in a section with a title page
/// (`sprmSFTitlePage` in its SEPX; `w:titlePg`), the even pair only when
/// the document has facing pages (`DopBase.fFacingPages`;
/// `w:evenAndOddHeaders`). A story a section keeps without the flag is a
/// leftover Word ignores.
struct StorySelection {
    /// Per section, in `PlcfSed` order.
    title_pages: Vec<bool>,
    facing_pages: bool,
}

impl StorySelection {
    fn shows(&self, section: usize, kind: StoryKind) -> bool {
        match kind {
            StoryKind::Default => true,
            StoryKind::First => self.title_pages.get(section).copied().unwrap_or(false),
            StoryKind::Even => self.facing_pages,
        }
    }
}

#[derive(Clone, Copy)]
enum StoryKind {
    First,
    Default,
    Even,
}

/// The stories of a section in reading order — first-page, default (odd),
/// even; headers before footers — as `(PlcfHdd slot, is_footer, kind)`.
/// The slots within a section are even header, odd header, even footer,
/// odd footer, first header, first footer ([MS-DOC] 2.8.17).
const STORY_ORDER: [(usize, bool, StoryKind); 6] = [
    (4, false, StoryKind::First),
    (1, false, StoryKind::Default),
    (0, false, StoryKind::Even),
    (5, true, StoryKind::First),
    (3, true, StoryKind::Default),
    (2, true, StoryKind::Even),
];

/// Each section's SEPX grpprl: `plcfsed` (`PlcfSed`, [MS-DOC] 2.8.26) is
/// `n + 1` CPs then `n` 12-byte SEDs whose `fcSepx` (at byte 2) locates
/// the SEPX — a 2-byte count, then the sprms — in `WordDocument`; the
/// same layout in Word 6/95. An unreadable SEPX is an empty grpprl.
fn section_sepxs<'a>(word: &'a [u8], plcfsed: &[u8]) -> Vec<&'a [u8]> {
    let Some(n) = plcfsed.len().checked_sub(4).map(|l| l / 16) else {
        return Vec::new();
    };
    (0..n)
        .map(|i| {
            let sed = (n + 1) * 4 + i * 12;
            let Some(fc_sepx) = u32_at(plcfsed, sed + 2) else {
                return &[][..];
            };
            let at = fc_sepx as usize;
            let Some(cb) = u16_at(word, at) else {
                return &[][..];
            };
            word.get(at + 2..at + 2 + cb as usize).unwrap_or(&[])
        })
        .collect()
}

/// Per section, whether its SEPX sets a title page (#697): Word 97's
/// `sprmSFTitlePage` (0x300A), Word 6/95's opcode 143.
fn section_title_pages(word: &[u8], plcfsed: &[u8], format: DocFormat) -> Vec<bool> {
    section_sepxs(word, plcfsed)
        .into_iter()
        .map(|grpprl| {
            let mut title = false;
            match format {
                DocFormat::Word97 => walk_sprms(grpprl, |op, operand| {
                    if op == 0x300A {
                        title = operand[0] != 0;
                    }
                }),
                DocFormat::Word6 => walk_word6_sprms(grpprl, |op, operand| {
                    if op == 143 {
                        title = operand[0] != 0;
                    }
                }),
            }
            title
        })
        .collect()
}

/// `DopBase.fFacingPages` ([MS-DOC] 2.7.2): bit 0 of the DOP's first byte
/// — the document distinguishes even and odd pages, so its even-page
/// headers and footers are shown. The same bit in a Word 6/95 DOP.
fn dop_facing_pages(dop: &[u8]) -> bool {
    dop.first().is_some_and(|b| b & 1 != 0)
}

/// Walk a Word 97 grpprl ([MS-DOC] 2.2.5.1), handing each `(sprm,
/// operand)` to `f`: a 2-byte sprm code whose `spra` (top 3 bits) sizes
/// the operand — 0/1: 1 byte, 2/4/5: 2, 3: 4, 7: 3, 6: a count byte then
/// that many (`sprmTDefTable`'s 2-byte count never meets this walk). Ends
/// at a truncated operand.
fn walk_sprms(mut sprms: &[u8], mut f: impl FnMut(u16, &[u8])) {
    while sprms.len() >= 2 {
        let sprm = u16::from_le_bytes([sprms[0], sprms[1]]);
        sprms = &sprms[2..];
        let len = match sprm >> 13 {
            0 | 1 => 1,
            2 | 4 | 5 => 2,
            3 => 4,
            7 => 3,
            _ => match sprms.first() {
                Some(&cb) => 1 + cb as usize,
                None => return,
            },
        };
        if sprms.len() < len {
            return;
        }
        f(sprm, &sprms[..len]);
        sprms = &sprms[len..];
    }
}

/// Each shown header / footer story's paragraphs (#535, #697): `PlcfHdd`'s
/// CPs into the header story — six separator stories first, then six per
/// section — read in [`STORY_ORDER`] through the section's
/// [`StorySelection`], as `(is_footer, paragraphs)` per story, a
/// paragraph already emitted for that kind left out (the same header in
/// every section is one header). The text boxes anchored in a story
/// (#574) come first, as the DOCX backend's `textbox` group comes before
/// the part's own paragraphs; a box anchored in a story Word does not
/// show goes with it; one no story anchors follows as a header of its
/// own, so it is never lost.
fn header_footer_texts(
    story: &Story,
    cache: &mut ChpxCache,
    plc: &[u8],
    base: u64,
    len: u64,
    boxes: &HeaderBoxes,
    shown: &StorySelection,
) -> Vec<(bool, Vec<String>)> {
    let mut hi = 0u64;
    let cps: Vec<u64> = plc
        .chunks_exact(4)
        .filter_map(|c| {
            let v = u32_at(c, 0).map(u64::from)?.min(len);
            hi = hi.max(v);
            Some(hi)
        })
        .collect();
    let mut out = FurnitureStories::default();
    let mut placed: std::collections::HashSet<u32> = Default::default();
    let mut section = 6;
    let mut index = 0;
    while section + 6 < cps.len() {
        for (k, footer, kind) in STORY_ORDER {
            let (a, b) = (cps[section + k], cps[section + k + 1].min(len));
            if a >= b {
                continue;
            }
            let visible = shown.shows(index, kind);
            let mut texts = Vec::new();
            for &(cp, spid) in &boxes.anchors {
                let Some(&(ta, tb)) = boxes.stories.get(&spid) else {
                    continue;
                };
                if (a..b).contains(&cp) && placed.insert(spid) && visible {
                    texts.extend(story.paragraphs(cache, ta, tb));
                }
            }
            if !visible {
                continue;
            }
            texts.extend(story.paragraphs(cache, base + a, base + b));
            out.push(footer, texts);
        }
        section += 6;
        index += 1;
    }
    let mut rest: Vec<(u64, u64)> = boxes
        .stories
        .iter()
        .filter(|(spid, _)| !placed.contains(spid))
        .map(|(_, &range)| range)
        .collect();
    rest.sort_unstable();
    for (ta, tb) in rest {
        out.push(false, story.paragraphs(cache, ta, tb));
    }
    out.stories
}

/// The header / footer stories to emit, each distinct paragraph once per
/// kind.
#[derive(Default)]
struct FurnitureStories {
    stories: Vec<(bool, Vec<String>)>,
    seen: std::collections::HashSet<(bool, String)>,
}

impl FurnitureStories {
    fn push(&mut self, footer: bool, texts: Vec<String>) {
        let texts: Vec<String> = texts
            .into_iter()
            .filter(|t| self.seen.insert((footer, t.clone())))
            .collect();
        if !texts.is_empty() {
            self.stories.push((footer, texts));
        }
    }
}

/// The headers and footers as the DOCX backend shapes them (#697,
/// docling's `_add_header_footer`): a furniture-layer `section` group
/// named `page header` / `page footer` per story, holding its paragraphs
/// as text items — so the JSON of a `.doc` and of its `.docx` twin agree,
/// and a consumer selecting furniture by group name finds it. Markdown
/// leaves furniture out as before.
fn push_furniture_stories(doc: &mut DoclingDocument, stories: Vec<(bool, Vec<String>)>) {
    for (footer, texts) in stories {
        doc.push(Node::Group {
            label: "section".into(),
            name: Some(if footer { "page footer" } else { "page header" }.into()),
            layer: Some(docling_core::ContentLayer::Furniture),
            children: texts
                .into_iter()
                .map(|t| Node::Paragraph {
                    text: escape_text(&t),
                })
                .collect(),
        });
    }
}

/// The footnote (or endnote) bodies (#535): `refs` (PlcffndRef: `n + 1`
/// CPs + `n` 2-byte FRDs) says how many there are; `txt` (PlcffndTxt) gives
/// each one's CPs in its story, starting at `base`. A note's paragraphs
/// are joined with a space, like the DOCX backend's.
fn note_texts(
    story: &Story,
    cache: &mut ChpxCache,
    refs: &[u8],
    txt: &[u8],
    base: u64,
    len: u64,
) -> Vec<String> {
    if refs.len() < 4 || len == 0 {
        return Vec::new();
    }
    let n = (refs.len() - 4) / 6;
    let mut prev = 0u64;
    (0..n)
        .filter_map(|i| {
            let a = (u32_at(txt, i * 4)? as u64).min(len).max(prev);
            let b = (u32_at(txt, i * 4 + 4)? as u64).min(len);
            if a < b {
                prev = b;
                Some(story.paragraphs(cache, base + a, base + b).join(" "))
            } else {
                None
            }
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// The two layouts of a comment reference's descriptor (#699): Word 97's
/// `ATRDPre10` ([MS-DOC] 2.9.4) — `xstUsrInitl` (a 2-byte count and nine
/// UTF-16 units, 20 bytes), `ibst`, `ak`, `grfbmc`, `lTagBkmk`, 30 bytes
/// — and Word 6/95's, whose initials are a 10-byte 8-bit Pascal string
/// (20 bytes).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Atrd {
    Word97,
    Word6,
}

impl Atrd {
    fn size(self) -> usize {
        match self {
            Atrd::Word97 => 30,
            Atrd::Word6 => 20,
        }
    }

    /// The reviewer's initials and the index of their name.
    fn initials_and_owner(self, atrd: &[u8], story: &Story) -> (String, Option<usize>) {
        match self {
            Atrd::Word97 => {
                let cch = u16_at(atrd, 0).unwrap_or(0).min(9) as usize;
                let units: Vec<u16> = (0..cch).filter_map(|i| u16_at(atrd, 2 + i * 2)).collect();
                let initials = String::from_utf16_lossy(&units).trim().to_string();
                (initials, u16_at(atrd, 20).map(usize::from))
            }
            Atrd::Word6 => {
                let cb = atrd.first().copied().unwrap_or(0).min(9) as usize;
                let initials = story.unstyled(atrd.get(1..1 + cb).unwrap_or(&[]));
                (
                    initials.trim().to_string(),
                    u16_at(atrd, 10).map(usize::from),
                )
            }
        }
    }

    /// The reviewers' names: Word 97's `GrpXstAtnOwners` (XSTs — a 2-byte
    /// count, then UTF-16 units), Word 6/95's `grpStAtnOwners` (8-bit
    /// Pascal strings).
    fn owners(self, grp: &[u8], story: &Story) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = 0;
        match self {
            Atrd::Word97 => {
                while let Some(cch) = u16_at(grp, at) {
                    let units: Vec<u16> = (0..cch as usize)
                        .filter_map(|i| u16_at(grp, at + 2 + i * 2))
                        .collect();
                    out.push(String::from_utf16_lossy(&units).trim().to_string());
                    at += 2 + cch as usize * 2;
                }
            }
            Atrd::Word6 => {
                while let Some(&cb) = grp.get(at) {
                    let name = story.unstyled(grp.get(at + 1..at + 1 + cb as usize).unwrap_or(&[]));
                    out.push(name.trim().to_string());
                    at += 1 + cb as usize;
                }
            }
        }
        out
    }
}

/// One comment of the annotation story (#699): docling's note text,
/// `[author: {name} ({initials}), time: {date}]: {text}` (the parts the
/// file lacks left out — a Word 97/2000 file has no comment dates). Where
/// it is anchored is [`comment_anchor_cps`]'s.
struct Comment {
    text: String,
}

/// The main-text CP of each comment's reference mark, from `PlcfandRef`
/// (`n + 1` CPs, then `n` descriptors), in comment order.
fn comment_anchor_cps(refs: &[u8], layout: Atrd) -> Vec<u64> {
    let Some(n) = refs.len().checked_sub(4).map(|l| l / (4 + layout.size())) else {
        return Vec::new();
    };
    (0..n)
        .filter_map(|i| u32_at(refs, i * 4).map(u64::from))
        .collect()
}

/// The comments (#699): `refs` (`PlcfandRef`) counts them and names each
/// reviewer, `txt` (`PlcfandTxt`) gives each one's CPs in the annotation
/// story starting at `base` (its reference mark, 0x05, is dropped with the
/// other marks), `owners` the reviewers' names, `extra` (`AtrdExtra`, Word
/// 2002+: 18-byte `ATRDPost10`s whose `dttm` leads) the dates. A comment's
/// paragraphs are joined with a space, like a note's.
#[allow(clippy::too_many_arguments)]
fn comment_texts(
    story: &Story,
    cache: &mut ChpxCache,
    refs: &[u8],
    txt: &[u8],
    owners: &[u8],
    extra: &[u8],
    base: u64,
    len: u64,
    layout: Atrd,
) -> Vec<Comment> {
    let Some(n) = refs.len().checked_sub(4).map(|l| l / (4 + layout.size())) else {
        return Vec::new();
    };
    if n == 0 || len == 0 {
        return Vec::new();
    }
    let owners = layout.owners(owners, story);
    let mut prev = 0u64;
    (0..n)
        .filter_map(|i| {
            let a = (u32_at(txt, i * 4)? as u64).min(len).max(prev);
            let b = (u32_at(txt, i * 4 + 4)? as u64).min(len);
            let text = if a < b {
                prev = b;
                story.paragraphs(cache, base + a, base + b).join(" ")
            } else {
                String::new()
            };
            let at = (n + 1) * 4 + i * layout.size();
            let atrd = refs.get(at..at + layout.size()).unwrap_or(&[]);
            let (initials, ibst) = layout.initials_and_owner(atrd, story);
            let author = ibst
                .and_then(|i| owners.get(i))
                .cloned()
                .unwrap_or_default();
            let date = u32_at(extra, i * 18).and_then(dttm_to_iso);
            let mut head: Vec<String> = Vec::new();
            if !author.is_empty() {
                head.push(if initials.is_empty() {
                    format!("author: {author}")
                } else {
                    format!("author: {author} ({initials})")
                });
            } else if !initials.is_empty() {
                head.push(format!("author: {initials}"));
            }
            if let Some(date) = date {
                head.push(format!("time: {date}"));
            }
            let text = if head.is_empty() {
                text
            } else {
                format!("[{}]: {text}", head.join(", "))
            };
            Some(Comment { text })
        })
        .collect()
}

/// A `DTTM` ([MS-DOC] 2.9.65) as docling writes a comment's date:
/// `YYYY-MM-DDTHH:MM:00.000` (minutes 0–5, hours 6–10, day 11–15, month
/// 16–19, year 20–28 from 1900). `None` for the zero value.
pub(crate) fn dttm_to_iso(v: u32) -> Option<String> {
    if v == 0 {
        return None;
    }
    let minute = v & 0x3F;
    let hour = (v >> 6) & 0x1F;
    let day = (v >> 11) & 0x1F;
    let month = (v >> 16) & 0x0F;
    let year = 1900 + ((v >> 20) & 0x1FF);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00.000"
    ))
}

/// The comments as the DOCX backend emits them (#699): a notes-layer
/// `comment_section` group named `comment-{i}` per comment, after the
/// body — JSON carries the group and its text (and the `comments`
/// back-reference on the paragraph holding the reference mark), Markdown
/// leaves the notes layer out.
fn push_comments(doc: &mut DoclingDocument, comments: Vec<Comment>) {
    for (i, c) in comments.into_iter().enumerate() {
        doc.push(Node::CommentSection {
            name: format!("comment-{i}"),
            text: escape_text(&c.text),
            refs_note_text: false,
            grouped: true,
        });
    }
}

/// The Word 97+ FIB, located from the counts the stream declares
/// ([MS-DOC] 2.5.1): `FibBase` (32 bytes), `csw` + `fibRgW`, `cslw` +
/// `fibRgLw`, `cbRgFcLcb` + `fibRgFcLcbBlob`. Writers size these arrays by
/// `nFib`; reading them through the declared counts — rather than the
/// fixed offsets of the common `csw = 14`, `cslw = 22` layout — keeps a
/// non-standard or truncated FIB from silently reading garbage.
struct Fib<'a> {
    ccp_text: u32,
    /// The other stories' lengths in CPs, in their CP-space order after the
    /// main text ([MS-DOC] 2.5.4 `FibRgLw97`); 0 when the FIB is too short
    /// to say.
    ccp_ftn: u32,
    ccp_hdd: u32,
    ccp_atn: u32,
    ccp_edn: u32,
    ccp_txbx: u32,
    /// The header text box story (`ccpHdrTxbx`, #574), after `ccp_txbx`.
    ccp_hdr_txbx: u32,
    /// `fibRgFcLcbBlob`: `(fc, lcb)` u32 pairs.
    fc_lcb: &'a [u8],
}

impl<'a> Fib<'a> {
    /// Indices into `FibRgFcLcb97` (each an 8-byte `fc`/`lcb` pair).
    const STSHF: usize = 1;
    const PLCF_FND_REF: usize = 2;
    const PLCF_FND_TXT: usize = 3;
    const PLCF_AND_REF: usize = 4;
    const PLCF_AND_TXT: usize = 5;
    const PLCF_SED: usize = 6;
    const PLCF_HDD: usize = 11;
    const PLCF_BTE_CHPX: usize = 12;
    const PLCF_BTE_PAPX: usize = 13;
    const STTBF_FFN: usize = 15;
    const STTBF_BKMK: usize = 21;
    const PLCF_BKF: usize = 22;
    const CLX: usize = 33;
    const PLCSPA_MOM: usize = 40;
    const PLCSPA_HDR: usize = 41;
    const PLCF_END_REF: usize = 46;
    const PLCF_END_TXT: usize = 47;
    const DOP: usize = 31;
    const GRP_XST_ATN_OWNERS: usize = 36;
    const DGG_INFO: usize = 50;
    const PLCF_TXBX_TXT: usize = 56;
    const PLCF_HDR_TXBX_TXT: usize = 58;
    const PLF_LST: usize = 73;
    const PLF_LFO: usize = 74;
    /// `fcAtrdExtra` of `FibRgFcLcb2002` (Word 2002+): the comments'
    /// dates, beyond the 93 + 15 pairs of the 97 and 2000 blocks.
    const ATRD_EXTRA: usize = 112;

    fn parse(word: &'a [u8]) -> Result<Self, ConversionError> {
        let short = |what: &str, need: usize| {
            ConversionError::Parse(format!(
                "doc: FIB truncated — {what} needs {need} bytes, WordDocument has {}",
                word.len()
            ))
        };
        let csw = u16_at(word, 32).ok_or_else(|| short("csw", 34))? as usize;
        let cslw_at = 34 + csw * 2;
        let cslw = u16_at(word, cslw_at).ok_or_else(|| short("cslw", cslw_at + 2))? as usize;
        let lw_at = cslw_at + 2;
        if cslw < 4 {
            return Err(ConversionError::Parse(format!(
                "doc: FIB's fibRgLw has {cslw} entries, too few for ccpText"
            )));
        }
        let ccp_text = u32_at(word, lw_at + 12).ok_or_else(|| short("ccpText", lw_at + 16))?;
        // `fibRgLw` index → CP count, when the writer's `cslw` covers it.
        let lw = |i: usize| {
            if i < cslw {
                u32_at(word, lw_at + i * 4).unwrap_or(0)
            } else {
                0
            }
        };
        let cb_at = lw_at + cslw * 4;
        let cb = u16_at(word, cb_at).ok_or_else(|| short("cbRgFcLcb", cb_at + 2))? as usize;
        let blob_at = cb_at + 2;
        let fc_lcb = word
            .get(blob_at..blob_at + cb * 8)
            .ok_or_else(|| short("fibRgFcLcbBlob", blob_at + cb * 8))?;
        Ok(Self {
            ccp_text,
            ccp_ftn: lw(4),
            ccp_hdd: lw(5),
            ccp_atn: lw(7),
            ccp_edn: lw(8),
            ccp_txbx: lw(9),
            ccp_hdr_txbx: lw(10),
            fc_lcb,
        })
    }

    /// The `index`-th `(fc, lcb)` pair; `(0, 0)` — "absent" — past the
    /// writer's `cbRgFcLcb`.
    fn fc_lcb(&self, index: usize) -> (usize, usize) {
        let fc = u32_at(self.fc_lcb, index * 8).unwrap_or(0) as usize;
        let lcb = u32_at(self.fc_lcb, index * 8 + 4).unwrap_or(0) as usize;
        (fc, lcb)
    }

    /// The bytes of structure `index` in `stream`; empty when absent or when
    /// the range overruns the stream (optional structures degrade).
    fn part<'s>(&self, stream: &'s [u8], index: usize) -> &'s [u8] {
        let (fc, lcb) = self.fc_lcb(index);
        fc.checked_add(lcb)
            .and_then(|end| stream.get(fc..end))
            .unwrap_or(&[])
    }
}

/// Word 6.0 / Word 95 (`nFib` 101–105, #640): the same story walk as Word
/// 97, over the pre-97 layout ([`DocFormat::Word6`]). The FIB is fixed:
/// `fcMin` 0x18 / `fcMac` 0x1C bound the text, the story lengths sit at
/// 0x34 (`ccpText`, `ccpFtn`, `ccpHdd`, `ccpMcr`, `ccpAtn`, `ccpEdn`,
/// `ccpTxbx`, `ccpHdrTxbx`), and the structures live in `WordDocument`
/// itself (no table stream): the stylesheet at 0x60, the footnote PLCs at
/// 0x68 / 0x70, the section table at 0x88, `PlcfHdd` at 0xB0, the CHPX and
/// PAPX bin tables at 0xB8 / 0xC0, the CLX at 0x160 — which only matters
/// for a fast-saved file (`fComplex`); otherwise the text is one piece at
/// `fcMin`. `fExtChar` (flag 0x1000, the Far East editions) makes the text
/// UTF-16LE instead of 8-bit. A bin table the FIB does not place (or an
/// older writer's layout the walk cannot follow) leaves every paragraph
/// with default properties — the body-paragraph output this reader gave
/// before, never an error.
///
/// Read: tables (cell / row marks + `sprmPFInTable` / `sprmPTtp`),
/// headings (the built-in Heading `sti`s of the stylesheet), bold / italic,
/// fields (result text), headers and footers (furniture; which stories a
/// section has comes from its SEPX's `sprmSGprfIhdt`), footnotes,
/// autonumber lists (`sprmPAnld`, #700 / #828), inline pictures (the PICF
/// in `WordDocument`, its metafile bits rendered, #832), text boxes
/// ([`word6_textboxes`], #1545). Not read: endnotes, merged cells' spans.
fn convert_word6(
    name: &str,
    word: &[u8],
    flags: u16,
    policy: Option<TrackChanges>,
    outline_headings: bool,
) -> Result<DoclingDocument, ConversionError> {
    let field = |o: usize, what: &str| {
        u32_at(word, o).map(|v| v as usize).ok_or_else(|| {
            ConversionError::Parse(format!(
                "doc: Word 6/95 FIB truncated — no {what} at {o:#x} ({} bytes)",
                word.len()
            ))
        })
    };
    let fc_min = field(0x18, "fcMin")?;
    let fc_mac = field(0x1C, "fcMac")?;
    let ccp_text = field(0x34, "ccpText")? as u64;
    // The other stories, in CP order after the main text (absent → 0).
    let ccp = |o: usize| u32_at(word, o).unwrap_or(0) as u64;
    let (ccp_ftn, ccp_hdd) = (ccp(0x38), ccp(0x3C));
    let total_cp: u64 = (0x34..=0x50).step_by(4).map(ccp).sum();
    // `fExtChar`: the Far East editions store the text as UTF-16LE.
    let unicode = flags & 0x1000 != 0;
    let pieces = if flags & 0x0004 != 0 {
        let fc_clx = field(0x160, "fcClx")?;
        let lcb_clx = field(0x164, "lcbClx")?;
        let clx = fc_clx
            .checked_add(lcb_clx)
            .and_then(|end| word.get(fc_clx..end))
            .ok_or_else(|| {
                ConversionError::Parse(format!(
                    "doc: piece table (fcClx {fc_clx}, lcbClx {lcb_clx}) lies outside the \
                     WordDocument stream ({} bytes)",
                    word.len()
                ))
            })?;
        parse_piece_table(clx, word.len(), Some(unicode)).ok_or_else(|| {
            ConversionError::Parse(format!(
                "doc: bad piece table (fcClx {fc_clx}, lcbClx {lcb_clx} in WordDocument)"
            ))
        })?
    } else {
        // One piece over every story: `fcMin..fcMac` holds them all.
        let unit = if unicode { 2 } else { 1 };
        let avail = (word.len().saturating_sub(fc_min) / unit) as u64;
        let chars = (fc_mac.min(word.len()).saturating_sub(fc_min) / unit) as u64;
        vec![Piece {
            cp_start: 0,
            cp_end: total_cp.max(ccp_text).min(chars.max(ccp_text)).min(avail),
            fc: fc_min as u64,
            compressed: !unicode,
        }]
    };
    // An `(fc, lcb)` structure of the FIB, empty when absent or out of range.
    let part = |o: usize| -> &[u8] {
        let (Some(fc), Some(lcb)) = (u32_at(word, o), u32_at(word, o + 4)) else {
            return &[];
        };
        (fc as usize)
            .checked_add(lcb as usize)
            .and_then(|end| word.get(fc as usize..end))
            .unwrap_or(&[])
    };
    let stis = style_outlines(parse_stsh(part(0x60), DocFormat::Word6), outline_headings);
    let pages = if unicode {
        Vec::new()
    } else {
        word6_font_pages(part(0xD0))
    };
    let lists = ListTables::default();
    let drawings = Drawings::default();
    let comment_cps = comment_anchor_cps(part(0x78), Atrd::Word6);
    // The text box story follows the main text, footnotes, headers,
    // macros, comments and endnotes (#1545).
    let txbx_base = (0x34..0x4C).step_by(4).map(ccp).sum::<u64>();
    let (anchors, textboxes) = word6_textboxes(part(0x192), part(0x222), txbx_base, ccp(0x4C));
    let story = Story {
        format: DocFormat::Word6,
        word,
        pieces: &pieces,
        bte: part(0xC0),
        btec: part(0xB8),
        stis: &stis,
        // A Word 6 file has no Data stream: `fcPic` points into WordDocument.
        data: word,
        spa: &anchors,
        drawings: &drawings,
        textboxes,
        placed: Default::default(),
        fonts: &[],
        pages: &pages,
        lists: &lists,
        comment_cps: &comment_cps,
        track_changes: policy,
        bookmarks: HashMap::new(),
        anchor_cps: Vec::new(),
    };
    let mut cache = ChpxCache::default();
    let mut doc = DoclingDocument::new(name);
    doc.inline_run_items = true;
    story.walk(&mut cache, 0, ccp_text, true, &mut doc);
    story.push_unplaced_textboxes(&mut cache, &mut doc);

    // Headers / footers (furniture, after the body): a section's stories in
    // `PlcfHdd` are the ones its `grpfIhdt` names, in bit order; shown by
    // the same title-page / facing-pages rule as Word 97's (#697).
    let hdd_base = ccp_text + ccp_ftn;
    let shown = StorySelection {
        title_pages: section_title_pages(word, part(0x88), DocFormat::Word6),
        facing_pages: dop_facing_pages(part(0x150)),
    };
    push_furniture_stories(
        &mut doc,
        word6_header_footer_texts(
            &story,
            &mut cache,
            part(0xB0),
            word6_section_ihdt(word, part(0x88)),
            hdd_base,
            ccp_hdd,
            &shown,
        ),
    );
    for text in note_texts(
        &story,
        &mut cache,
        part(0x68),
        part(0x70),
        ccp_text,
        ccp_ftn,
    ) {
        doc.push(Node::FurnitureText {
            label: "footnote".into(),
            text: escape_text(&text),
        });
    }
    // The comments (#699): the annotation story after the headers'
    // (`ccpMcr` between them), its PLCs at 0x78 / 0x80, the reviewers at
    // 0x178 (`grpStAtnOwners`); no dates before Word 2002.
    let atn_base = hdd_base + ccp_hdd + ccp(0x40);
    push_comments(
        &mut doc,
        comment_texts(
            &story,
            &mut cache,
            part(0x78),
            part(0x80),
            part(0x178),
            &[],
            atn_base,
            ccp(0x44),
            Atrd::Word6,
        ),
    );
    Ok(doc)
}

/// Each section's `grpfIhdt` (which header / footer stories it has: bit 0
/// even header, 1 odd header, 2 even footer, 3 odd footer, 4 first header,
/// 5 first footer) from the Word 6/95 section table: `PlcfSed` is `n + 1`
/// CPs then `n` 12-byte SEDs whose `fcSepx` locates the SEPX (a word count,
/// then the section's sprms) in `WordDocument`; `sprmSGprfIhdt` is opcode
/// 153. A section whose SEPX cannot be read has no stories.
fn word6_section_ihdt(word: &[u8], plcfsed: &[u8]) -> Vec<u8> {
    section_sepxs(word, plcfsed)
        .into_iter()
        .map(|grpprl| {
            let mut ihdt = 0;
            walk_word6_sprms(grpprl, |op, operand| {
                if op == 153 {
                    ihdt = operand[0];
                }
            });
            ihdt
        })
        .collect()
}

/// The Word 6/95 twin of [`header_footer_texts`]: `PlcfHdd` lists, per
/// section, only the stories its `grpfIhdt` names (no separator stories,
/// no fixed six), so the bits say which CP range is which. Emitted in
/// [`STORY_ORDER`] through the section's [`StorySelection`], each
/// distinct paragraph once per kind.
fn word6_header_footer_texts(
    story: &Story,
    cache: &mut ChpxCache,
    plc: &[u8],
    ihdts: Vec<u8>,
    base: u64,
    len: u64,
    shown: &StorySelection,
) -> Vec<(bool, Vec<String>)> {
    let mut hi = 0u64;
    let cps: Vec<u64> = plc
        .chunks_exact(4)
        .filter_map(|c| {
            let v = u32_at(c, 0).map(u64::from)?.min(len);
            hi = hi.max(v);
            Some(hi)
        })
        .collect();
    let mut out = FurnitureStories::default();
    let mut next = 0usize;
    for (section, ihdt) in ihdts.into_iter().enumerate() {
        // Story index per kind, in file order (bit order).
        let mut kinds: [Option<usize>; 6] = [None; 6];
        for (bit, slot) in kinds.iter_mut().enumerate() {
            if ihdt & (1 << bit) != 0 {
                *slot = Some(next);
                next += 1;
            }
        }
        for (k, footer, kind) in STORY_ORDER {
            let Some(i) = kinds[k] else {
                continue;
            };
            if !shown.shows(section, kind) {
                continue;
            }
            let (Some(&a), Some(&b)) = (cps.get(i), cps.get(i + 1)) else {
                continue;
            };
            let b = b.min(len);
            if a >= b {
                continue;
            }
            out.push(footer, story.paragraphs(cache, base + a, base + b));
        }
    }
    out.stories
}

/// Whether `data` is a flat Word for Windows 1.x / 2.0 file (#566): the
/// pre-Word-6 `wIdent` at byte 0, an `nFib` of that era, and a text start
/// (`fcMin`) inside the file.
pub(crate) fn is_word2(data: &[u8]) -> bool {
    matches!(u16_at(data, 0), Some(0xA59B | 0xA59C | 0xA5DB))
        && u16_at(data, 2).is_some_and(|n| (1..=63).contains(&n))
        && u32_at(data, 0x18).is_some_and(|fc_min| (fc_min as usize) < data.len())
}

/// Word for Windows 1.x / 2.0 (#566; module docs). The flat file's FIB:
/// `fcMin` 0x18, `fcMac` 0x1C, `ccpText` 0x34, and from 0x52 on 6-byte
/// (`fc` u32, `cb` u16) pairs — the CHPX bin table at 0xA0, the PAPX one at
/// 0xA6. Each bin table is a PLC of FCs and 16-bit page numbers; a page is a
/// 512-byte FKP: `crun` in its last byte, `crun + 1` FCs, then one byte per
/// run — the word offset of its PAPX / CHPX in the page (0: none), which
/// starts with its byte count. A PAPX is the style code, six fixed bytes,
/// then single-byte sprms; a CHPX starts with the character flags (bit 0
/// bold, bit 1 italic). Paragraph marks are `\r\n`, cell marks `\r\x07`,
/// the row end a `\r\x07` paragraph whose PAPX carries the table sprms.
fn convert_word2(name: &str, data: &[u8]) -> Result<DoclingDocument, ConversionError> {
    let flags = u16_at(data, 0x0A).unwrap_or(0);
    if flags & 0x0100 != 0 {
        return Err(crate::backend::offcrypto::encrypted("doc"));
    }
    if flags & 0x0004 != 0 {
        return Err(ConversionError::Parse(
            "doc: fast-saved (complex) Word 1.x/2.0 file — its text is in pieces this reader \
             does not follow; open it in Word and save without Fast Save"
                .into(),
        ));
    }
    let field = |o: usize, what: &str| {
        u32_at(data, o).map(|v| v as usize).ok_or_else(|| {
            ConversionError::Parse(format!(
                "doc: Word 2.0 FIB truncated — no {what} at {o:#x} ({} bytes)",
                data.len()
            ))
        })
    };
    let fc_min = field(0x18, "fcMin")?;
    let fc_mac = field(0x1C, "fcMac")?;
    let ccp_text = field(0x34, "ccpText")?;
    let end = fc_min.saturating_add(ccp_text).min(fc_mac).min(data.len());
    let text = data.get(fc_min..end).unwrap_or(&[]);
    // The bin tables; a FIB too short for them means no formatting at all.
    let plc = |o: usize| -> &[u8] {
        let (Some(fc), Some(cb)) = (u32_at(data, o), u16_at(data, o + 4)) else {
            return &[];
        };
        let (fc, cb) = (fc as usize, cb as usize);
        fc.checked_add(cb)
            .and_then(|e| data.get(fc..e))
            .unwrap_or(&[])
    };
    let chpx_plc = plc(0xA0);
    let papx_plc = plc(0xA6);
    let styles = word2_styles(data);

    let mut doc = DoclingDocument::new(name);
    doc.inline_run_items = true;
    let mut builder = NodeBuilder::new(ListTables::default());
    let mut para = ParaAccum::default();
    let mut i = 0usize;
    while i < text.len() {
        let fc = fc_min + i;
        let b = text[i];
        if b == 0x0D {
            // `\r\n`: a paragraph; `\r\x07`: a cell (or the row end — the
            // PAPX says which); a bare `\r`: a paragraph too.
            let next = text.get(i + 1).copied();
            i += if matches!(next, Some(0x0A | 0x07)) {
                2
            } else {
                1
            };
            let mut props = ParaProps::default();
            let papx = word2_fkp(data, papx_plc, fc as u64);
            // The PAPX opens with the paragraph's style code (`stc`); no PAPX
            // means the default style, `stc` 0 — Word 2.0's "Normal".
            props.istd = papx.and_then(|p| p.first()).copied().unwrap_or(0) as u16;
            if next == Some(0x07) {
                let (in_table, ttp) = papx.map(word2_table_flags).unwrap_or((true, false));
                props.in_table = in_table || !ttp;
                props.ttp = ttp;
            }
            let mark = if next == Some(0x07) { '\u{0007}' } else { '\r' };
            para.finish(mark, props, &styles, &mut builder, &mut doc);
            continue;
        }
        let fmt = word2_fkp(data, chpx_plc, fc as u64)
            .and_then(|chpx| chpx.first())
            .map_or(CharFmt::default(), |&flags| CharFmt {
                bold: flags & 0x01 != 0,
                italic: flags & 0x02 != 0,
                ..CharFmt::default()
            });
        para.push(cp1252(b), fmt);
        i += 1;
    }
    para.finish('\r', ParaProps::default(), &styles, &mut builder, &mut doc);
    builder.flush(&mut doc);
    Ok(doc)
}

/// Word 2.0's "Normal" is style code 0 — the default of a paragraph without
/// a PAPX — and the standard styles occupy 222..=255 (the name slots Word
/// fills in itself): 222 null, 242 footer, 243 header, 244/245 footnote
/// reference/text, **254 heading 1 down to 246 heading 9**, 255 normal
/// indent. (LibreOffice's `ww1` filter, `Ww1Style::ReadName`.)
const WORD2_STC_HEADING1: u8 = 254;
const WORD2_STC_HEADING9: u8 = 246;

/// The Word 2.0 stylesheet (`fcStshf` 0x5E / `cbStshf` 0x62 in the FIB) as
/// `stc → StyleDef`, 256 slots (#573). The STSH is `cstcStd`, then four
/// blocks each opening with its byte count: the names, the CHPXes, the
/// PAPXes (per style a count byte — 0xFF: slot unused, 0: defaults — then
/// the bytes), and the ESTCPs (`iMac`, then per style `stcNext`, `stcBase`).
/// Slot `stcp` of a block is style code `(stcp - cstcStd) & 255`, so the
/// standard styles come first. A standard heading is `sti` 1..=9 as in the
/// Word 97 STSH ([`parse_stsh`]), so [`NodeBuilder::paragraph`] renders it
/// at the same Markdown level the DOCX backend gives "heading N"; a user
/// style based on one (one hop, as the DOCX backend reads `basedOn`) is that
/// heading too. Everything else, and a missing or unreadable stylesheet, is
/// no style.
fn word2_styles(data: &[u8]) -> Vec<StyleDef> {
    let none = StyleDef::NONE;
    let heading_sti = |stc: u8| {
        (WORD2_STC_HEADING9..=WORD2_STC_HEADING1)
            .contains(&stc)
            .then(|| (255 - stc) as u16)
    };
    let mut styles = vec![none; 256];
    for (stc, def) in styles.iter_mut().enumerate() {
        if let Some(sti) = heading_sti(stc as u8) {
            def.sti = sti;
        }
    }
    // The based-on chain needs the ESTCP block, which follows three
    // variable blocks: walk them.
    let (Some(fc), Some(cb)) = (u32_at(data, 0x5E), u16_at(data, 0x62)) else {
        return styles;
    };
    let Some(stsh) = data.get(fc as usize..(fc as usize).saturating_add(cb as usize)) else {
        return styles;
    };
    let Some(cstc_std) = u16_at(stsh, 0) else {
        return styles;
    };
    let mut pos = 2usize;
    for _ in 0..3 {
        let Some(cb_block) = u16_at(stsh, pos) else {
            return styles;
        };
        pos = pos.saturating_add(cb_block.max(2) as usize);
    }
    let Some(imac) = u16_at(stsh, pos) else {
        return styles;
    };
    pos += 2;
    for stcp in 0..imac as usize {
        let stc = stcp.wrapping_sub(cstc_std as usize) & 255;
        let (Some(&_next), Some(&base)) = (stsh.get(pos), stsh.get(pos + 1)) else {
            break;
        };
        pos += 2;
        if styles[stc].sti == 0x0FFF && base as usize != stc {
            if let Some(sti) = heading_sti(base) {
                styles[stc].sti = sti;
            }
        }
    }
    styles
}

/// The PAPX / CHPX bytes (after their count byte) of the run holding `fc`,
/// through a Word 2.0 bin table and its FKP page; `None` when the run has no
/// property bytes (the defaults apply) or the structures are out of range.
fn word2_fkp<'a>(data: &'a [u8], plc: &[u8], fc: u64) -> Option<&'a [u8]> {
    let n = plc.len().checked_sub(4)? / 6;
    let pn = (0..n).find_map(|k| {
        let start = u32_at(plc, k * 4)? as u64;
        let end = u32_at(plc, (k + 1) * 4)? as u64;
        (start <= fc && fc < end).then(|| u16_at(plc, (n + 1) * 4 + k * 2))?
    })?;
    let page = data.get(pn as usize * 512..pn as usize * 512 + 512)?;
    let crun = *page.last()? as usize;
    let fcs_end = (crun + 1) * 4;
    let run = (0..crun).find(|&r| {
        let start = u32_at(page, r * 4).unwrap_or(u32::MAX) as u64;
        let end = u32_at(page, (r + 1) * 4).unwrap_or(0) as u64;
        start <= fc && fc < end
    })?;
    let bx = *page.get(fcs_end + run)? as usize;
    if bx == 0 {
        return None;
    }
    let cb = *page.get(bx * 2)? as usize;
    page.get(bx * 2 + 1..bx * 2 + 1 + cb)
}

/// `(in_table, row_end)` from a Word 2.0 PAPX: the style code, six fixed
/// bytes, then sprms. The cell paragraphs of the sample file carry the
/// operand-less `0x11`; the row-end paragraph `0x18 01 0x19 01` followed by
/// the table sprms (`0x94` = half the cell gap, 108 twips). Read as: `0x11`
/// and `0x18 n` put the paragraph in a table, `0x19 n` ends the row. The
/// scan stops at the first other sprm, whose operand size is not known
/// here — what matters comes first.
fn word2_table_flags(papx: &[u8]) -> (bool, bool) {
    let (mut in_table, mut ttp) = (false, false);
    let mut i = 7usize;
    while i < papx.len() {
        match papx[i] {
            0x11 => {
                in_table = true;
                i += 1;
            }
            0x18 => {
                in_table |= papx.get(i + 1).is_some_and(|&v| v != 0);
                i += 2;
            }
            0x19 => {
                ttp |= papx.get(i + 1).is_some_and(|&v| v != 0);
                i += 2;
            }
            _ => break,
        }
    }
    (in_table, ttp)
}

/// One piece-table entry: characters `cp_start..cp_end` live at byte offset
/// `fc` (already unmasked) — CP1252 bytes when `compressed`, else UTF-16LE.
struct Piece {
    cp_start: u64,
    cp_end: u64,
    fc: u64,
    compressed: bool,
}

/// The `i`-th character of a piece, or `None` past the end of `word`. A
/// character outside the BMP (an emoji) takes two CPs, each a surrogate:
/// `Err`, for [`Story::for_each_char`] to put together.
fn piece_char(word: &[u8], piece: &Piece, i: u64) -> Option<Result<char, u16>> {
    if piece.compressed {
        let o = usize::try_from(piece.fc.checked_add(i)?).ok()?;
        let b = *word.get(o)?;
        Some(Ok(cp1252(b)))
    } else {
        let byte_off = i.checked_mul(2).and_then(|d| piece.fc.checked_add(d))?;
        let o = usize::try_from(byte_off).ok()?;
        let u = u16_at(word, o)?;
        Some(char::from_u32(u as u32).ok_or(u))
    }
}

/// The byte offset (FC) of the `i`-th character of a piece.
fn piece_fc(piece: &Piece, i: u64) -> u64 {
    if piece.compressed {
        piece.fc + i
    } else {
        piece.fc + 2 * i
    }
}

/// Parse the CLX into pieces. The CLX is a run of `Prc` blocks (0x01, skipped)
/// followed by the `Pcdt` (0x02) holding the PlcPcd.
///
/// `word6`: a Word 6.0/95 CLX — `Some(unicode)` — whose PCD `fc` is a plain
/// byte offset (bit 30 carries no meaning there) to text that is 8-bit, or
/// UTF-16LE throughout when the FIB's `fExtChar` says so.
fn parse_piece_table(clx: &[u8], word_len: usize, word6: Option<bool>) -> Option<Vec<Piece>> {
    let max_total_cps = (word_len as u64).saturating_mul(2).max(1024);
    let mut pos = 0usize;
    loop {
        match clx.get(pos)? {
            0x01 => {
                let cb = u16_at(clx, pos + 1)? as usize;
                pos = pos.checked_add(3)?.checked_add(cb)?;
            }
            0x02 => {
                let lcb = u32_at(clx, pos + 1)? as usize;
                let data_start = pos.checked_add(5)?;
                let plc = clx.get(data_start..data_start.checked_add(lcb)?)?;
                // n pieces: (n+1) CPs (4 bytes) + n PCDs (8 bytes).
                let n = (lcb.checked_sub(4)?) / 12;
                let mut prev_cp_end = 0u64;
                let mut total_cps = 0u64;
                let mut pieces = Vec::with_capacity(n);
                for i in 0..n {
                    if total_cps >= max_total_cps {
                        break;
                    }
                    let cp_start = u32_at(plc, i * 4)? as u64;
                    let cp_end = u32_at(plc, (i + 1) * 4)? as u64;
                    if cp_end <= cp_start || cp_start < prev_cp_end {
                        continue;
                    }
                    let pcd = (n + 1) * 4 + i * 8;
                    let fc_raw = u32_at(plc, pcd + 2)?;
                    let compressed = match word6 {
                        Some(unicode) => !unicode,
                        None => fc_raw & 0x4000_0000 != 0,
                    };
                    let fc = if word6.is_some() {
                        fc_raw as u64
                    } else if compressed {
                        ((fc_raw & 0x3FFF_FFFF) / 2) as u64
                    } else {
                        fc_raw as u64
                    };
                    let unit = if compressed { 1usize } else { 2usize };
                    let avail = usize::try_from(fc)
                        .ok()
                        .map_or(0, |start| word_len.saturating_sub(start) / unit)
                        as u64;
                    let remaining = max_total_cps.saturating_sub(total_cps);
                    let span = (cp_end - cp_start).min(avail).min(remaining);
                    if span == 0 {
                        continue;
                    }
                    let clamped_end = cp_start.saturating_add(span);
                    total_cps += span;
                    prev_cp_end = clamped_end;
                    pieces.push(Piece {
                        cp_start,
                        cp_end: clamped_end,
                        fc,
                        compressed,
                    });
                }
                return Some(pieces);
            }
            _ => return None,
        }
    }
}

/// A Word 6/95 paragraph's autonumber (#700): `sprmPAnld`'s ANLD — the
/// number format (`nfc`: 0 arabic, 1/2 upper/lower roman, 3/4 upper/lower
/// letter; 0xFF, like Word 97's 0x17, a bullet), the start value, and the
/// text before and after the number (`rgchAnld`, `cxchTextBefore` +
/// `cxchTextAfter` 8-bit characters: `.` after a number, the bullet glyph
/// itself before nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Anld {
    nfc: u8,
    start: u16,
    before: String,
    after: String,
}

impl Anld {
    fn bullet(&self) -> bool {
        self.nfc == 0xFF || self.nfc == 0x17
    }

    /// The 52-byte ANLD ([MS-DOC] 2.9.3 / the Word 6 binary format).
    fn parse(anld: &[u8]) -> Option<Self> {
        if anld.len() < 52 {
            return None;
        }
        let (nfc, cb_before, cb_after) = (anld[0], anld[1] as usize, anld[2] as usize);
        let rgch = &anld[20..52];
        let text = |from: usize, to: usize| -> String {
            rgch.get(from..to.min(32))
                .unwrap_or(&[])
                .iter()
                .map(|&b| cp1252(b))
                .collect()
        };
        Some(Self {
            nfc,
            start: u16_at(anld, 10).unwrap_or(1),
            before: text(0, cb_before),
            after: text(cb_before, cb_before + cb_after),
        })
    }
}

/// Properties of one paragraph, read from its PAPX.
#[derive(Default, Clone)]
struct ParaProps {
    istd: u16,
    in_table: bool,
    ttp: bool,
    /// List-format reference (`sprmPIlfo`) set in this PAPX: non-zero → a
    /// numbered/bulleted list item, 0 → explicitly none. `None` = not set
    /// here; a paragraph then inherits its style's (#641), since a PAPX is
    /// the delta over the style's properties ([MS-DOC] 2.4.6.1).
    ilfo: Option<u16>,
    /// List nesting level (`sprmPIlvl`) set in this PAPX, 0-based; `None`
    /// inherits like `ilfo` and defaults to 0.
    ilvl: Option<u8>,
    /// Outline level (`sprmPOutLvl`, 0–8 = heading levels 1–9; 9 = body
    /// text). Read off *style* PAPX UPXes only — mirroring docling, which
    /// consults the style definition, never the paragraph's direct formatting.
    outline: Option<u8>,
    /// A Word 6/95 autonumber (`sprmPAnld`, #700) and its level
    /// (`sprmPNLvlAnm`: 1–9 an outline level, 10–12 a plain numbering,
    /// bullet or paused one).
    anld: Option<Anld>,
    anld_level: Option<u8>,
    /// A row end's cell boundaries (`rgdxaCenter` of `sprmTDefTable`, in
    /// twips): `itcMac + 1` edges for the row's `itcMac` cells.
    cell_bounds: Option<Vec<i16>>,
}

/// The cell boundaries of a `sprmTDefTable` operand that starts at its
/// 2-byte `cb`: `itcMac`, then `itcMac + 1` signed `rgdxaCenter` edges —
/// the same leading layout in Word 6/95 and Word 97.
fn tdef_cell_bounds(operand: &[u8]) -> Option<Vec<i16>> {
    let itc_mac = *operand.get(2)? as usize;
    let edges = operand.get(3..3 + 2 * (itc_mac + 1))?;
    Some(
        edges
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect(),
    )
}

/// The two binary layouts the FKP walks read (#640): Word 97+ ([MS-DOC])
/// and Word 6.0/95 (the pre-97 "Word 6.0 Binary File Format"), which
/// differ in three places only — a bin table's page numbers are 2 bytes
/// instead of 4, a PAPX FKP's `BX` is 7 bytes (offset + a 6-byte PHE)
/// instead of 13, and the sprms are single-byte opcodes with their own
/// numbering and operand sizes ([`word6_sprm_len`]). Everything else —
/// the 512-byte pages, `crun` in the last byte, the FC array, the
/// `istd`-first PAPX, the cell / row / paragraph marks, fields — is the
/// same, so one walker serves both.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DocFormat {
    Word97,
    Word6,
}

impl DocFormat {
    /// Bytes per page number in a `PlcfBte`.
    fn pn_size(self) -> usize {
        match self {
            DocFormat::Word97 => 4,
            DocFormat::Word6 => 2,
        }
    }
    /// Bytes per `BX` entry of a PAPX FKP.
    fn bx_size(self) -> usize {
        match self {
            DocFormat::Word97 => 13,
            DocFormat::Word6 => 7,
        }
    }
}

/// The FKP page number for `fc` from a bin table (`PlcfBtePapx` /
/// `PlcfBteChpx`: `n + 1` FCs, then `n` page numbers of the format's size).
fn bin_table_page(bte: &[u8], fc: u64, format: DocFormat) -> Option<u32> {
    let n = bte.len().checked_sub(4)? / (4 + format.pn_size());
    (0..n).find_map(|i| {
        let lo = u32_at(bte, i * 4).unwrap_or(u32::MAX) as u64;
        let hi = u32_at(bte, (i + 1) * 4).unwrap_or(0) as u64;
        if fc < lo || fc >= hi {
            return None;
        }
        let at = (n + 1) * 4 + i * format.pn_size();
        match format {
            DocFormat::Word97 => u32_at(bte, at),
            DocFormat::Word6 => u16_at(bte, at).map(u32::from),
        }
    })
}

/// Look up the PAPX for the paragraph containing byte offset `fc`:
/// PlcfBtePapx → FKP page (512 bytes in the WordDocument stream) → PapxInFkp.
fn paragraph_props(word: &[u8], bte: &[u8], data: &[u8], fc: u64, format: DocFormat) -> ParaProps {
    let mut props = ParaProps::default();
    let Some(pn) = bin_table_page(bte, fc, format) else {
        return props;
    };
    let page_off = (pn & 0x003F_FFFF) as usize * 512;
    let Some(page) = word.get(page_off..page_off + 512) else {
        return props;
    };
    let crun = page[511] as usize;
    let bx = format.bx_size();
    if crun == 0 || (crun + 1) * 4 + crun * bx > 511 {
        return props;
    }
    // rgfc[j] <= fc < rgfc[j+1] selects BxPap j.
    let mut run = None;
    for j in 0..crun {
        let lo = u32_at(page, j * 4).unwrap_or(u32::MAX) as u64;
        let hi = u32_at(page, (j + 1) * 4).unwrap_or(0) as u64;
        if fc >= lo && fc < hi {
            run = Some(j);
            break;
        }
    }
    let Some(j) = run else { return props };
    let b_offset = page[(crun + 1) * 4 + j * bx] as usize;
    if b_offset == 0 {
        return props; // default PAP
    }
    // PapxInFkp at word offset b_offset: cb, or 0 + cb'. Word 97's `cb`
    // counts itself (the grpprl is `2 * cb - 1` bytes); Word 6's counts the
    // grpprl's words alone (`2 * cb` bytes) — an `istd` + `sprmPFInTable`
    // PAPX is `cb` 2 there, and the shorter reading cut its last byte off.
    let mut o = b_offset * 2;
    let Some(&cb) = page.get(o) else { return props };
    let grpprl_len = if cb == 0 {
        o += 2;
        page.get(b_offset * 2 + 1).map(|&c| c as usize * 2)
    } else {
        o += 1;
        Some(match format {
            DocFormat::Word97 => cb as usize * 2 - 1,
            DocFormat::Word6 => cb as usize * 2,
        })
    };
    let Some(len) = grpprl_len else { return props };
    let Some(grpprl) = page.get(o..(o + len).min(512)) else {
        return props;
    };
    if grpprl.len() < 2 {
        return props;
    }
    props.istd = u16::from_le_bytes([grpprl[0], grpprl[1]]);
    match format {
        DocFormat::Word97 => apply_pap_sprms(&grpprl[2..], &mut props, data),
        DocFormat::Word6 => apply_word6_pap_sprms(&grpprl[2..], &mut props),
    }
    props
}

/// The operand size of a Word 6.0/95 sprm (the pre-97 single-byte opcodes,
/// "Word 6.0 Binary File Format" sprm table): `Some(n)` fixed, `None` for
/// an opcode this table does not know — the walk stops there, keeping what
/// it read, rather than desynchronising on a guessed width. Variable-length
/// sprms carry their byte count in the operand's first byte (`cb`), except
/// `sprmTDefTable10` (188) and `sprmTDefTable` (190), whose count is a
/// word. Verified against the FKPs of the #640 files: every PAPX / CHPX
/// grpprl walks to its end exactly (the regression fixtures assert it).
fn word6_sprm_len(op: u8, operand: &[u8]) -> Option<usize> {
    let var_byte = || operand.first().map(|&cb| 1 + cb as usize);
    let var_word = || u16_at(operand, 0).map(|cb| 2 + cb as usize);
    Some(match op {
        // PAP.
        2 => 2,
        3 => return var_byte(),
        4..=11 => 1,
        12 => return var_byte(),
        13 | 14 => 1,
        15 => return var_byte(),
        16..=19 => 2,
        20 => 4,
        21 | 22 => 2,
        23 => return var_byte(),
        24 | 25 => 1,
        26..=28 => 2,
        29 => 1,
        30..=36 => 2,
        37 => 1,
        38..=43 => 2,
        44 => 1,
        45..=49 => 2,
        50 | 51 => 1,
        52 => return var_byte(),
        53..=55 => 1,
        // CHP.
        65..=67 => 1,
        // sprmCPicLocation: a count byte (4) then `fcPic` (#832) — Word
        // writes `44 04 <fc>`, not the bare long the 6.0 table lists it as.
        68 => return var_byte(),
        69 => 2,
        70 => 4,
        71 => 1,
        72 => 2,
        73 => 3,
        74 => return var_byte(),
        75 => 1,
        80 => 2,
        81 | 82 => return var_byte(),
        83 => 0,
        85..=92 => 1,
        93 => 2,
        94 | 95 => 1,
        96 | 97 => 2,
        98 => 1,
        99 => 2,
        100..=102 => 1,
        103 => return var_byte(),
        104 => 1,
        105 | 106 => return var_byte(),
        107 => 2,
        108 => return var_byte(),
        109 | 110 => 2,
        111 => 1,
        117 | 118 => 1,
        // PIC.
        119 => 1,
        120 => return var_byte(),
        121..=124 => 2,
        // SEP.
        131 | 132 => 1,
        133 => return var_byte(),
        136 | 137 => 3,
        138 | 139 => 1,
        140 | 141 => 2,
        142 | 143 => 1,
        144 | 145 => 2,
        146 | 147 => 1,
        148 | 149 => 2,
        150..=153 => 1,
        154..=157 => 2,
        158 | 159 => 1,
        160 | 161 => 2,
        162 | 163 => 1,
        164..=171 => 2,
        // TAP.
        182..=184 => 2,
        185 | 186 => 1,
        187 => 12,
        188 => return var_word(),
        189 => 2,
        190 => return var_word(),
        191 => return var_byte(),
        192 => 4,
        193 => 5,
        194 => 4,
        195 => 2,
        196 => 4,
        197 | 198 => 2,
        199 => 5,
        200 => 4,
        _ => return None,
    })
}

/// Walk a Word 6/95 grpprl, handing each `(opcode, operand)` to `f` (the
/// operand includes a variable sprm's count bytes). Ends at the first
/// unknown opcode or truncated operand.
fn walk_word6_sprms(mut sprms: &[u8], mut f: impl FnMut(u8, &[u8])) {
    while let Some((&op, rest)) = sprms.split_first() {
        let Some(len) = word6_sprm_len(op, rest) else {
            return;
        };
        if rest.len() < len {
            return;
        }
        f(op, &rest[..len]);
        sprms = &rest[len..];
    }
}

/// Scan a Word 6/95 PAP grpprl for the sprms this backend reads: the style
/// (`sprmPIstd` 2, when a UPX repeats it), `sprmPFInTable` (24) and
/// `sprmPTtp` (25) — the table structure the flat reader lacked (#640) —
/// and the autonumber (`sprmPAnld` 12, a count byte then the ANLD;
/// `sprmPNLvlAnm` 13, #700).
fn apply_word6_pap_sprms(sprms: &[u8], props: &mut ParaProps) {
    walk_word6_sprms(sprms, |op, operand| match op {
        2 => props.istd = u16::from_le_bytes([operand[0], operand[1]]),
        12 => props.anld = Anld::parse(&operand[1..]),
        13 => props.anld_level = Some(operand[0]),
        24 => props.in_table = operand[0] != 0,
        25 => props.ttp = operand[0] != 0,
        // sprmTDefTable10 / sprmTDefTable: the row's cell boundaries.
        188 | 190 => props.cell_bounds = tdef_cell_bounds(operand),
        _ => {}
    });
}

/// A Word 6/95 autonumber's number in its format: arabic, roman
/// (`nfc` 1 / 2), letters (3 / 4); anything else prints arabic.
fn anld_number(nfc: u8, n: u64) -> String {
    match nfc {
        1 | 2 => {
            let mut n = n;
            let mut out = String::new();
            for (value, sym) in [
                (1000, "M"),
                (900, "CM"),
                (500, "D"),
                (400, "CD"),
                (100, "C"),
                (90, "XC"),
                (50, "L"),
                (40, "XL"),
                (10, "X"),
                (9, "IX"),
                (5, "V"),
                (4, "IV"),
                (1, "I"),
            ] {
                while n >= value {
                    out.push_str(sym);
                    n -= value;
                }
            }
            if nfc == 2 {
                out.to_ascii_lowercase()
            } else {
                out
            }
        }
        3 | 4 => {
            let mut n = n;
            let mut out = String::new();
            while n > 0 {
                let d = ((n - 1) % 26) as u8;
                out.insert(0, (b'A' + d) as char);
                n = (n - 1) / 26;
            }
            if nfc == 4 {
                out.to_ascii_lowercase()
            } else {
                out
            }
        }
        _ => n.to_string(),
    }
}

/// Scan a Word 6/95 CHP grpprl: bold (85) / italic (86) — operand 0 / 1
/// absolute, 0x80 / 0x81 relative to the paragraph style (resolved at the
/// paragraph's end, see [`CharFmt::bold_from_style`]) — the run's font
/// (`sprmCFtc` 93) and a picture anchor's PICF offset (`sprmCPicLocation`
/// 68, #832: the PICF sits in the WordDocument stream, a Word 6 file
/// having no Data stream).
fn apply_word6_chp_sprms(sprms: &[u8], fmt: &mut CharFmt) {
    walk_word6_sprms(sprms, |op, operand| match op {
        85 => match operand[0] {
            0x80 => fmt.bold_from_style = Some(false),
            0x81 => fmt.bold_from_style = Some(true),
            v => fmt.bold = v == 1,
        },
        86 => match operand[0] {
            0x80 => fmt.italic_from_style = Some(false),
            0x81 => fmt.italic_from_style = Some(true),
            v => fmt.italic = v == 1,
        },
        93 => fmt.ftc_ascii = Some(u16::from_le_bytes([operand[0], operand[1]])),
        // sprmCFVanish / sprmCIstd (#1348).
        92 => fmt.vanish = Some(operand[0]),
        80 => {
            if let Some(b) = operand.get(..2) {
                fmt.cistd = Some(u16::from_le_bytes([b[0], b[1]]));
            }
        }
        // sprmCFRMarkDel / sprmCFRMark (#851).
        65 => fmt.deleted = operand[0] == 1,
        66 => fmt.inserted = operand[0] == 1,
        68 => {
            if let Some(fc) = operand.get(1..5) {
                fmt.pic_fc = Some(u32::from_le_bytes([fc[0], fc[1], fc[2], fc[3]]));
            }
        }
        _ => {}
    });
}

/// Scan a PAP grpprl for the sprms this backend cares about. `data` is the
/// Data stream, for `sprmPHugePapx` (#825): a cell or row-end paragraph
/// whose grpprl outgrows its 512-byte FKP page (a `sprmTDefTable` of many
/// columns does it) keeps only `0x6646` in the page, whose operand is the
/// offset of a `PrcData` — `cbGrpprl` then the real sprms — in `Data`;
/// `0x6645` is the Word 97 spelling. Without following it the paragraph
/// lost `sprmPFInTable`, so one row's cells fell out of the table as text
/// and the rows around them became tables of their own. The nested grpprl
/// is read with no Data stream: one hop, a huge PAPX cannot point at
/// another.
fn apply_pap_sprms(mut sprms: &[u8], props: &mut ParaProps, data: &[u8]) {
    while sprms.len() >= 2 {
        let sprm = u16::from_le_bytes([sprms[0], sprms[1]]);
        sprms = &sprms[2..];
        let spra = sprm >> 13;
        let operand_len = match spra {
            0 | 1 => 1,
            2 | 4 | 5 => 2,
            3 => 4,
            7 => 3,
            // sprmTDefTable: a 16-bit `cb` counting the rest of the operand
            // plus one ([MS-DOC] TDefTableOperand).
            _ if sprm == 0xD608 => match sprms.get(..2) {
                Some(cb) => 1 + u16::from_le_bytes([cb[0], cb[1]]) as usize,
                None => return,
            },
            _ => {
                // Variable: first byte is the operand size.
                match sprms.first() {
                    Some(&cb) => 1 + cb as usize,
                    None => return,
                }
            }
        };
        if sprms.len() < operand_len {
            return;
        }
        match sprm {
            0x2416 => props.in_table = sprms[0] != 0, // sprmPFInTable
            0x2417 => props.ttp = sprms[0] != 0,      // sprmPFTtp
            0x460B => props.ilfo = Some(u16::from_le_bytes([sprms[0], sprms[1]])), // sprmPIlfo
            0x260A => props.ilvl = Some(sprms[0]),    // sprmPIlvl
            0x2640 => props.outline = Some(sprms[0]), // sprmPOutLvl
            0xD608 => props.cell_bounds = tdef_cell_bounds(&sprms[..operand_len]), // sprmTDefTable
            0x6645 | 0x6646 => {
                // sprmPHugePapx: the grpprl lives in the Data stream.
                let fc = u32::from_le_bytes([sprms[0], sprms[1], sprms[2], sprms[3]]) as usize;
                if let Some(cb) = u16_at(data, fc) {
                    if let Some(huge) = data.get(fc + 2..fc + 2 + cb as usize) {
                        apply_pap_sprms(huge, props, &[]);
                    }
                }
            }
            _ => {}
        }
        sprms = &sprms[operand_len..];
    }
}

/// One paragraph style's identity from the STSH: the built-in style id (`sti`
/// 1–9 are the Heading 1–9 styles, 62 is Title, 0x0FFE/0x0FFF user/none) and
/// the style's own outline level (`sprmPOutLvl` in its PAPX UPX, 0–8 for
/// heading levels 1–9) — OOXML/.doc's language-independent heading marker.
/// A LibreOffice-converted legacy document names its heading styles in the
/// document language with `sti` "user", so the outline level is the only
/// signal left (docling#3961 / #270).
///
/// The same UPX carries the style's *list* (#641): Word attaches a numbered
/// heading's list to the Heading style (`sprmPIlfo` + `sprmPIlvl` there,
/// the paragraphs holding only `istd`), as `w:numPr` in a `.docx` style
/// does; `base` is the STD's `istdBase`, through which both inherit.
#[derive(Clone)]
struct StyleDef {
    sti: u16,
    outline: Option<u8>,
    ilfo: Option<u16>,
    ilvl: Option<u8>,
    /// `istdBase`: the style this one is based on; 0x0FFF = none.
    base: u16,
    /// The style's own `sprmCFBold` / `sprmCFItalic` operand (Word 6/95,
    /// #640): 0 off, 1 on, 0x80 the base style's, 0x81 its opposite;
    /// `None` = not set (the base style's). A run's 0x81 toggles *this*.
    bold: Option<u8>,
    italic: Option<u8>,
    /// The style's own `sprmCFVanish` operand (#1348), the same encoding;
    /// read from a paragraph style's CHPX UPX and a character style's.
    vanish: Option<u8>,
    /// A Word 6/95 style's own font (`sprmCFtc`), whose character set its
    /// runs' text is in (#1518).
    ftc: Option<u16>,
    /// A Word 6/95 style's autonumber (#828): the `sprmPAnld` / `sprmPNLvlAnm`
    /// of its PAPX UPX — "List Bullet" and the like carry the list here,
    /// their paragraphs only the `istd`.
    anld: Option<Anld>,
    anld_level: Option<u8>,
}

impl StyleDef {
    const NONE: StyleDef = StyleDef {
        sti: 0x0FFF,
        outline: None,
        ilfo: None,
        ilvl: None,
        base: 0x0FFF,
        bold: None,
        italic: None,
        vanish: None,
        ftc: None,
        anld: None,
        anld_level: None,
    };
}

/// The autonumber paragraph style `istd` gives a Word 6/95 paragraph that
/// carries none of its own (#828): the first `sprmPAnld` up the based-on
/// chain, with the `sprmPNLvlAnm` of the same style. `resolve_numbering`
/// does this for Word 97's list references; Word 6 keeps the list in the
/// style's PAPX as the ANLD itself.
fn style_anld(stis: &[StyleDef], istd: u16) -> Option<(Anld, Option<u8>)> {
    let mut cur = istd;
    for _ in 0..MAX_STYLE_CHAIN {
        let style = stis.get(cur as usize)?;
        if let Some(anld) = &style.anld {
            return Some((anld.clone(), style.anld_level));
        }
        if style.base == 0x0FFF || style.base == cur {
            return None;
        }
        cur = style.base;
    }
    None
}

/// The font style `istd` or the nearest style it is based on sets (#1518).
fn style_font(stis: &[StyleDef], istd: u16) -> Option<u16> {
    let mut cur = istd;
    for _ in 0..MAX_STYLE_CHAIN {
        let style = stis.get(cur as usize)?;
        if style.ftc.is_some() || style.base == 0x0FFF || style.base == cur {
            return style.ftc;
        }
        cur = style.base;
    }
    None
}

/// Whether style `istd` is bold (or italic) once its based-on chain is
/// resolved — the value a run's "opposite of the style" operand (0x81)
/// flips against. The Word 97 reader never needed this: Word 97 writes
/// an absolute 1 for direct bold; Word 6/95 writes 0x81 on a run that
/// differs from its style, so a bold run in a plain style and a plain
/// run in a bold heading style carry the same byte (#640).
fn style_flag(stis: &[StyleDef], istd: u16, italic: bool) -> bool {
    let mut cur = Some(istd);
    let mut flip = false;
    for _ in 0..MAX_STYLE_CHAIN {
        let Some(style) = cur.and_then(|i| stis.get(i as usize)) else {
            break;
        };
        let operand = if italic { style.italic } else { style.bold };
        match operand {
            Some(0) => return flip,
            Some(1) => return !flip,
            Some(0x81) => flip = !flip,
            _ => {}
        }
        cur = (style.base != 0x0FFF && Some(style.base) != cur).then_some(style.base);
    }
    flip
}

/// Whether style `istd` or a based-on ancestor sets bold on — what the
/// `.docx` conversion docling reads a `.doc` through writes as a style's own
/// `w:rPr/w:b`, which the Word backend's `_get_format_from_run` climbs the
/// chain for (any ancestor's `font.bold` wins, as in
/// `docx::style_chain_bold`). A style's own operand is resolved against its
/// base ([`style_flag`]); a style without one says nothing. Only Word 6/95
/// stylesheets carry the operands ([`parse_stsh`]).
fn style_chain_bold(stis: &[StyleDef], istd: u16) -> bool {
    let mut cur = istd;
    for _ in 0..MAX_STYLE_CHAIN {
        let Some(style) = stis.get(cur as usize) else {
            return false;
        };
        if style.bold.is_some() && style_flag(stis, cur, false) {
            return true;
        }
        if style.base == 0x0FFF || style.base == cur {
            return false;
        }
        cur = style.base;
    }
    false
}

/// The Hidden a style's `basedOn` chain sets (#1348): the first style with
/// an absolute `sprmCFVanish` (0 / 1) wins, a 0x81 on the way toggles what
/// the ancestors set; `None` when no style on the chain says — python-docx's
/// `font.hidden` climb in docling's `_is_hidden_run`.
fn style_chain_hidden(stis: &[StyleDef], istd: u16) -> Option<bool> {
    let mut cur = istd;
    let mut flip = false;
    let mut said = false;
    for _ in 0..MAX_STYLE_CHAIN {
        let Some(style) = stis.get(cur as usize) else {
            break;
        };
        match style.vanish {
            Some(0) => return Some(flip),
            Some(1) => return Some(!flip),
            Some(0x81) => {
                flip = !flip;
                said = true;
            }
            _ => {}
        }
        if style.base == 0x0FFF || style.base == cur {
            break;
        }
        cur = style.base;
    }
    said.then_some(flip)
}

/// A run's Hidden as far as the run itself can tell (#1348): its own
/// `sprmCFVanish`, else its character style's chain. 0x80 defers to the
/// style; 0x81 is the opposite of the character style's (off when it says
/// nothing). `None` leaves it to the paragraph style.
fn resolve_run_hidden(stis: &[StyleDef], vanish: Option<u8>, cistd: Option<u16>) -> Option<bool> {
    let style = cistd.and_then(|i| style_chain_hidden(stis, i));
    match vanish {
        Some(0) => Some(false),
        Some(1) => Some(true),
        Some(0x81) => Some(!style.unwrap_or(false)),
        _ => style,
    }
}

/// Ancestors a based-on walk follows before giving up on a malformed or
/// cyclic chain — the DOCX backend's `MAX_STYLE_INHERITANCE_DEPTH`.
const MAX_STYLE_CHAIN: usize = 10;

/// The style sheet as the heading rules read it: with
/// `use_outline_level_for_headings` off (docling#4480) every style's outline
/// level is dropped, so only a heading or Title style — by `sti`, through
/// the based-on chain — makes a heading, as the DOCX backend reads it then;
/// the outline level is read for nothing else.
fn style_outlines(mut stis: Vec<StyleDef>, on: bool) -> Vec<StyleDef> {
    if !on {
        for style in &mut stis {
            style.outline = None;
        }
    }
    stis
}

/// The heading level (docling's Markdown level) paragraph style `istd`
/// gives, or `None` for body text. Mirrors the DOCX backend: Title (`sti`
/// 62) is level 1, "heading N" level N + 1, and a style that is neither can
/// still be a heading through its outline level (docling#3961 / #270 —
/// LibreOffice-converted legacy documents carry localized user styles,
/// "Επικεφαλίδα 2", whose only heading marker is `sprmPOutLvl`): 0–8 are
/// heading levels 1–9. A style saying none of this is asked about its
/// based-on chain (#824): a corporate "SectionTitleL1" based on Heading 1
/// — the `w:basedOn` the `.docx` twin carries, which that backend's style
/// chain reads — is a heading, through as many hops as the chain has
/// (`MAX_STYLE_CHAIN` bounds a cyclic one). Outline level 9 is Word's
/// explicit "body text" and ends the walk: a style that opts out of the
/// outline is not a heading whatever it is based on.
fn style_heading_level(stis: &[StyleDef], istd: u16) -> Option<u8> {
    // (With `use_outline_level_for_headings` off the styles reach here
    // without their outline levels — [`style_outlines`].)
    let mut cur = istd;
    for _ in 0..MAX_STYLE_CHAIN {
        let style = stis.get(cur as usize)?;
        if style.sti == 62 {
            return Some(1);
        }
        if (1..=9).contains(&style.sti) {
            return Some(style.sti as u8 + 1);
        }
        match style.outline {
            Some(l) if l <= 8 => return Some(l + 2),
            Some(_) => return None,
            None => {}
        }
        if style.base == 0x0FFF || style.base == cur {
            return None;
        }
        cur = style.base;
    }
    None
}

/// The effective list reference of a paragraph, `(ilfo, ilvl)` — `None` when
/// it is in no list. The paragraph's own sprms win (an explicit `sprmPIlfo`
/// of 0 is "no list", like a `.docx` paragraph's `numId` 0); what the PAPX
/// leaves unset comes from the style, then its based-on chain, with `ilfo`
/// and `ilvl` inherited *independently* — the DOCX backend's
/// `style_numbering` (docling#3917), and what Word's own stock styles
/// need: "heading 2" may carry only its level and take the list from
/// "heading 1" (#641).
fn resolve_numbering(props: &ParaProps, stis: &[StyleDef]) -> Option<(u16, u8)> {
    let (mut ilfo, mut ilvl) = (props.ilfo, props.ilvl);
    let mut cur = Some(props.istd);
    let mut depth = 0;
    while let Some(istd) = cur {
        if (ilfo.is_some() && ilvl.is_some()) || depth >= MAX_STYLE_CHAIN {
            break;
        }
        let Some(style) = stis.get(istd as usize) else {
            break;
        };
        if ilfo.is_none() {
            ilfo = style.ilfo;
        }
        if ilvl.is_none() {
            ilvl = style.ilvl;
        }
        cur = (style.base != 0x0FFF && style.base != istd).then_some(style.base);
        depth += 1;
    }
    match ilfo? {
        0 => None,
        ilfo => Some((ilfo, ilvl.unwrap_or(0))),
    }
}

/// Whether a list level's number format (`nfc`, [MS-OSHARED] 2.2.1.3
/// `MSONFC`) prints a number a heading should carry — docling's
/// `_VISIBLE_NUMBERING_FORMATS` by its OOXML names (`_is_numbered_heading`,
/// docling#3760): decimal and roman/letter forms, `decimalZero`, and the
/// East Asian counting formats; a bullet (0x17), "none" (0xFF — Word's
/// invisible numbering that keeps a heading in the outline) and the spelled
/// out ordinal/cardinal words leave the heading text as is.
fn nfc_numbers_heading(nfc: u8) -> bool {
    matches!(
        nfc,
        0x00..=0x04 // arabic, upper/lower roman, upper/lower letter
            | 0x16 // decimalZero
            | 0x0A // ideographDigital
            | 0x0B // japaneseCounting
            | 0x0E // decimalFullWidth
            | 0x12 // decimalEnclosedCircle
            | 0x1E // ideographZodiac
            | 0x25 // chineseCounting
            | 0x26 // chineseLegalSimplified
            | 0x27 // chineseCountingThousand
    )
}

/// Parse the STSH into `istd → StyleDef`. A Word 6/95 stylesheet (#640)
/// has the same STSHI / STD framing; its style names are 8-bit Pascal
/// strings (a count byte, the characters, a null) instead of the
/// 2-byte-counted UTF-16 ones, and its UPX sprms are the pre-97 opcodes —
/// which carry no outline level or list reference, so only the built-in
/// `sti` identifies a heading there.
fn parse_stsh(stsh: &[u8], format: DocFormat) -> Vec<StyleDef> {
    let none = StyleDef::NONE;
    let Some(cb_stshi) = u16_at(stsh, 0) else {
        return Vec::new();
    };
    let Some(cstd) = u16_at(stsh, 2) else {
        return Vec::new();
    };
    // STSHI: cstd, then cbSTDBaseInFile — the size of each STD's fixed part,
    // which is where the style name (and after it, the UPX array) starts.
    let cb_std_base = u16_at(stsh, 4).unwrap_or(10) as usize;
    let mut styles = Vec::with_capacity(cstd as usize);
    let mut pos = 2 + cb_stshi as usize;
    for _ in 0..cstd {
        let Some(cb_std) = u16_at(stsh, pos) else {
            break;
        };
        pos += 2;
        // Empty slot: cbStd == 0.
        let mut def = none.clone();
        if cb_std >= 2 {
            let std = stsh.get(pos..pos + cb_std as usize).unwrap_or(&[]);
            def.sti = u16_at(std, 0).map(|w| w & 0x0FFF).unwrap_or(0x0FFF);
            // STDF word 2: `sgc` in the low nibble, `istdBase` above it.
            let sgc = u16_at(std, 2).map(|w| w & 0x0F).unwrap_or(0);
            def.base = u16_at(std, 2).map(|w| w >> 4).unwrap_or(0x0FFF);
            // Paragraph styles (sgc 1) carry a PAPX UPX first: after the
            // fixed STDF part comes the 2-byte-counted UTF-16 name (plus its
            // null), then the 2-byte-aligned UPX array — UPX[0] is `istd +
            // grpprl`, the same sprm stream the paragraph walker reads.
            // A character style (sgc 2) has its CHPX UPX alone; a paragraph
            // style's CHPX is its UPX[1] — the style's Hidden (#1348).
            if sgc == 2 && format == DocFormat::Word97 {
                if let Some(cch) = u16_at(std, cb_std_base) {
                    let mut upx = cb_std_base + 2 + (cch as usize + 1) * 2;
                    upx += upx & 1;
                    if let Some(cb_upx) = u16_at(std, upx) {
                        let g = std.get(upx + 2..upx + 2 + cb_upx as usize).unwrap_or(&[]);
                        let mut chp = CharFmt::default();
                        apply_chp_sprms(g, &mut chp);
                        def.vanish = chp.vanish;
                    }
                }
            }
            // Word 6's, for its font (#1518): the CHPX UPX right after the
            // 8-bit name and its null.
            if sgc == 2 && format == DocFormat::Word6 {
                if let Some(&cch) = std.get(cb_std_base) {
                    let name_end = cb_std_base + 1 + cch as usize + 1;
                    let upx = name_end + (name_end & 1);
                    if let Some(cb_upx) = u16_at(std, upx) {
                        let g = std.get(upx + 2..upx + 2 + cb_upx as usize).unwrap_or(&[]);
                        walk_word6_sprms(g, |op, operand| {
                            if op == 93 {
                                def.ftc = u16_at(operand, 0);
                            }
                        });
                    }
                }
            }
            if sgc == 1 {
                match format {
                    DocFormat::Word97 => {
                        if let Some(cch) = u16_at(std, cb_std_base) {
                            let mut upx = cb_std_base + 2 + (cch as usize + 1) * 2;
                            upx += upx & 1;
                            if let Some(cb_upx) = u16_at(std, upx) {
                                let g = std.get(upx + 2..upx + 2 + cb_upx as usize).unwrap_or(&[]);
                                if g.len() >= 2 {
                                    let mut props = ParaProps::default();
                                    apply_pap_sprms(&g[2..], &mut props, &[]);
                                    def.outline = props.outline;
                                    def.ilfo = props.ilfo;
                                    def.ilvl = props.ilvl;
                                }
                                let mut chpx = upx + 2 + cb_upx as usize;
                                chpx += chpx & 1;
                                if let Some(cb_chpx) = u16_at(std, chpx) {
                                    let g = std
                                        .get(chpx + 2..chpx + 2 + cb_chpx as usize)
                                        .unwrap_or(&[]);
                                    let mut chp = CharFmt::default();
                                    apply_chp_sprms(g, &mut chp);
                                    def.vanish = chp.vanish;
                                }
                            }
                        }
                    }
                    // Word 6: an 8-bit Pascal name, then UPX[0] (PAPX) —
                    // the style's autonumber, #828 — and UPX[1] (CHPX), the
                    // style's bold / italic operands.
                    DocFormat::Word6 => {
                        if let Some(&cch) = std.get(cb_std_base) {
                            // The name's terminating null, then 2-byte
                            // alignment, locate UPX[0] (Word's layout). A
                            // writer that drops the null — the #828
                            // reproducer's generator — puts UPX[0] right
                            // after the name; the layout whose UPX[0]
                            // opens with this style's own `istd` is the one.
                            let name_end = cb_std_base + 1 + cch as usize;
                            let istd = styles.len() as u16;
                            let upx = [name_end + 1, name_end]
                                .into_iter()
                                .map(|o| o + (o & 1))
                                .find(|&o| {
                                    u16_at(std, o).is_some_and(|cb| {
                                        cb >= 2
                                            && o + 2 + cb as usize <= std.len()
                                            && u16_at(std, o + 2) == Some(istd)
                                    })
                                })
                                .unwrap_or(name_end + 1 + ((name_end + 1) & 1));
                            if let Some(cb_upx0) = u16_at(std, upx) {
                                let g = std.get(upx + 2..upx + 2 + cb_upx0 as usize).unwrap_or(&[]);
                                if g.len() >= 2 {
                                    let mut props = ParaProps::default();
                                    apply_word6_pap_sprms(&g[2..], &mut props);
                                    def.anld = props.anld;
                                    def.anld_level = props.anld_level;
                                }
                                let mut chpx = upx + 2 + cb_upx0 as usize;
                                chpx += chpx & 1;
                                if let Some(cb_upx1) = u16_at(std, chpx) {
                                    let g = std
                                        .get(chpx + 2..chpx + 2 + cb_upx1 as usize)
                                        .unwrap_or(&[]);
                                    walk_word6_sprms(g, |op, operand| match op {
                                        85 => def.bold = Some(operand[0]),
                                        86 => def.italic = Some(operand[0]),
                                        92 => def.vanish = Some(operand[0]),
                                        93 => def.ftc = u16_at(operand, 0),
                                        _ => {}
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        styles.push(def);
        pos += cb_std as usize;
        // LPStd entries are 2-byte aligned.
        pos += pos & 1;
    }
    styles
}

/// Character formatting of one run (the subset the Markdown output shows),
/// plus the picture-data offset when the run is a picture anchor.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct CharFmt {
    bold: bool,
    italic: bool,
    /// `sprmCFRMark` / `sprmCFRMarkDel` (#851): the run is a tracked
    /// insertion / deletion.
    inserted: bool,
    deleted: bool,
    /// The run is a `HYPERLINK` field's result (#852): an index into the
    /// paragraph's [`ParaAccum::links`]. Set as the character is kept, not
    /// by the CHPX.
    link: Option<u16>,
    /// Word 6/95 (#640): the run's bold / italic is the *opposite of its
    /// paragraph style's* (operand 0x81) or the style's own (0x80) —
    /// resolved against the style when the paragraph ends
    /// ([`ParaAccum::finish`]); `bold` / `italic` hold nothing until then.
    bold_from_style: Option<bool>,
    italic_from_style: Option<bool>,
    /// `sprmCPicLocation`: offset of the run's PICF in the Data stream (the
    /// run's `0x01` character is an inline-picture anchor).
    pic_fc: Option<u32>,
    /// `sprmCRgFtc0` / `sprmCRgFtc2`: the run's font (an index into the
    /// font table) for ASCII characters and for the "other" ones — the
    /// 0x80–0xFF byte codes and their PUA images (#588). `None` = the style's.
    ftc_ascii: Option<u16>,
    ftc_other: Option<u16>,
    /// `sprmCSymbol`: `(ftc, xchar)` — the font and glyph code the run's
    /// `0x28` placeholder stands for (an inserted symbol, Insert ▸ Symbol).
    /// Word also sets `sprmCFSpec` on such a run, but not in every CHPX of
    /// a document that shares them, so the placeholder alone is the cue.
    symbol: Option<(u16, u16)>,
    /// `sprmCFVanish` (#1348): the run's own Hidden operand — 0 off, 1 on,
    /// 0x80 the style's, 0x81 its opposite; `None` = not set.
    vanish: Option<u8>,
    /// `sprmCIstd`: the run's character style, whose `basedOn` chain may
    /// set Hidden (#1348).
    cistd: Option<u16>,
    /// The run is Hidden (#1348) by its own operand or its character
    /// style — settled as the character is kept ([`resolve_run_hidden`]);
    /// `None` = neither says, the paragraph style decides at its end.
    hidden: Option<bool>,
}

/// FC → [`CharFmt`] through the PlcfBteChpx and CHPX FKPs, memoizing the last
/// run's FC range — consecutive characters nearly always share a run, so the
/// per-character lookup is amortized to a range check.
#[derive(Default)]
struct ChpxCache {
    lo: u64,
    hi: u64,
    fmt: CharFmt,
}

impl ChpxCache {
    fn props(&mut self, word: &[u8], btec: &[u8], fc: u64, format: DocFormat) -> CharFmt {
        if fc >= self.lo && fc < self.hi {
            return self.fmt;
        }
        let (fmt, lo, hi) = char_props(word, btec, fc, format);
        self.lo = lo;
        self.hi = hi;
        self.fmt = fmt;
        fmt
    }
}

/// Look up the CHPX for the character at `fc`: PlcfBteChpx → CHPX FKP page →
/// grpprl scan for `sprmCFBold`/`sprmCFItalic`. Returns the format and the FC
/// range it covers (for the cache).
fn char_props(word: &[u8], btec: &[u8], fc: u64, format: DocFormat) -> (CharFmt, u64, u64) {
    let fmt = CharFmt::default();
    let Some(pn) = bin_table_page(btec, fc, format) else {
        return (fmt, fc, fc + 1);
    };
    let page_off = (pn & 0x003F_FFFF) as usize * 512;
    let Some(page) = word.get(page_off..page_off + 512) else {
        return (fmt, fc, fc + 1);
    };
    let crun = page[511] as usize;
    if crun == 0 || (crun + 1) * 4 + crun > 511 {
        return (fmt, fc, fc + 1);
    }
    for j in 0..crun {
        let lo = u32_at(page, j * 4).unwrap_or(u32::MAX) as u64;
        let hi = u32_at(page, (j + 1) * 4).unwrap_or(0) as u64;
        if fc < lo || fc >= hi {
            continue;
        }
        // rgb: crun 1-byte word offsets after the FC array; 0 → no CHPX.
        let b = page[(crun + 1) * 4 + j] as usize;
        let mut out = CharFmt::default();
        if b != 0 {
            if let Some(&cb) = page.get(b * 2) {
                if let Some(grpprl) = page.get(b * 2 + 1..(b * 2 + 1 + cb as usize).min(512)) {
                    match format {
                        DocFormat::Word97 => apply_chp_sprms(grpprl, &mut out),
                        DocFormat::Word6 => apply_word6_chp_sprms(grpprl, &mut out),
                    }
                }
            }
        }
        return (out, lo, hi);
    }
    (fmt, fc, fc + 1)
}

/// Scan a CHP grpprl for bold/italic. Operand 1 = on, 0x81 = "opposite of the
/// style" — treated as on (the styles the Markdown output cares about are not
/// themselves bold/italic).
fn apply_chp_sprms(mut sprms: &[u8], fmt: &mut CharFmt) {
    while sprms.len() >= 2 {
        let sprm = u16::from_le_bytes([sprms[0], sprms[1]]);
        sprms = &sprms[2..];
        let operand_len = match sprm >> 13 {
            0 | 1 => 1,
            2 | 4 | 5 => 2,
            3 => 4,
            7 => 3,
            _ => match sprms.first() {
                Some(&cb) => 1 + cb as usize,
                None => return,
            },
        };
        if sprms.len() < operand_len {
            return;
        }
        match sprm {
            0x0835 => fmt.bold = sprms[0] == 1 || sprms[0] == 0x81, // sprmCFBold
            0x0836 => fmt.italic = sprms[0] == 1 || sprms[0] == 0x81, // sprmCFItalic
            0x0800 => fmt.deleted = sprms[0] == 1,                  // sprmCFRMarkDel
            0x0801 => fmt.inserted = sprms[0] == 1,                 // sprmCFRMark
            0x083C => fmt.vanish = Some(sprms[0]),                  // sprmCFVanish
            0x4A30 => fmt.cistd = Some(u16::from_le_bytes([sprms[0], sprms[1]])), // sprmCIstd
            0x4A4F => fmt.ftc_ascii = Some(u16::from_le_bytes([sprms[0], sprms[1]])), // sprmCRgFtc0
            0x4A51 => fmt.ftc_other = Some(u16::from_le_bytes([sprms[0], sprms[1]])), // sprmCRgFtc2
            // sprmCSymbol: the font and the glyph code of an inserted symbol.
            0x6A09 => {
                fmt.symbol = Some((
                    u16::from_le_bytes([sprms[0], sprms[1]]),
                    u16::from_le_bytes([sprms[2], sprms[3]]),
                ))
            }
            // sprmCPicLocation: PICF offset in the Data stream.
            0x6A03 => {
                fmt.pic_fc = Some(u32::from_le_bytes([sprms[0], sprms[1], sprms[2], sprms[3]]))
            }
            _ => {}
        }
        sprms = &sprms[operand_len..];
    }
}

/// Decode an inline picture: PICF at `pic_fc` in the Data stream — a header
/// of `cbHeader` bytes (with the total size in `lcb`), then the OfficeArt
/// record tree holding the BLIP. `MM_SHAPEFILE` (0x66) interposes a
/// length-prefixed picture name.
fn inline_picture(data: &[u8], pic_fc: u32) -> Option<PictureImage> {
    let base = pic_fc as usize;
    let lcb = u32::from_le_bytes(data.get(base..base + 4)?.try_into().ok()?) as usize;
    let cb_header = u16::from_le_bytes(data.get(base + 4..base + 6)?.try_into().ok()?) as usize;
    let mm = u16::from_le_bytes(data.get(base + 6..base + 8)?.try_into().ok()?);
    let mut start = base + cb_header;
    if mm == 0x0066 {
        // MM_SHAPEFILE: cchPicName + name precede the OfficeArt data.
        let cch = *data.get(start)? as usize;
        start += 1 + cch;
    }
    let body = data.get(start..base + lcb.max(cb_header))?;
    officeart::first_blip(body, 0).or_else(|| {
        // No OfficeArt in the PICF: Word 6/95 (and a Word 97 file keeping
        // one) stores the metafile bits themselves after the header (#832
        // — `mm` 8, MM_ANISOTROPIC). `dxaGoal` / `dyaGoal` (twips) size a
        // WMF whose placeable header is absent.
        let twips = |at: usize| {
            u16::from_le_bytes([data[base + at], data[base + at + 1]]) as f64 / 1440.0 * 96.0
        };
        let hint = (cb_header >= 32).then(|| (twips(28), twips(30)));
        let hint = hint.filter(|(w, h)| *w > 0.0 && *h > 0.0);
        (super::metafile::is_wmf(body) || super::metafile::is_emf(body))
            .then(|| super::metafile::render(body, hint))
            .flatten()
    })
}

/// The strings of an STTB ([MS-DOC] 2.9.258): `0xFFFF` marks an extended
/// table of UTF-16 strings with 2-byte counts, else the strings are 8-bit
/// with 1-byte counts; `cbExtra` bytes follow each. `SttbfBkmk` (#852) is
/// one: the bookmark names, in `PlcfBkf` order.
fn parse_sttb_strings(sttb: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(first) = u16_at(sttb, 0) else {
        return out;
    };
    let (extended, c_data, mut pos) = if first == 0xFFFF {
        (true, u16_at(sttb, 2).unwrap_or(0) as usize, 6)
    } else {
        (false, first as usize, 4)
    };
    let cb_extra = u16_at(sttb, pos - 2).unwrap_or(0) as usize;
    for _ in 0..c_data {
        let s = if extended {
            let Some(cch) = u16_at(sttb, pos) else { break };
            let units: Vec<u16> = (0..cch as usize)
                .filter_map(|i| u16_at(sttb, pos + 2 + i * 2))
                .collect();
            pos += 2 + cch as usize * 2;
            String::from_utf16_lossy(&units)
        } else {
            let Some(&cb) = sttb.get(pos) else { break };
            let s: String = sttb
                .get(pos + 1..pos + 1 + cb as usize)
                .unwrap_or(&[])
                .iter()
                .map(|&b| cp1252(b))
                .collect();
            pos += 1 + cb as usize;
            s
        };
        out.push(s);
        pos += cb_extra;
    }
    out
}

/// The start CP of each bookmark (#852): `PlcfBkf` ([MS-DOC] 2.8.6) is
/// `n + 1` CPs then `n` 4-byte `BKF`s, so `n = (len - 4) / 8`.
fn parse_plcf_bkf_starts(plc: &[u8]) -> Vec<u64> {
    let n = plc.len().saturating_sub(4) / 8;
    (0..n)
        .filter_map(|i| u32_at(plc, i * 4).map(u64::from))
        .collect()
}

/// The font table ([MS-DOC] 2.9.272 `SttbfFfn`, #588): an STTB whose
/// strings are `FFN` records — `cData` entries, each led by its byte count,
/// which is the FFN's own `cbFfnM1`; the 39 bytes of metrics that follow
/// (flags, `wWeight`, `chs`, `ixchSzAlt`, `panose`, `fs`) precede the
/// null-terminated UTF-16 face name (`xszFfn`). Names by `ftc`, the index
/// the character sprms use; an unreadable table is empty (the text then
/// prints as before).
fn parse_sttbf_ffn(sttb: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let Some(&c_data) = u16_at(sttb, 0).as_ref() else {
        return names;
    };
    // An extended STTB (`0xFFFF` marker) is not how Word writes this table,
    // but read its header the same way rather than mis-parse it.
    let (c_data, mut pos) = if c_data == 0xFFFF {
        (u16_at(sttb, 2).unwrap_or(0) as usize, 6)
    } else {
        (c_data as usize, 4)
    };
    let cb_extra = u16_at(sttb, pos - 2).unwrap_or(0) as usize;
    for _ in 0..c_data {
        let Some(&cch) = sttb.get(pos) else { break };
        let Some(ffn) = sttb.get(pos + 1..pos + 1 + cch as usize) else {
            break;
        };
        let name: String = ffn
            .get(39..)
            .unwrap_or(&[])
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .map(|u| char::from_u32(u as u32).unwrap_or('\u{FFFD}'))
            .collect();
        names.push(name);
        pos += 1 + cch as usize + cb_extra;
    }
    names
}

/// How a Word 6/95 font's text reads (#1518), by the character set (`chs`)
/// of its FFN.
enum FontPage {
    /// ANSI or default: a set of no particular script, which leaves the
    /// text to the style's font.
    Ansi,
    /// The code page of one script.
    Page(Box<CharsetPage>),
    /// Windows-1252 whatever the style says: a symbol font's glyph codes,
    /// and the East Asian sets — two bytes a character, which Word's
    /// editions for them write as UTF-16 (`fExtChar`) instead; Western
    /// files name such fonts too.
    Fixed,
}

impl FontPage {
    fn of(chs: u8) -> Self {
        if chs < 2 {
            return Self::Ansi;
        }
        super::rtf::charset_code_page(chs.into())
            .filter(|cp| !matches!(cp, 932 | 936 | 949 | 950))
            .and_then(super::msg::code_page_encoding)
            .map_or(Self::Fixed, |encoding| {
                Self::Page(Box::new(CharsetPage::of(encoding)))
            })
    }
}

/// The upper half of a single-byte code page.
struct CharsetPage([char; 128]);

impl CharsetPage {
    fn of(encoding: &'static encoding_rs::Encoding) -> Self {
        Self(std::array::from_fn(|i| {
            let byte = [0x80 + i as u8];
            let (text, _) = encoding.decode_without_bom_handling(&byte);
            // A code the page leaves out stays what it was.
            text.chars()
                .next()
                .filter(|&c| c != '\u{FFFD}')
                .unwrap_or_else(|| cp1252(byte[0]))
        }))
    }

    fn decode(&self, b: u8) -> char {
        match b.checked_sub(0x80) {
            Some(i) => self.0[i as usize],
            None => b as char,
        }
    }
}

/// The code page of each font of a Word 6/95 font table (#1518): its byte
/// count, then `FFN`s — the bytes that follow the first, `prq` / `ff`,
/// `wWeight`, `chs` (byte 4), `ixchSzAlt`, then the 8-bit names. Empty
/// when no font names a page, so Western text is not looked at again.
fn word6_font_pages(sttb: &[u8]) -> Vec<FontPage> {
    let mut pages = Vec::new();
    let mut rest = sttb.get(2..).unwrap_or(&[]);
    while let Some((&cb, ffn)) = rest.split_first() {
        let Some(ffn) = ffn.get(..cb as usize) else {
            break;
        };
        pages.push(ffn.get(3).map_or(FontPage::Ansi, |&chs| FontPage::of(chs)));
        rest = &rest[1 + cb as usize..];
    }
    if !pages.iter().any(|p| matches!(p, FontPage::Page(_))) {
        pages.clear();
    }
    pages
}

/// Parse the PlcfSpa: floating-shape anchors as `(anchor CP, spid)`.
fn parse_plcf_spa(plc: &[u8]) -> Vec<(u64, u32)> {
    // PLC with 26-byte SPA data: n = (lcb - 4) / 30.
    let Some(n) = plc.len().checked_sub(4).map(|l| l / 30) else {
        return Vec::new();
    };
    (0..n)
        .filter_map(|i| {
            let cp = u32_at(plc, i * 4)? as u64;
            let spid = u32_at(plc, (n + 1) * 4 + i * 26)?;
            Some((cp, spid))
        })
        .collect()
}

/// The spid anchored exactly at `cp`, if any.
fn spa_shape_at(spa: &[(u64, u32)], cp: u64) -> Option<u32> {
    spa.iter()
        .find(|(acp, _)| *acp == cp)
        .map(|(_, spid)| *spid)
}

/// The document's OfficeArt drawing tables: shape id → BLIP index (`pib`),
/// and the BLIP store — each entry either embeds its BLIP record or points
/// at one in the WordDocument (delay) stream via `foDelay`.
#[derive(Default)]
struct Drawings {
    /// spid → 1-based pib.
    shape_pib: std::collections::HashMap<u32, u32>,
    /// Group-frame spid → member spids (an anchored group shows every
    /// member's picture).
    groups: std::collections::HashMap<u32, Vec<u32>>,
    /// BStore order: decoded pictures (delay-stream ones resolved eagerly).
    blips: Vec<Option<PictureImage>>,
}

impl Drawings {
    fn parse(dgg: &[u8], delay_stream: &[u8]) -> Self {
        let mut out = Self {
            shape_pib: std::collections::HashMap::new(),
            groups: std::collections::HashMap::new(),
            blips: Vec::new(),
        };
        // The OfficeArtContent in a Word file is NOT a plain record stream:
        // each per-drawing DgContainer is preceded by a raw byte
        // (OfficeArtWordDrawing.dgglbl), which would desynchronize a straight
        // record walk. Parse top-level records with a resync: a position that
        // doesn't hold a well-formed OfficeArt header (0xF0xx type, in-bounds
        // length) skips one byte.
        let mut pos = 0usize;
        while pos + 8 <= dgg.len() {
            let rec_type = u16::from_le_bytes([dgg[pos + 2], dgg[pos + 3]]);
            let len = u32::from_le_bytes([dgg[pos + 4], dgg[pos + 5], dgg[pos + 6], dgg[pos + 7]])
                as usize;
            if (rec_type & 0xFF00) == 0xF000 && pos + 8 + len <= dgg.len() {
                out.walk(&dgg[pos..pos + 8 + len], delay_stream, 0);
                pos += 8 + len;
            } else {
                pos += 1;
            }
        }
        out
    }

    /// spid of an SpContainer body (its FSP record).
    fn sp_spid(sp_body: &[u8]) -> Option<u32> {
        officeart::Records::new(sp_body)
            .find(|(h, _)| h.rec_type == 0xF00A)
            .and_then(|(_, b)| {
                b.get(..4)
                    .map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
            })
    }

    fn walk(&mut self, body: &[u8], delay: &[u8], depth: usize) {
        if depth > 16 {
            return;
        }
        for (h, b) in officeart::Records::new(body) {
            match h.rec_type {
                // OfficeArtFBSE: BLIP store entry — embedded record or foDelay.
                0xF007 => {
                    let embedded = b.get(36..).and_then(|tail| officeart::first_blip(tail, 0));
                    let img = embedded.or_else(|| {
                        let fo = u32::from_le_bytes(b.get(28..32)?.try_into().ok()?) as usize;
                        let rec = delay.get(fo..)?;
                        officeart::Records::new(rec)
                            .next()
                            .filter(|(rh, _)| officeart::is_blip(rh.rec_type))
                            .and_then(|(rh, rb)| officeart::decode_blip(&rh, rb))
                    });
                    self.blips.push(img);
                }
                // A group: the frame shape's spid maps to the member spids.
                0xF003 => {
                    let mut frame = None;
                    let mut members = Vec::new();
                    for (h2, b2) in officeart::Records::new(b) {
                        match h2.rec_type {
                            0xF004 => {
                                let spid = Self::sp_spid(b2);
                                let is_frame = officeart::Records::new(b2)
                                    .any(|(h3, _)| h3.rec_type == 0xF009);
                                match (is_frame, frame) {
                                    (true, None) => frame = spid,
                                    _ => members.extend(spid),
                                }
                            }
                            0xF003 => {
                                // Nested group: its frame spid joins as a member.
                                let nested_frame = officeart::Records::new(b2)
                                    .find(|(h3, _)| h3.rec_type == 0xF004)
                                    .and_then(|(_, b3)| Self::sp_spid(b3));
                                members.extend(nested_frame);
                            }
                            _ => {}
                        }
                    }
                    if let Some(frame) = frame {
                        self.groups.insert(frame, members);
                    }
                    // Fall through to the generic recursion below for pib/blip
                    // collection inside the group.
                    self.walk(b, delay, depth + 1);
                }
                // OfficeArtSpContainer: read the FSP spid + FOPT pib property.
                0xF004 => {
                    let mut spid = None;
                    let mut pib = None;
                    for (h2, b2) in officeart::Records::new(b) {
                        match h2.rec_type {
                            0xF00A => {
                                spid = b2
                                    .get(..4)
                                    .map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]));
                            }
                            0xF00B => {
                                // Fixed 6-byte property entries; id bits 0–13.
                                for e in 0..h2.instance as usize {
                                    let o = e * 6;
                                    let Some(entry) = b2.get(o..o + 6) else { break };
                                    let id = u16::from_le_bytes([entry[0], entry[1]]) & 0x3FFF;
                                    if id == 260 {
                                        pib = Some(u32::from_le_bytes([
                                            entry[2], entry[3], entry[4], entry[5],
                                        ]));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if let (Some(spid), Some(pib)) = (spid, pib) {
                        self.shape_pib.insert(spid, pib);
                    }
                }
                _ if h.version == 0xF => self.walk(b, delay, depth + 1),
                _ => {}
            }
        }
    }

    /// The pictures behind a shape id: a picture shape yields one; a group
    /// yields each member's, in order. `None` entries are undecodable images
    /// (still emitted as placeholders).
    fn shape_pictures(&self, spid: u32, depth: usize) -> Vec<Option<PictureImage>> {
        if depth > 8 {
            return Vec::new();
        }
        if let Some(pib) = self.shape_pib.get(&spid) {
            let img = pib
                .checked_sub(1)
                .and_then(|ix| self.blips.get(ix as usize))
                .cloned()
                .flatten();
            return vec![img];
        }
        match self.groups.get(&spid) {
            Some(members) => members
                .iter()
                .flat_map(|&m| self.shape_pictures(m, depth + 1))
                .collect(),
            None => Vec::new(),
        }
    }
}

/// One piece of a level's number template (`xst`): a literal, or a
/// placeholder for another level's counter (placeholder chars are the level
/// index 0–8 in the raw text).
#[derive(Clone)]
enum LvlPart {
    Level(u8),
    Text(String),
}

/// One list level's numbering: kind, start value, and number template.
#[derive(Clone, Default)]
struct LvlInfo {
    /// Number format code (`nfc`): 0x17 = bullet, 0xFF = none, else numbered.
    nfc: u8,
    start: u32,
    /// The `xst` template (e.g. `1.1.` as [Level(0), ".", Level(1), "."]).
    template: Vec<LvlPart>,
}

/// The document's list tables: `ilfo` (1-based, from `sprmPIlfo`) resolves
/// through the LFO array to a list (`lsid`) and its per-level numbering.
#[derive(Default, Clone)]
struct ListTables {
    /// LFO index (0-based) → lsid.
    lfo_lsids: Vec<u32>,
    /// lsid → per-level info (1 entry for simple lists, 9 otherwise).
    lists: std::collections::HashMap<u32, Vec<LvlInfo>>,
}

impl ListTables {
    /// Parse the PlfLst (`lst_tail` starts at `fcPlfLst`; `lcb_lst` covers the
    /// LSTF array, and the per-list LVLs follow it in the stream) and the
    /// PlfLfo (LFO array). Any malformed structure yields what was parsed so
    /// far — unresolvable items degrade to bullets, never to an error.
    fn parse(lst_tail: &[u8], lcb_lst: usize, plflfo: &[u8]) -> Self {
        let plflst = lst_tail;
        let mut out = Self::default();
        // PlfLst: cLst u16, then cLst LSTFs of 28 bytes, then each list's LVLs.
        let c_lst = u16_at(plflst, 0).unwrap_or(0) as usize;
        let mut lstfs = Vec::with_capacity(c_lst);
        for i in 0..c_lst {
            let base = 2 + i * 28;
            let Some(lsid) = u32_at(plflst, base) else {
                break;
            };
            let simple = plflst.get(base + 26).is_some_and(|&f| f & 0x01 != 0);
            lstfs.push((lsid, if simple { 1usize } else { 9usize }));
        }
        let mut pos = (2 + c_lst * 28).max(lcb_lst);
        'lists: for (lsid, nlvl) in lstfs {
            let mut lvls = Vec::with_capacity(nlvl);
            for _ in 0..nlvl {
                // LVL = LVLF (28 bytes) + grpprlPapx + grpprlChpx + xst.
                let Some(start) = u32_at(plflst, pos) else {
                    break 'lists;
                };
                let Some(&nfc) = plflst.get(pos + 4) else {
                    break 'lists;
                };
                let cb_chpx = plflst.get(pos + 24).copied().unwrap_or(0) as usize;
                let cb_papx = plflst.get(pos + 25).copied().unwrap_or(0) as usize;
                pos += 28 + cb_papx + cb_chpx;
                let cch = u16_at(plflst, pos).unwrap_or(0) as usize;
                pos += 2;
                // xst: UTF-16 template where a code ≤ 8 is a placeholder for
                // that level's counter (`1.1.` = [0, '.', 1, '.']).
                let mut template: Vec<LvlPart> = Vec::new();
                for i in 0..cch {
                    let Some(u) = u16_at(plflst, pos + i * 2) else {
                        break;
                    };
                    if u <= 8 {
                        template.push(LvlPart::Level(u as u8));
                    } else if let Some(c) = char::from_u32(u as u32) {
                        match template.last_mut() {
                            Some(LvlPart::Text(t)) => t.push(c),
                            _ => template.push(LvlPart::Text(c.to_string())),
                        }
                    }
                }
                pos += cch * 2;
                lvls.push(LvlInfo {
                    nfc,
                    start,
                    template,
                });
            }
            out.lists.insert(lsid, lvls);
        }
        // PlfLfo: lfoMac u32, then lfoMac LFOs of 16 bytes (lsid first).
        let lfo_mac = u32_at(plflfo, 0).unwrap_or(0) as usize;
        for i in 0..lfo_mac {
            match u32_at(plflfo, 4 + i * 16) {
                Some(lsid) => out.lfo_lsids.push(lsid),
                None => break,
            }
        }
        out
    }

    /// Numbering info for `(ilfo, ilvl)`, when the tables resolve it.
    fn level(&self, ilfo: u16, ilvl: u8) -> Option<LvlInfo> {
        let lsid = *self.lfo_lsids.get(ilfo.checked_sub(1)? as usize)?;
        let lvls = self.lists.get(&lsid)?;
        lvls.get(ilvl as usize).or_else(|| lvls.first()).cloned()
    }

    /// A level's start value, for counters not yet touched in a run.
    fn level_start(&self, ilfo: u16, ilvl: u8) -> u64 {
        self.level(ilfo, ilvl).map(|l| l.start as u64).unwrap_or(1)
    }
}

/// Accumulates one paragraph's characters as `(text, format)` segments, then
/// classifies the paragraph on its mark.
#[derive(Default)]
struct ParaAccum {
    /// Consecutive same-format runs of the paragraph.
    segments: Vec<(String, CharFmt)>,
    /// Pictures anchored in this paragraph: `(before any text, image)`.
    pictures: Vec<(bool, Option<PictureImage>)>,
    /// The open fields (`0x13 code 0x14 result 0x15`), innermost last:
    /// characters inside a *code* part are gathered as the field's
    /// instruction (a `HYPERLINK`'s target, #852), never shown.
    field_stack: Vec<Field>,
    /// The `HYPERLINK` targets of this paragraph's runs (#852), by
    /// [`CharFmt::link`].
    links: Vec<String>,
    /// Text boxes anchored in this paragraph, each its story's nodes (#535).
    textboxes: Vec<Vec<Node>>,
    /// The comments anchored in this paragraph (#699), as indices into
    /// the document's comment sections.
    comments: Vec<usize>,
    /// The link destinations starting in this paragraph (#852): the
    /// identifiers of its bookmarks.
    anchors: Vec<String>,
}

/// One open field of a paragraph (#852).
#[derive(Default)]
struct Field {
    /// Past the `0x14` separator: the characters are the field's result.
    in_result: bool,
    /// The instruction (the text between `0x13` and `0x14`).
    code: String,
    /// A `HYPERLINK` instruction's target, resolved at the separator.
    link: Option<String>,
}

/// A `HYPERLINK` field instruction's target (#852): `HYPERLINK "url"`,
/// `HYPERLINK \l "bookmark"` (a bookmark of this document) or
/// `HYPERLINK "file" \l "bookmark"` (one of another file). The URL may
/// be unquoted; `\o`, `\t`, `\m`, `\h` and other switches are skipped;
/// anything else (another field, a malformed instruction) is `None`.
pub(super) fn hyperlink_instruction(code: &str) -> Option<(Option<String>, Option<String>)> {
    let mut tokens = Vec::new();
    let mut rest = code.trim();
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let token = if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            let t = &quoted[..end];
            rest = quoted.get(end + 1..).unwrap_or("");
            t.to_string()
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let t = &rest[..end];
            rest = &rest[end..];
            t.to_string()
        };
        tokens.push(token);
    }
    if !tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("HYPERLINK"))
    {
        return None;
    }
    let mut url = None;
    let mut bookmark = None;
    let mut i = 1;
    while i < tokens.len() {
        let t = &tokens[i];
        if let Some(switch) = t.strip_prefix('\\') {
            // A switch with an argument takes the next token.
            if matches!(switch, "l" | "o" | "t") {
                if switch == "l" {
                    bookmark = tokens.get(i + 1).cloned();
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if url.is_none() {
            url = Some(t.clone());
        }
        i += 1;
    }
    let url = url.filter(|u| !u.is_empty());
    let bookmark = bookmark.filter(|b| !b.is_empty());
    (url.is_some() || bookmark.is_some()).then_some((url, bookmark))
}

/// The text an `EQ` field shows (#1542). Such a field has no result part —
/// Word draws its instruction — so the text is read out of it: a phonetic
/// guide `EQ \* jc2 \* "Font:MS Mincho" \* hps11 \o\ad(\s\up 10(とうきょう),東京)`
/// is its base text and the reading in parentheses, `東京 (とうきょう)`,
/// as the HWP reader writes ruby; `\f(a,b)` is `a/b`, `\b(…)` the
/// bracketed argument, `\r(n,x)` `n√x`, a list or an array its arguments,
/// `\d` (a displacement) nothing. LibreOffice shows the base text; docling,
/// which reads a `.doc` through LibreOffice's DOCX, loses the field. Any
/// other instruction is `None`.
fn eq_field_text(code: &str) -> Option<String> {
    let chars: Vec<char> = code.trim_start().chars().collect();
    let head: String = chars.iter().take(2).collect();
    if !head.eq_ignore_ascii_case("EQ") || chars.get(2).is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let mut parser = EqParser {
        chars: chars.get(2..).unwrap_or_default(),
        pos: 0,
        depth: 0,
    };
    let text = parser.expr(false).text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// A recursive reader of an `EQ` instruction ([`eq_field_text`]).
struct EqParser<'a> {
    chars: &'a [char],
    pos: usize,
    depth: usize,
}

/// One expression of an `EQ` instruction, as text.
struct EqExpr {
    text: String,
    /// The expression is a raised `\s\up(…)` alone — the reading of a
    /// phonetic guide, when an overstrike `\o` holds it.
    raised: bool,
}

impl EqParser<'_> {
    fn at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    /// An expression up to the `,` / `;` or `)` closing an argument
    /// (`in_args`) or the end of the instruction.
    fn expr(&mut self, in_args: bool) -> EqExpr {
        let mut text = String::new();
        let mut literal = false;
        let mut commands: Vec<bool> = Vec::new();
        while let Some(c) = self.at(0) {
            match c {
                ',' | ';' | ')' if in_args => break,
                '\\' => match self.at(1) {
                    Some(n) if n.is_ascii_alphabetic() => {
                        let e = self.command();
                        commands.push(e.raised);
                        text.push_str(&e.text);
                    }
                    // `\* <switch>`: a format switch and its argument.
                    Some('*') => {
                        self.pos += 2;
                        self.switch_argument();
                    }
                    // An escaped character: `\(`, `\,`, `\\`.
                    Some(n) => {
                        text.push(n);
                        literal |= !n.is_whitespace();
                        self.pos += 2;
                    }
                    None => self.pos += 1,
                },
                _ => {
                    text.push(c);
                    literal |= !c.is_whitespace();
                    self.pos += 1;
                }
            }
        }
        EqExpr {
            text,
            raised: !literal && commands == [true],
        }
    }

    /// The argument of a `\*` format switch: one word or quoted string.
    fn switch_argument(&mut self) {
        while self.at(0).is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
        if self.at(0) == Some('"') {
            self.pos += 1;
            while self.at(0).is_some_and(|c| c != '"') {
                self.pos += 1;
            }
            self.pos += 1;
        } else {
            while self.at(0).is_some_and(|c| !c.is_whitespace() && c != '\\') {
                self.pos += 1;
            }
        }
    }

    /// A command — `\o`, `\s`, `\f`, … — with the options chained after it
    /// (`\ad`, `\up 10`, `\bc\{`) and its parenthesized arguments.
    fn command(&mut self) -> EqExpr {
        let mut name = String::new();
        let mut options: Vec<(String, String)> = Vec::new();
        while self.at(0) == Some('\\') && self.at(1).is_some_and(|c| c.is_ascii_alphabetic()) {
            self.pos += 1;
            let mut word = String::new();
            while let Some(c) = self.at(0).filter(char::is_ascii_alphabetic) {
                word.push(c.to_ascii_lowercase());
                self.pos += 1;
            }
            // An option's value: a number (`\up 10`) or an escaped
            // character (`\bc\{`, `\lc\(`).
            let mut value = String::new();
            loop {
                match self.at(0) {
                    Some(c) if c.is_whitespace() || c.is_ascii_digit() || c == '-' => {
                        value.push(c);
                        self.pos += 1;
                    }
                    Some('\\')
                        if self
                            .at(1)
                            .is_some_and(|c| !c.is_ascii_alphabetic() && c != '*') =>
                    {
                        value.extend(self.at(1));
                        self.pos += 2;
                    }
                    _ => break,
                }
            }
            if name.is_empty() {
                name = word;
            } else {
                options.push((word, value.trim().to_string()));
            }
        }
        let mut args = Vec::new();
        if self.at(0) == Some('(') && self.depth < 32 {
            self.pos += 1;
            self.depth += 1;
            loop {
                args.push(self.expr(true));
                match self.at(0) {
                    Some(',' | ';') => self.pos += 1,
                    Some(')') => {
                        self.pos += 1;
                        break;
                    }
                    _ => break,
                }
            }
            self.depth -= 1;
        }
        let option = |key: &str| {
            options
                .iter()
                .find(|(k, v)| k == key && !v.is_empty())
                .map(|(_, v)| v.as_str())
        };
        let join = |sep: &str, which: &mut dyn Iterator<Item = &EqExpr>| {
            which.map(|e| e.text.trim()).collect::<Vec<_>>().join(sep)
        };
        let text = match name.as_str() {
            "f" => join("/", &mut args.iter()),
            "r" => match args.as_slice() {
                [x] => format!("√{}", x.text.trim()),
                [n, x, ..] => format!("{}√{}", n.text.trim(), x.text.trim()),
                [] => String::new(),
            },
            "o" => {
                let raised: Vec<&EqExpr> = args.iter().filter(|a| a.raised).collect();
                let base: Vec<&EqExpr> = args.iter().filter(|a| !a.raised).collect();
                if raised.is_empty() || base.is_empty() {
                    join("", &mut args.iter())
                } else {
                    format!(
                        "{} ({})",
                        join("", &mut base.into_iter()),
                        join("", &mut raised.into_iter())
                    )
                }
            }
            "b" => {
                let both = option("bc");
                let open = option("lc").or(both).unwrap_or("(");
                let close = option("rc")
                    .map(str::to_string)
                    .or_else(|| both.map(eq_closing_bracket))
                    .unwrap_or_else(|| ")".to_string());
                format!("{open}{}{close}", join("", &mut args.iter()))
            }
            "l" => join(",", &mut args.iter()),
            "a" => join(" ", &mut args.iter()),
            "d" => String::new(),
            _ => join("", &mut args.iter()),
        };
        EqExpr {
            text,
            raised: name == "s" && options.iter().any(|(k, _)| k == "up"),
        }
    }
}

/// The closing bracket `\bc` pairs with its opening one.
fn eq_closing_bracket(open: &str) -> String {
    match open {
        "(" => ")".into(),
        "[" => "]".into(),
        "{" => "}".into(),
        "<" => ">".into(),
        other => other.into(),
    }
}

impl ParaAccum {
    /// Queue a picture anchored at the current position (`None` = a picture
    /// whose bytes couldn't be decoded — still a placeholder node).
    fn add_picture(&mut self, image: Option<PictureImage>) {
        let before_text = self.segments.iter().all(|(t, _)| t.trim().is_empty());
        self.pictures.push((before_text, image));
    }

    /// Inside a field's instruction part (#852): the characters there,
    /// and a `0x01` data anchor, are no text and no picture.
    fn in_field_code(&self) -> bool {
        self.field_stack.last().is_some_and(|f| !f.in_result)
    }

    fn push(&mut self, ch: char, fmt: CharFmt) {
        match ch {
            '\u{0013}' => self.field_stack.push(Field::default()),
            '\u{0014}' => {
                if let Some(top) = self.field_stack.last_mut() {
                    top.in_result = true;
                }
            }
            '\u{0015}' => {
                // A field without a result shows what its instruction
                // draws when that is an `EQ` (#1542) — Word's phonetic
                // guides, fractions, brackets: the text goes where the
                // field stood.
                if let Some(text) = self
                    .field_stack
                    .pop()
                    .filter(|f| !f.in_result)
                    .and_then(|f| eq_field_text(&f.code))
                {
                    for c in text.chars() {
                        self.keep(c, fmt);
                    }
                }
            }
            // Object/drawing/note anchors and other control marks: dropped.
            '\u{0001}' | '\u{0002}' | '\u{0005}' | '\u{0008}' => {}
            '\u{000B}' => self.keep('\n', fmt), // hard line break
            '\u{001E}' => self.keep('-', fmt),  // non-breaking hyphen
            '\u{001F}' => {}                    // soft hyphen
            _ => self.keep(ch, fmt),
        }
    }

    fn keep(&mut self, ch: char, fmt: CharFmt) {
        if let Some(field) = self.field_stack.last_mut().filter(|f| !f.in_result) {
            field.code.push(ch);
            return;
        }
        if !self.field_stack.iter().all(|f| f.in_result) {
            return;
        }
        // The result of a `HYPERLINK` field is its link's text (#852).
        let mut fmt = fmt;
        if let Some(target) = self
            .field_stack
            .iter()
            .rev()
            .find_map(|f| f.link.as_deref())
        {
            let i = match self.links.iter().position(|l| l == target) {
                Some(i) => i,
                None => {
                    self.links.push(target.to_string());
                    self.links.len() - 1
                }
            };
            fmt.link = u16::try_from(i).ok();
        }
        match self.segments.last_mut() {
            Some((text, last)) if *last == fmt => text.push(ch),
            _ => self.segments.push((ch.to_string(), fmt)),
        }
    }

    /// Flat text, formatting ignored (headings, table-structure decisions,
    /// header/footer and note bodies) — a Hidden run's left out (#1348).
    fn plain(&self) -> String {
        self.segments
            .iter()
            .filter(|(_, f)| f.hidden != Some(true))
            .map(|(t, _)| t.as_str())
            .collect()
    }

    /// Settle the paragraph's Hidden text (#1348), docling's
    /// `_is_hidden_run` / `_is_hidden_paragraph` (docling#4958, the DOCX
    /// backend's `docx_hidden`): a run its own operand and character style
    /// say nothing about takes the paragraph style's chain. A paragraph
    /// whose every text run is hidden is kept whole and `true` returned —
    /// the caller layers it `invisible`; otherwise its hidden runs go.
    fn settle_hidden(&mut self, stis: &[StyleDef], istd: u16) -> bool {
        let para = style_chain_hidden(stis, istd).unwrap_or(false);
        for (_, fmt) in self.segments.iter_mut() {
            fmt.hidden = Some(fmt.hidden.unwrap_or(para));
        }
        let text = |hidden: bool| {
            self.segments
                .iter()
                .any(|(t, f)| f.hidden == Some(hidden) && !t.trim().is_empty())
        };
        let fully = text(true) && !text(false);
        if fully {
            for (_, fmt) in self.segments.iter_mut() {
                fmt.hidden = Some(false);
            }
        } else {
            self.segments.retain(|(_, f)| f.hidden != Some(true));
        }
        // One merged run per visible formatting again.
        for (_, fmt) in self.segments.iter_mut() {
            fmt.hidden = None;
        }
        self.segments.dedup_by(|next, prev| {
            let same = next.1 == prev.1;
            if same {
                prev.0.push_str(&next.0);
            }
            same
        });
        fully
    }

    /// Markdown text with `**bold**` / `*italic*` markers per run, whitespace
    /// kept outside the markers (matching the DOCX backend's rendering). Not
    /// yet escaped: [`NodeBuilder::paragraph`] escapes prose and keeps table
    /// cells raw.
    fn markdown(&self) -> String {
        let mut out = String::new();
        for (text, fmt) in &self.segments {
            // The run's own `*` / `[` … before a marker goes around it.
            let text = &crate::backend::markdown::literal(text);
            let link = fmt.link.and_then(|i| self.links.get(i as usize));
            if !fmt.bold && !fmt.italic && link.is_none() {
                out.push_str(text);
                continue;
            }
            let core = text.trim();
            if core.is_empty() {
                out.push_str(text);
                continue;
            }
            let lead = &text[..text.len() - text.trim_start().len()];
            let trail = &text[text.trim_end().len()..];
            let marker = match (fmt.bold, fmt.italic) {
                (true, true) => "***",
                (true, false) => "**",
                (false, true) => "*",
                _ => "",
            };
            out.push_str(lead);
            // A `HYPERLINK` field's result as a Markdown link (#852), the
            // DOCX backend's shape, the formatting markers inside it (an
            // unsafe destination keeps the text alone, #860).
            let inner = format!("{marker}{core}{marker}");
            match link {
                Some(url) => out.push_str(&docling_core::hyperlink::markdown_link(&inner, url)),
                None => out.push_str(&inner),
            }
            out.push_str(trail);
        }
        out
    }

    /// The paragraph's runs as docling's `.docx` read gives its text items
    /// (#1347): raw text, one per change of bold / italic / link, the
    /// paragraph's outer whitespace trimmed and empty runs dropped. A link
    /// the Markdown would not print (#860) is no hyperlink here either.
    fn runs(&self) -> Vec<docling_core::InlineRun> {
        let mut runs: Vec<docling_core::InlineRun> = Vec::new();
        for (text, fmt) in &self.segments {
            let hyperlink = fmt
                .link
                .and_then(|i| self.links.get(i as usize))
                .filter(|u| docling_core::hyperlink::is_safe_hyperlink(u))
                .cloned();
            match runs.last_mut() {
                Some(last)
                    if last.bold == fmt.bold
                        && last.italic == fmt.italic
                        && last.hyperlink == hyperlink =>
                {
                    last.text.push_str(text);
                }
                _ => runs.push(docling_core::InlineRun {
                    text: text.clone(),
                    bold: fmt.bold,
                    italic: fmt.italic,
                    hyperlink,
                    ..Default::default()
                }),
            }
        }
        if let Some(first) = runs.first_mut() {
            first.text = first.text.trim_start().to_string();
        }
        if let Some(last) = runs.last_mut() {
            last.text = last.text.trim_end().to_string();
        }
        runs.retain(|r| !r.text.is_empty());
        runs
    }

    fn finish(
        &mut self,
        mark: char,
        props: ParaProps,
        stis: &[StyleDef],
        builder: &mut NodeBuilder,
        doc: &mut DoclingDocument,
    ) {
        // Word 6/95 runs formatted relative to the style (#640): now that
        // the paragraph's style is known, settle them.
        for (_, fmt) in self.segments.iter_mut() {
            if let Some(flip) = fmt.bold_from_style.take() {
                fmt.bold = style_flag(stis, props.istd, false) != flip;
            }
            if let Some(flip) = fmt.italic_from_style.take() {
                fmt.italic = style_flag(stis, props.istd, true) != flip;
            }
        }
        // docling reads a `.doc` through its `.docx` conversion, whose Word
        // backend ORs the paragraph style chain's bold onto every run of a
        // body paragraph or list item (`_get_format_from_run`) — the DOCX
        // backend's `paragraph_bold`. Headings print `plain`; table cells
        // keep their runs' own formatting, as the twin's plain cells do.
        if !props.in_table && style_chain_bold(stis, props.istd) {
            for (_, fmt) in self.segments.iter_mut() {
                fmt.bold = true;
            }
            self.segments.dedup_by(|next, prev| {
                let same = next.1 == prev.1;
                if same {
                    prev.0.push_str(&next.0);
                }
                same
            });
        }
        let hidden = self.settle_hidden(stis, props.istd);
        if hidden && props.in_table {
            // A fully hidden paragraph of a cell is cut out (docling's rich
            // cell has no layer per paragraph); its mark still closes the
            // cell.
            self.segments.clear();
        }
        let plain = self.plain();
        let markdown = self.markdown();
        let runs = self.runs();
        let pictures = std::mem::take(&mut self.pictures);
        let textboxes = std::mem::take(&mut self.textboxes);
        let comments = std::mem::take(&mut self.comments);
        let anchors = std::mem::take(&mut self.anchors);
        self.segments.clear();
        self.field_stack.clear();
        self.links.clear();
        let layered = hidden && !props.in_table;
        if layered {
            // What came before (a pending table) stays on the body.
            builder.flush(doc);
        }
        let start = doc.nodes().len();
        builder.paragraph(
            plain, markdown, runs, pictures, textboxes, comments, anchors, mark, props, stis, doc,
        );
        anchors_into_items(doc.nodes_mut(), start);
        if layered {
            hide_nodes(&mut doc.nodes_mut()[start..]);
        }
    }
}

/// The bookmarks in front of a list item go into it (#1629): a node between
/// two items would make two lists of one.
fn anchors_into_items(nodes: &mut Vec<Node>, start: usize) {
    let Some(first) = (start..nodes.len()).find(|&i| matches!(nodes[i], Node::Anchor { .. }))
    else {
        return;
    };
    let count = nodes[first..]
        .iter()
        .take_while(|n| matches!(n, Node::Anchor { .. }))
        .count();
    if !matches!(nodes.get(first + count), Some(Node::ListItem { .. })) {
        return;
    }
    let ids: Vec<String> = nodes
        .drain(first..first + count)
        .filter_map(|n| match n {
            Node::Anchor { id } => Some(id),
            _ => None,
        })
        .collect();
    if let Some(Node::ListItem { anchors, .. }) = nodes.get_mut(first) {
        *anchors = ids;
    }
}

/// Put a fully hidden paragraph's nodes on the `invisible` layer (#1348) —
/// kept, out of the default exports, as the DOCX and ODT backends do: a list
/// item through its own layer (so its list stays one list), a bookmark
/// anchor left as it is, any other node wrapped.
fn hide_nodes(nodes: &mut [Node]) {
    for node in nodes {
        match node {
            Node::Furniture { .. } | Node::Anchor { .. } => {}
            Node::ListItem { layer, .. } => {
                if layer.is_none() {
                    *layer = Some(docling_core::ContentLayer::Invisible);
                }
            }
            _ => {
                let inner = std::mem::replace(node, Node::PageBreak);
                *node = Node::Furniture {
                    layer: docling_core::ContentLayer::Invisible,
                    inner: Box::new(inner),
                };
            }
        }
    }
}

/// A table's rows on its column grid, from each row's cell boundaries: the
/// columns are the distinct edges of every row (the `w:gridCol`s Word writes
/// when it saves the table as `.docx`), and a cell's text fills every column
/// between its edges — a merged cell repeats in each position it covers, as
/// docling's grid does (docling-core#857, #777). Alongside, which positions
/// continue the cell to their left (the OTSL `lcel` overlay the DOCX
/// backend writes for a `gridSpan`). `None` when a row lacks boundaries for
/// its cells; the caller then pads the ragged rows.
///
/// Generic over the cell payload: the rich-cell blocks (#1119) go through
/// the same mapping with `repeat` off, landing at each cell's first
/// position only, as the DOCX backend places a spanned rich cell's.
#[allow(clippy::type_complexity)]
fn spanned_rows<T: Clone + Default>(
    rows: &[Vec<T>],
    bounds: &[Option<Vec<i16>>],
    repeat: bool,
) -> Option<(Vec<Vec<T>>, Vec<Vec<bool>>)> {
    if bounds.len() != rows.len() {
        return None;
    }
    let mut edges: Vec<i16> = Vec::new();
    for (row, b) in rows.iter().zip(bounds) {
        let b = b.as_ref()?;
        if b.len() != row.len() + 1 || b.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        edges.extend_from_slice(b);
    }
    edges.sort_unstable();
    edges.dedup();
    let width = edges.len().saturating_sub(1);
    let col = |x: i16| edges.binary_search(&x).unwrap_or_else(|i| i);
    let mut grid = Vec::with_capacity(rows.len());
    let mut cont = Vec::with_capacity(rows.len());
    for (row, b) in rows.iter().zip(bounds) {
        let b = b.as_ref().expect("checked above");
        let mut out = vec![T::default(); width];
        let mut continues = vec![false; width];
        for (k, text) in row.iter().enumerate() {
            let (first, end) = (col(b[k]), col(b[k + 1]).min(width));
            for c in first..end {
                if repeat || c == first {
                    out[c] = text.clone();
                }
                continues[c] = c > first;
            }
        }
        grid.push(out);
        cont.push(continues);
    }
    Some((grid, cont))
}

/// An anchored picture's node.
fn picture_node(image: Option<PictureImage>) -> Node {
    Node::Picture {
        caption: None,
        caption_href: None,
        image,
        classification: None,
        description: None,
        caption_parent: Default::default(),
        caption_location: None,
    }
}

/// Turns the classified paragraph stream into nodes, assembling table runs.
#[derive(Default)]
struct NodeBuilder {
    /// In-progress table rows, current row's cells, and the current cell's
    /// accumulated paragraphs (a cell may span several).
    rows: Vec<Vec<String>>,
    /// Each finished row's cell boundaries, when its row end carried them.
    row_bounds: Vec<Option<Vec<i16>>>,
    cells: Vec<String>,
    cell_text: String,
    /// The rich-cell blocks of each finished row, parallel to `rows`, of the
    /// current row, parallel to `cells`, and of the current cell (#1119): a
    /// cell holding a picture keeps its paragraphs and pictures as blocks —
    /// the DOCX backend's rich cell — which the JSON writes as docling's
    /// `rich_cell_group_*` group; any other cell's are empty.
    row_blocks: Vec<Vec<Vec<Node>>>,
    cell_blocks: Vec<Vec<Node>>,
    cell_nodes: Vec<Node>,
    /// The same shapes of the cells' link destinations (#1629): the
    /// bookmarks starting in each.
    row_anchors: Vec<Vec<Vec<String>>>,
    cell_anchors: Vec<Vec<String>>,
    anchors: Vec<String>,
    /// Whether the current cell holds a picture, which makes it rich.
    cell_has_picture: bool,
    /// The `ilfo` of the most recent list item — a new item starts a new list
    /// (`first_in_list`) when its `ilfo` differs. Empty paragraphs between
    /// items do NOT break a list (docling's DOCX behavior: numbering and
    /// grouping continue across gaps); any other node kind does.
    last_ilfo: Option<u16>,
    /// Base `ilvl` of the current contiguous list run (its first item's),
    /// mirroring the DOCX backend's `list_run_base`.
    run_base: Option<u8>,
    lists: ListTables,
    /// Running list counters, keyed by `(ilfo, ilvl)` — docling semantics:
    /// the value is the *current* number (post-increment), deeper levels
    /// zero on a shallower item.
    counters: std::collections::HashMap<(u16, u8), u64>,
    /// Heading level → running number of the numbered headings (#641), the
    /// DOCX backend's `numbered_headers`.
    numbered_headers: std::collections::HashMap<u8, u64>,
    /// The Word 6/95 autonumber run (#700): whether the previous paragraph
    /// was an autonumbered one, and the running counter per level — a
    /// paragraph without one ends the run, so the next list starts over.
    in_anld_run: bool,
    /// The previous item's kind, `(bullet, nfc)`: a change starts a new
    /// list, as a Word 97 item with another `ilfo` does.
    last_anld_kind: Option<(bool, u8)>,
    anld_counters: std::collections::HashMap<u8, u64>,
    /// Whether the current cell's previous paragraph was a list item: the
    /// items of one list join with a single newline, as the DOCX backend's
    /// rich cell prints them.
    cell_prev_list: bool,
}

impl NodeBuilder {
    fn new(lists: ListTables) -> Self {
        Self {
            lists,
            ..Self::default()
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn paragraph(
        &mut self,
        plain: String,
        markdown: String,
        runs: Vec<docling_core::InlineRun>,
        pictures: Vec<(bool, Option<PictureImage>)>,
        textboxes: Vec<Vec<Node>>,
        comments: Vec<usize>,
        anchors: Vec<String>,
        mark: char,
        props: ParaProps,
        stis: &[StyleDef],
        doc: &mut DoclingDocument,
    ) {
        if props.ttp {
            // Row terminator: close the row.
            if !self.cell_text.is_empty() {
                self.close_cell();
            }
            if !self.cells.is_empty() {
                self.close_row();
                self.row_bounds.push(props.cell_bounds.clone());
            }
            return;
        }
        // A Word 6/95 autonumber (#700): its marker, counted along the run.
        // A paragraph without one takes its style's (#828).
        let mut props = props;
        if props.anld.is_none() {
            if let Some((anld, level)) = style_anld(stis, props.istd) {
                props.anld = Some(anld);
                props.anld_level = props.anld_level.or(level);
            }
        }
        let anld_level = match props.anld_level {
            Some(l @ 1..=9) => l - 1,
            _ => 0,
        };
        let was_in_anld_run = self.in_anld_run;
        let anld_kind = props.anld.as_ref().map(|a| (a.bullet(), a.nfc));
        let same_anld_list = was_in_anld_run && self.last_anld_kind == anld_kind;
        let anld_marker = props.anld.as_ref().map(|a| self.anld_marker(a, anld_level));
        self.in_anld_run = anld_marker.is_some();
        self.last_anld_kind = anld_kind;
        if props.in_table {
            self.anchors.extend(anchors);
            // Pictures anchored in the cell (#1119) surround the paragraph's
            // text by anchor position, as a body paragraph's do: a block
            // each, printed `<!-- image -->` in the cell's text the way the
            // DOCX backend's rich cell prints them.
            let (before, after): (Vec<_>, Vec<_>) =
                pictures.into_iter().partition(|(before, _)| *before);
            for (_, image) in before {
                self.cell_picture(image);
            }
            let text = markdown.trim_end_matches('\u{0007}');
            let text = match &anld_marker {
                Some((marker, _)) if !text.trim().is_empty() => format!("{marker} {text}"),
                _ => text.to_string(),
            };
            // Multi-paragraph cells join with a blank line, matching the
            // DOCX backend's rich cells (the Markdown table serializer
            // then folds each newline into a space); an empty paragraph
            // adds nothing, as the DOCX backend's cell text skips it (#640
            // — a Word 6 cell with blank lines between its paragraphs).
            // The items of one list join with a single newline, as the
            // rich cell's list group prints them (#700).
            if !self.cell_text.is_empty() && !text.trim().is_empty() {
                self.cell_text
                    .push_str(if self.cell_prev_list && anld_marker.is_some() {
                        "\n"
                    } else {
                        "\n\n"
                    });
            }
            if !text.trim().is_empty() {
                self.cell_prev_list = anld_marker.is_some();
                self.cell_nodes.push(Node::Paragraph {
                    text: escape_text(text.trim()),
                });
            }
            self.cell_text.push_str(&text);
            // A text box anchored in the cell: its paragraphs are more of the
            // cell's (#535), as the DOCX backend reads the same document.
            for text in textboxes.iter().flatten().filter_map(node_text) {
                if !self.cell_text.is_empty() {
                    self.cell_text.push_str("\n\n");
                }
                self.cell_text.push_str(&text);
            }
            self.cell_nodes.extend(textboxes.into_iter().flatten());
            for (_, image) in after {
                self.cell_picture(image);
            }
            if mark == '\u{0007}' {
                self.close_cell();
                self.cell_prev_list = false;
            }
            return;
        }
        self.flush(doc);
        // Text boxes anchored here (#535): a `textbox` section group each, in
        // front of the anchoring paragraph — the DOCX backend's shape.
        for children in textboxes {
            doc.push(Node::Group {
                label: "section".into(),
                name: Some("textbox".into()),
                layer: None,
                children,
            });
            self.last_ilfo = None;
            self.run_base = None;
        }

        // The bookmarks starting here (#852), the destinations of the
        // document's internal links, in front of the paragraph's node.
        for id in anchors {
            doc.push(Node::Anchor { id });
        }
        let plain = plain.trim().to_string();
        // Prose is Markdown-escaped like every other backend's text nodes
        // (docling-core's `serialize_run`: `_` → `\_`, then `& < >`), #567 —
        // `OBJ_DIR` otherwise reads as the start of an emphasis span and the
        // JSON export's `unescape_text` restores the raw text. Table cells
        // stay raw: docling's table serializer prints the cell text as is
        // (the DOCX backend's cells are unescaped too, so the mirrored
        // `docx_rich_tables_01` fixtures keep matching).
        let text = crate::backend::markdown::escape_baked(markdown.trim());
        if plain.is_empty() {
            // Pictures anchored in an otherwise-empty paragraph are blocks of
            // their own. A blank paragraph does not break a list run
            // (docling's DOCX behavior: items continue across gaps).
            for (_, image) in pictures {
                doc.push(picture_node(image));
            }
            return;
        }
        // Anchored pictures surround the paragraph text by anchor position.
        for (_, image) in pictures.iter().filter(|(before, _)| *before) {
            doc.push(picture_node(image.clone()));
        }
        let after: Vec<_> = pictures
            .into_iter()
            .filter(|(before, _)| !before)
            .map(|(_, image)| image)
            .collect();
        let before = doc.nodes().len();
        // The paragraph's list, its own or its style's (#641).
        let numbering = resolve_numbering(&props, stis);
        if let Some(level) = style_heading_level(stis, props.istd) {
            // A heading style wins over a list: a numbered heading gets a
            // computed `1.2` prefix rather than becoming a list item — the
            // DOCX backend's rule, and docling's `_is_numbered_heading`
            // (docling#3760): only a level whose number format is *visible*
            // numbers it, so Word's "none"-format outline numbering leaves
            // the text alone. The number is docling's own per-level heading
            // counter, not the list template, as the `.docx` twin prints it
            // (`## 1 Introduction`, `### 1.1 Context`), #641.
            let visibly_numbered = numbering
                .and_then(|(ilfo, ilvl)| self.lists.level(ilfo, ilvl))
                .is_some_and(|l| nfc_numbers_heading(l.nfc))
                || props.anld.as_ref().is_some_and(|a| !a.bullet());
            let plain = if visibly_numbered && !plain.is_empty() {
                let docling_level = level.saturating_sub(1).max(1);
                super::docx::numbered_heading_text(
                    &mut self.numbered_headers,
                    docling_level,
                    &plain,
                )
            } else {
                plain
            };
            // Headings render without run markers (the style carries the look).
            doc.push(Node::Heading {
                level,
                text: escape_text(&plain),
            });
            self.last_ilfo = None;
            self.run_base = None;
        } else if let Some((ilfo, ilvl)) = numbering {
            let lvl = self.lists.level(ilfo, ilvl);
            // Bullet (0x17) / no-number (0xFF) levels — and unresolvable
            // references — are unordered; everything else numbers.
            let numbered = lvl.as_ref().is_some_and(|l| l.nfc != 0x17 && l.nfc != 0xFF);
            let first_in_list = self.last_ilfo != Some(ilfo);
            // The run's base indent (its first item's ilvl) — nested levels
            // indent relative to it, matching the DOCX backend's
            // `list_run_base` (the same list restarted after body text can
            // legitimately sit at a different Markdown depth).
            let base = *self.run_base.get_or_insert(ilvl);
            let level = ilvl.saturating_sub(base);
            if numbered {
                // docling's counter semantics: bump this level (from the
                // level's own start), zero deeper levels of the same list.
                let start = self.lists.level_start(ilfo, ilvl);
                let c = self
                    .counters
                    .entry((ilfo, ilvl))
                    .or_insert(start.saturating_sub(1));
                *c += 1;
                for ((f, l), v) in self.counters.iter_mut() {
                    if *f == ilfo && *l > ilvl {
                        *v = 0;
                    }
                }
                let marker = self.build_marker(ilfo, ilvl, lvl.as_ref());
                let number = marker
                    .trim_end_matches(['.', ')'])
                    .rsplit(['.', ')'])
                    .next()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(1);
                if cached_regex!(r"^\d+[.)]$").is_match(&marker) {
                    // A plain `N.` marker: ordered in Markdown and DocLang.
                    doc.push(Node::ListItem {
                        ordered: true,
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
                    // A multilevel marker (`1.1.`): Markdown bullet with the
                    // marker as a text prefix, ordered DocLang item with a
                    // clean-text `<marker>` — same as the DOCX backend.
                    let dclx = Some(docling_core::ListItemDclx {
                        ordered: true,
                        marker: Some(marker.clone()),
                        text: text.clone(),
                        runs: Vec::new(),
                    });
                    doc.push(Node::ListItem {
                        ordered: false,
                        number,
                        first_in_list,
                        text: format!("{marker} {text}"),
                        level,
                        marker: None,
                        location: None,
                        split: None,
                        anchors: Vec::new(),
                        dclx,
                        href: None,
                        layer: None,
                    });
                }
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
            self.last_ilfo = Some(ilfo);
        } else if let Some((marker, number)) = anld_marker {
            // A Word 6/95 autonumbered paragraph (#700): a list item like
            // a Word 97 `sprmPIlfo` one — ordered on a plain `N.` marker,
            // a bullet for a bullet, the marker as a text prefix otherwise.
            let first_in_list = !same_anld_list;
            let base = *self.run_base.get_or_insert(anld_level);
            let level = anld_level.saturating_sub(base);
            let bullet = props.anld.as_ref().is_some_and(Anld::bullet);
            if bullet {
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
            } else if cached_regex!(r"^\d+[.)]$").is_match(&marker) {
                doc.push(Node::ListItem {
                    ordered: true,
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
                let dclx = Some(docling_core::ListItemDclx {
                    ordered: true,
                    marker: Some(marker.clone()),
                    text: text.clone(),
                    runs: Vec::new(),
                });
                doc.push(Node::ListItem {
                    ordered: false,
                    number,
                    first_in_list,
                    text: format!("{marker} {text}"),
                    level,
                    marker: None,
                    location: None,
                    split: None,
                    anchors: Vec::new(),
                    dclx,
                    href: None,
                    layer: None,
                });
            }
            self.last_ilfo = None;
        } else {
            // A body paragraph of mixed formatting or with a link is
            // docling's inline group of formatted text items (#1347) — the
            // JSON writes its runs ([`DoclingDocument::inline_run_items`]);
            // the Markdown prints the same `text` either way.
            let structured = runs.len() > 1
                || runs
                    .iter()
                    .any(|r| r.bold || r.italic || r.hyperlink.is_some());
            if structured {
                doc.push(Node::InlineGroup {
                    unwrapped: false,
                    runs,
                    md_text: text,
                });
            } else {
                doc.push(Node::Paragraph { text });
            }
            self.last_ilfo = None;
            self.run_base = None;
        }
        // The comments anchored here (#699): docling's `comments`
        // back-references on the item, as the DOCX backend's.
        if !comments.is_empty() && doc.nodes().len() > before {
            if let Some(inner) = doc.nodes_mut().pop() {
                doc.push(Node::Commented {
                    comments,
                    inner: Box::new(inner),
                });
            }
        }
        for image in after {
            doc.push(picture_node(image));
        }
    }

    /// Emit any table under construction.
    fn flush(&mut self, doc: &mut DoclingDocument) {
        if !self.cell_text.is_empty() {
            self.close_cell();
        }
        if !self.cells.is_empty() {
            self.close_row();
        }
        if self.rows.is_empty() {
            return;
        }
        let rows = std::mem::take(&mut self.rows);
        let bounds = std::mem::take(&mut self.row_bounds);
        let blocks = std::mem::take(&mut self.row_blocks);
        let any_rich = blocks.iter().flatten().any(|b| !b.is_empty());
        // Each cell's destinations, at the position the cell gets below.
        let anchors = std::mem::take(&mut self.row_anchors);
        let cell_anchors = spanned_rows(&anchors, &bounds, false)
            .map_or(anchors, |(a, _)| a)
            .into_iter()
            .enumerate()
            .flat_map(|(r, row)| {
                row.into_iter()
                    .enumerate()
                    .flat_map(move |(c, ids)| ids.into_iter().map(move |id| (r, c, id)))
            })
            .collect();
        let (rows, cell_blocks, structure) = match spanned_rows(&rows, &bounds, true) {
            Some((rows, col_continuation)) => {
                // A span is marked the way the DOCX backend marks a
                // `gridSpan`, so the JSON carries one spanning cell.
                let structure = col_continuation.iter().flatten().any(|&c| c).then(|| {
                    let mut header_row = vec![false; rows.len()];
                    if let Some(h) = header_row.first_mut() {
                        *h = true;
                    }
                    docling_core::TableStructure {
                        header_row,
                        col_continuation,
                        row_continuation: Vec::new(),
                        row_header: Vec::new(),
                        col_header: Vec::new(),
                    }
                });
                // A spanned cell's blocks sit at its first position only, as
                // the DOCX backend's do: the continuations are `lcel`s.
                let cell_blocks = any_rich
                    .then(|| spanned_rows(&blocks, &bounds, false).map(|(b, _)| b))
                    .flatten();
                (rows, cell_blocks, structure)
            }
            None => {
                // Rectangularize (rows may have ragged cell counts).
                let width = rows.iter().map(|r| r.len()).max().unwrap_or(0);
                let rows = rows
                    .into_iter()
                    .map(|mut r| {
                        r.resize(width, String::new());
                        r
                    })
                    .collect();
                let cell_blocks = any_rich.then(|| {
                    blocks
                        .into_iter()
                        .map(|mut r| {
                            r.resize(width, Vec::new());
                            r
                        })
                        .collect()
                });
                (rows, cell_blocks, None)
            }
        };
        doc.push(Node::Table(Table {
            exact_cell_boxes: None,
            cell_anchors,
            footnotes: Vec::new(),
            footnotes_as_runs: false,
            rows,
            location: None,
            structure,
            cell_blocks,
            cells: None,
            caption: None,
            caption_parent: Default::default(),
            caption_location: None,
            document_index: false,
        }));
        self.last_ilfo = None;
        self.run_base = None;
    }

    /// A picture anchored in the current cell (#1119): a block of the cell
    /// and an `<!-- image -->` piece of its text, a paragraph of its own.
    fn cell_picture(&mut self, image: Option<PictureImage>) {
        if !self.cell_text.is_empty() {
            self.cell_text.push_str("\n\n");
        }
        self.cell_text.push_str("<!-- image -->");
        self.cell_prev_list = false;
        self.cell_nodes.push(picture_node(image));
        self.cell_has_picture = true;
    }

    /// Close the current cell: its text, and its blocks when it is rich.
    fn close_cell(&mut self) {
        self.cells.push(std::mem::take(&mut self.cell_text));
        self.cell_anchors.push(std::mem::take(&mut self.anchors));
        let nodes = std::mem::take(&mut self.cell_nodes);
        self.cell_blocks
            .push(if std::mem::take(&mut self.cell_has_picture) {
                vec![docling_core::rich_cell_group(nodes)]
            } else {
                Vec::new()
            });
    }

    /// Close the current row.
    fn close_row(&mut self) {
        self.rows.push(std::mem::take(&mut self.cells));
        self.row_blocks.push(std::mem::take(&mut self.cell_blocks));
        self.row_anchors
            .push(std::mem::take(&mut self.cell_anchors));
    }

    /// A Word 6/95 autonumber's marker (#700) and number: `-` for a
    /// bullet; otherwise the text before, the number in its format
    /// (counted per level along the run, from the ANLD's start value; a
    /// shallower item resets the deeper levels) and the text after — `.`
    /// when the ANLD names none, as Word shows a bare number.
    fn anld_marker(&mut self, a: &Anld, level: u8) -> (String, u64) {
        if !self.in_anld_run {
            self.anld_counters.clear();
        }
        if a.bullet() {
            return ("-".into(), 0);
        }
        let c = self
            .anld_counters
            .entry(level)
            .or_insert(u64::from(a.start).saturating_sub(1));
        *c += 1;
        let n = *c;
        self.anld_counters.retain(|l, _| *l <= level);
        let after = if a.before.is_empty() && a.after.is_empty() {
            "."
        } else {
            a.after.as_str()
        };
        (format!("{}{}{after}", a.before, anld_number(a.nfc, n)), n)
    }

    /// Build the item's enumeration marker from the level's `xst` template —
    /// the DOC twin of the DOCX backend's `build_enum_marker`: a template
    /// with literal text beyond separators substitutes its placeholders;
    /// a bare numeric template falls back to the hierarchical `1.2.` form
    /// joining the counters of levels `0..=ilvl`.
    fn build_marker(&self, ilfo: u16, ilvl: u8, lvl: Option<&LvlInfo>) -> String {
        let counter_at = |l: u8| -> u64 {
            self.counters
                .get(&(ilfo, l))
                .copied()
                .unwrap_or_else(|| self.lists.level_start(ilfo, l))
        };
        if let Some(lvl) = lvl {
            let literal: String = lvl
                .template
                .iter()
                .filter_map(|p| match p {
                    LvlPart::Text(t) => Some(t.as_str()),
                    LvlPart::Level(_) => None,
                })
                .collect();
            let has_levels = lvl.template.iter().any(|p| matches!(p, LvlPart::Level(_)));
            if has_levels
                && !literal
                    .trim_matches(|c: char| " .)(:[]".contains(c))
                    .is_empty()
            {
                return lvl
                    .template
                    .iter()
                    .map(|p| match p {
                        LvlPart::Level(l) => counter_at(*l).to_string(),
                        LvlPart::Text(t) => t.clone(),
                    })
                    .collect();
            }
        }
        let parts: Vec<String> = (0..=ilvl).map(|l| counter_at(l).to_string()).collect();
        parts.join(".") + "."
    }
}

/// A text box node's text, for placing it in a table cell: a paragraph,
/// heading or list item's text, a table's cells.
fn node_text(node: &Node) -> Option<String> {
    let text = match node {
        Node::Paragraph { text } | Node::Heading { text, .. } | Node::ListItem { text, .. } => {
            text.clone()
        }
        Node::Table(t) => t
            .rows
            .iter()
            .flatten()
            .filter(|c| !c.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        Node::Group { children, .. } => children
            .iter()
            .filter_map(node_text)
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// Windows-1252 to Unicode (the 0x80–0x9F block differs from Latin-1).
pub(crate) fn cp1252(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        other => other as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Word 97 FIB of the usual shape (`csw` 14, `cslw` 22) with
    /// `cbRgFcLcb` pairs, `ccpText` = 1234 and pair 33 (the CLX) = (7, 9).
    fn fib_bytes(cb: u16) -> Vec<u8> {
        let mut w = vec![0u8; 32];
        w[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
        w.extend_from_slice(&14u16.to_le_bytes());
        w.extend(std::iter::repeat_n(0, 28));
        w.extend_from_slice(&22u16.to_le_bytes());
        let mut lw = vec![0u8; 88];
        lw[12..16].copy_from_slice(&1234u32.to_le_bytes());
        w.extend(lw);
        w.extend_from_slice(&cb.to_le_bytes());
        let mut blob = vec![0u8; cb as usize * 8];
        if cb > 33 {
            blob[264..268].copy_from_slice(&7u32.to_le_bytes());
            blob[268..272].copy_from_slice(&9u32.to_le_bytes());
        }
        w.extend(blob);
        w
    }

    #[test]
    fn fib_reads_through_the_declared_counts() {
        let w = fib_bytes(0x5D);
        let fib = Fib::parse(&w).expect("well-formed FIB");
        assert_eq!(fib.ccp_text, 1234);
        assert_eq!(fib.fc_lcb(Fib::CLX), (7, 9));
        // The CLX pair sits where the old fixed offsets (418/422) put it.
        assert_eq!(u32_at(&w, 418), Some(7));
        assert_eq!(u32_at(&w, 422), Some(9));
        // A pair past the writer's cbRgFcLcb reads as absent.
        let short = fib_bytes(20);
        let fib = Fib::parse(&short).unwrap();
        assert_eq!(fib.fc_lcb(Fib::CLX), (0, 0));
        assert!(fib.part(&[1, 2, 3], Fib::CLX).is_empty());
    }

    #[test]
    fn truncated_fib_is_an_error_naming_the_field() {
        let w = fib_bytes(0x5D);
        for (cut, field) in [
            (20, "csw"),
            (40, "cslw"),
            (70, "ccpText"),
            (153, "cbRgFcLcb"),
            (300, "fibRgFcLcbBlob"),
        ] {
            let err = Fib::parse(&w[..cut])
                .err()
                .expect("truncated FIB must fail");
            assert!(err.to_string().contains(field), "cut {cut}: {err}");
        }
    }

    #[test]
    fn part_survives_an_overflowing_range() {
        let mut w = fib_bytes(0x5D);
        // fcClx = u32::MAX, lcbClx = u32::MAX: no panic, just absent.
        w[154 + 264..154 + 272].copy_from_slice(&[0xFF; 8]);
        let fib = Fib::parse(&w).unwrap();
        assert!(fib.part(&[0u8; 16], Fib::CLX).is_empty());
    }

    #[test]
    fn unsupported_word_version_is_named() {
        let mut data = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/data/doc/sources/docx_lists.doc"
        ))
        .unwrap();
        // The WordDocument stream starts with the FIB magic at a sector
        // boundary; turn it into an unknown version.
        let at = (512..data.len())
            .step_by(512)
            .find(|&o| data[o..o + 2] == [0xEC, 0xA5])
            .expect("FIB sector");
        data[at..at + 4].copy_from_slice(&[0x34, 0x12, 0x40, 0x00]);
        let src = SourceDocument::from_bytes("x.doc", InputFormat::Doc, data);
        let Err(err) = DocBackend::default().convert(&src) else {
            panic!("an unknown Word version must be rejected");
        };
        let err = err.to_string();
        assert!(
            err.contains("wIdent 0x1234") && err.contains("nFib 64"),
            "{err}"
        );
    }
    use crate::InputFormat;

    fn fixture(name: &str) -> SourceDocument {
        let path = format!(
            "{}/../../tests/data/doc/sources/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        SourceDocument::from_bytes(name, InputFormat::Doc, bytes)
    }

    /// #535: the stories after the main text — a text box anchored in a
    /// paragraph and one in a table cell, a page header, a footnote — all
    /// reach the document (Word's own `.doc` of the reporter's repro:
    /// `debut` + footnote MARKFN + text box MARKTB1, a 2×2 table with text
    /// box MARKTB2 in cell (2,1), header MARKHDR, `fin`).
    #[test]
    fn text_boxes_headers_and_footnotes_are_read() {
        let path = format!(
            "{}/tests/data/doc/sources/doc_textbox_header_footnote.doc",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let doc = DocBackend::default()
            .convert(&SourceDocument::from_bytes(
                "doc_textbox_header_footnote.doc",
                InputFormat::Doc,
                bytes,
            ))
            .expect("converts");
        let md = doc.export_to_markdown();
        assert!(md.contains("MARKTB1"), "{md}");
        // In its cell, not after the table.
        assert!(md.contains("| MARKTB2 | b2"), "{md}");
        // Furniture: in the JSON, not the Markdown.
        assert!(!md.contains("MARKHDR") && !md.contains("MARKFN"), "{md}");
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        // The header is a furniture `page header` section of text items,
        // the DOCX backend's shape (#697); the note a `footnote` text.
        assert_eq!(furniture_of(&json), [("page header", "MARKHDR")]);
        let footnotes: Vec<&str> = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["label"] == "footnote")
            .map(|t| t["text"].as_str().unwrap())
            .collect();
        assert_eq!(footnotes, ["MARKFN"]);
        // The text box sits where it is anchored: right after `debut`.
        let groups = json["groups"].as_array().unwrap();
        assert_eq!(groups[0]["name"], "textbox");
        assert_eq!(json["body"]["children"][1]["$ref"], "#/groups/0");
    }

    /// #574: a text box in the page header — a story of its own after the
    /// body text boxes (`ccpHdrTxbx`), anchored by PlcSpaHdr in the header
    /// story — is header furniture, as the same file saved as `.docx` gives
    /// (the reporter's repro: body paragraph, header text box
    /// MARK_HEADER_TEXTBOX_TEXT, an otherwise empty header).
    #[test]
    fn header_text_boxes_are_header_furniture() {
        let path = format!(
            "{}/tests/data/doc/sources/doc_header_textbox.doc",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let doc = DocBackend::default()
            .convert(&SourceDocument::from_bytes(
                "h.doc",
                InputFormat::Doc,
                bytes,
            ))
            .expect("converts");
        let md = doc.export_to_markdown();
        assert_eq!(md.trim(), "Body paragraph before header test.");
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(
            furniture_of(&json),
            [("page header", "MARK_HEADER_TEXTBOX_TEXT")]
        );
    }

    /// The furniture-layer texts with the name of the `page header` /
    /// `page footer` group each sits in (`(group name, text)`), in order.
    fn furniture_of(json: &serde_json::Value) -> Vec<(&str, &str)> {
        let groups = json["groups"].as_array().unwrap();
        let group_name = |parent: &str| -> &str {
            groups
                .iter()
                .find(|g| g["self_ref"] == parent)
                .and_then(|g| g["name"].as_str())
                .unwrap_or("")
        };
        json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["content_layer"] == "furniture" && t["label"] == "text")
            .map(|t| {
                (
                    group_name(t["parent"]["$ref"].as_str().unwrap()),
                    t["text"].as_str().unwrap(),
                )
            })
            .collect()
    }

    /// #700: a Word 6/95 autonumber (`sprmPAnld`) makes a list item — a
    /// numbered run counts from the ANLD's start with its text after the
    /// number, a bullet ANLD (`nfc` 0xFF) a bullet; a paragraph without one
    /// ends the run, so the next list starts over. The ANLD bytes are the
    /// ticket's fixtures'.
    /// #1542: an `EQ` field has no result; what it draws is read out of
    /// its instruction — a phonetic guide as its base and reading, the
    /// usual constructs as text, anything else nothing.
    #[test]
    fn eq_fields_show_what_they_draw() {
        let cases = [
            (
                r#" EQ \* jc2 \* "Font:MS Mincho" \* hps11 \o\ad(\s\up 10(とうきょう),東京)"#,
                Some("東京 (とうきょう)"),
            ),
            (r"eq \o\ac(\s\up 5(ふり);振)", Some("振 (ふり)")),
            (r" EQ \f(1,2)", Some("1/2")),
            (r" EQ \b\bc\[(x)", Some("[x]")),
            (r" EQ \b\lc\{\rc\)(a\,b)", Some("{a,b)")),
            (r" EQ \r(3,x)", Some("3√x")),
            (r" EQ \o(=,/)", Some("=/")),
            (r" EQ \s\do2(n)", Some("n")),
            (r" EQ \d\fo10()", None),
            (" PAGE ", None),
            (" EQUATION ", None),
            // Unclosed and nested past the depth limit: text, no panic.
            (r" EQ \f(1,(2", Some("1/(2")),
        ];
        for (code, want) in cases {
            assert_eq!(eq_field_text(code).as_deref(), want, "{code}");
        }
        let deep = format!(" EQ {}x{}", r"\s(".repeat(100), ")".repeat(100));
        assert!(eq_field_text(&deep).is_some_and(|t| t.contains('x')));
    }

    /// #1542: the field's text lands where the field stands in the
    /// paragraph; a field with a result keeps showing only that.
    #[test]
    fn eq_field_text_is_paragraph_text() {
        let mut para = ParaAccum::default();
        let fmt = CharFmt::default();
        let code = r" EQ \o\ad(\s\up 10(とうきょう),東京)";
        for ch in "Before "
            .chars()
            .chain(['\u{0013}'])
            .chain(code.chars())
            .chain(['\u{0015}'])
            .chain(" and ".chars())
            .chain(['\u{0013}'])
            .chain(" PAGE ".chars())
            .chain(['\u{0014}', '3', '\u{0015}'])
            .chain(['.'])
        {
            para.push(ch, fmt);
        }
        assert_eq!(para.plain(), "Before 東京 (とうきょう) and 3.");
    }

    /// #1545: a Word 6 file's text boxes — `PlcftxbxTxt` splits the story
    /// with CPs alone; `PlcfdoaMom`'s FDOAs say how many boxes each drawn
    /// object holds, in story order. A group's boxes are one range; the
    /// story no object claims (Word's dummy) is left for the body's end.
    #[test]
    fn word6_text_boxes_follow_their_objects() {
        let mut txbx = Vec::new();
        for cp in [0u32, 20, 31, 47, 76, 79] {
            txbx.extend_from_slice(&cp.to_le_bytes());
        }
        // Four objects at CPs 5, 9, 12, 40: none, one, two and one boxes.
        let mut doa = Vec::new();
        for cp in [5u32, 9, 12, 40, 50] {
            doa.extend_from_slice(&cp.to_le_bytes());
        }
        for count in [0u16, 1, 2, 1] {
            doa.extend_from_slice(&0xF000u32.to_le_bytes());
            doa.extend_from_slice(&count.to_le_bytes());
        }
        let (anchors, boxes) = word6_textboxes(&doa, &txbx, 1000, 77);
        assert_eq!(anchors, vec![(9, 2), (12, 3), (40, 4)]);
        assert_eq!(boxes.get(&2), Some(&(1000, 1020)));
        assert_eq!(boxes.get(&3), Some(&(1020, 1047)));
        assert_eq!(boxes.get(&4), Some(&(1047, 1076)));
        // The dummy, clamped to the story's length.
        assert_eq!(boxes.get(&(0x8000_0000 | 4)), Some(&(1076, 1077)));
        assert_eq!(boxes.len(), 4);
        // Truncated or absent tables: no boxes, no panic.
        assert!(word6_textboxes(&doa[..7], &txbx[..3], 0, 77).1.is_empty());
        let (anchors, boxes) = word6_textboxes(&[], &txbx, 0, 77);
        assert!(anchors.is_empty());
        assert_eq!(boxes.len(), 5);
    }

    #[test]
    fn word6_autonumbers_are_list_items() {
        // sprmPAnld operand: cb 52, nfc 0, 0 chars before, 1 after (`.`),
        // fHang, no font, hps 0, iStartAt 1, the indent / space / flag
        // bytes, then the 32-char rgch.
        let mut numbered = vec![12u8, 52, 0, 0, 1, 0x08, 0, 0, 0xFF, 0xFF, 0, 0, 1, 0];
        numbered.extend_from_slice(&[0; 8]);
        numbered.extend_from_slice(b".");
        numbered.extend_from_slice(&[0; 31]);
        let mut props = ParaProps::default();
        apply_word6_pap_sprms(&numbered, &mut props);
        let anld = props.anld.clone().expect("decoded");
        assert_eq!(
            anld,
            Anld {
                nfc: 0,
                start: 1,
                before: String::new(),
                after: ".".into()
            }
        );
        let mut bullets = vec![12u8, 52, 0xFF, 1, 0, 0x08, 0, 0, 1, 0, 0, 0, 1, 0];
        bullets.extend_from_slice(&[0; 8]);
        bullets.extend_from_slice(&[0xB7]);
        bullets.extend_from_slice(&[0; 31]);
        bullets.extend_from_slice(&[13, 11]);
        let mut bprops = ParaProps::default();
        apply_word6_pap_sprms(&bullets, &mut bprops);
        assert!(bprops.anld.as_ref().is_some_and(Anld::bullet));
        assert_eq!(bprops.anld_level, Some(11));

        let mut builder = NodeBuilder::new(ListTables::default());
        let mut doc = DoclingDocument::new("w6");
        let stis = vec![StyleDef::NONE; 16];
        let mut para = |text: &str, props: ParaProps, doc: &mut DoclingDocument| {
            builder.paragraph(
                text.into(),
                text.into(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                '\r',
                props,
                &stis,
                doc,
            );
        };
        para("Intro", ParaProps::default(), &mut doc);
        for t in ["One", "Two"] {
            para(t, props.clone(), &mut doc);
        }
        para("Between", ParaProps::default(), &mut doc);
        para("Again", props.clone(), &mut doc);
        for t in ["Dot", "Dash"] {
            para(t, bprops.clone(), &mut doc);
        }
        assert_eq!(
            doc.export_to_markdown(),
            "Intro\n\n1. One\n2. Two\n\nBetween\n\n1. Again\n\n- Dot\n- Dash\n"
        );
        let json = doc.export_to_json();
        assert!(json.contains("\"marker\": \"2.\""), "{json}");
        assert_eq!(json.matches("\"label\": \"list_item\"").count(), 5);
        assert_eq!(anld_number(2, 4), "iv");
        assert_eq!(anld_number(3, 28), "AB");
        assert_eq!(anld_number(1, 1994), "MCMXCIV");
    }

    /// #1119: a picture anchored in a table cell makes the cell rich — its
    /// paragraphs and pictures as blocks in a `rich_cell_group`, printed
    /// `<!-- image -->` in the cell's text, and a spanned cell's blocks at
    /// its first position only — where it used to be dropped; a table
    /// without pictures keeps no blocks at all.
    #[test]
    fn a_picture_in_a_table_cell_makes_it_rich() {
        let stis = vec![StyleDef::NONE; 16];
        let image = PictureImage {
            mimetype: "image/png".into(),
            width: 4,
            height: 4,
            data: vec![0x89, b'P', b'N', b'G'],
            dpi: PictureImage::DEFAULT_DPI,
            display_size: None,
        };
        let cell = ParaProps {
            in_table: true,
            ..ParaProps::default()
        };
        let row_end = |bounds: Vec<i16>| ParaProps {
            in_table: true,
            ttp: true,
            cell_bounds: Some(bounds),
            ..ParaProps::default()
        };
        let build = |with_picture: bool| {
            let mut builder = NodeBuilder::new(ListTables::default());
            let mut doc = DoclingDocument::new("cells");
            let mut para = |text: &str,
                            pictures: Vec<(bool, Option<PictureImage>)>,
                            mark: char,
                            props: ParaProps,
                            doc: &mut DoclingDocument| {
                builder.paragraph(
                    text.into(),
                    text.into(),
                    Vec::new(),
                    pictures,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    mark,
                    props,
                    &stis,
                    doc,
                );
            };
            para("Icon", Vec::new(), '\u{0007}', cell.clone(), &mut doc);
            para("Meaning", Vec::new(), '\u{0007}', cell.clone(), &mut doc);
            para(
                "",
                Vec::new(),
                '\u{0007}',
                row_end(vec![0, 100, 200]),
                &mut doc,
            );
            let pictures = if with_picture {
                vec![(true, Some(image.clone()))]
            } else {
                Vec::new()
            };
            para("Wide", pictures, '\u{0007}', cell.clone(), &mut doc);
            para("", Vec::new(), '\u{0007}', row_end(vec![0, 200]), &mut doc);
            para("After", Vec::new(), '\r', ParaProps::default(), &mut doc);
            doc
        };
        let table = |doc: &DoclingDocument| match &doc.nodes()[0] {
            Node::Table(t) => t.clone(),
            other => panic!("{other:?}"),
        };

        let plain = table(&build(false));
        assert!(plain.cell_blocks.is_none(), "{:?}", plain.cell_blocks);
        assert_eq!(plain.rows[1], ["Wide", "Wide"]);

        let doc = build(true);
        let t = table(&doc);
        assert_eq!(
            t.rows[1],
            ["<!-- image -->\n\nWide", "<!-- image -->\n\nWide"]
        );
        let blocks = t.cell_blocks.as_ref().expect("a rich cell");
        assert!(blocks[0].iter().all(Vec::is_empty));
        assert!(blocks[1][1].is_empty(), "the span's continuation");
        let [Node::Group { children, .. }] = blocks[1][0].as_slice() else {
            panic!("{:?}", blocks[1][0]);
        };
        assert!(matches!(
            children.as_slice(),
            [Node::Picture { image: Some(_), .. }, Node::Paragraph { text }] if text == "Wide"
        ));
        assert!(doc
            .export_to_markdown()
            .contains("| <!-- image -->  Wide |"));
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let group = &json["groups"][0];
        assert_eq!(group["name"], "rich_cell_group_1_0_1");
        assert_eq!(group["parent"]["$ref"], "#/tables/0");
        assert_eq!(json["pictures"][0]["parent"]["$ref"], "#/groups/0");
        let wide = json["tables"][0]["data"]["table_cells"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["start_row_offset_idx"] == 1)
            .unwrap()
            .clone();
        assert_eq!(wide["text"], "Wide");
        assert_eq!(wide["ref"]["$ref"], "#/groups/0");
        assert_eq!(wide["col_span"], 2);
    }

    /// #700: the ticket's fixtures — a numbered and a bulleted list inside
    /// a table cell of a Word 6.0/95 file — print their markers in the
    /// cell as the `.docx` twin's rich cell does (`1. … 2. …`, `- …`).
    #[test]
    fn word6_list_markers_reach_the_cell() {
        let convert = |name: &str| {
            let path = format!(
                "{}/tests/data/doc/sources/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let bytes = std::fs::read(&path).expect("fixture exists");
            DocBackend::default()
                .convert(&SourceDocument::from_bytes(name, InputFormat::Doc, bytes))
                .expect("converts")
                .export_to_markdown()
        };
        let md = convert("word6_lists.doc");
        assert!(
            md.contains(
                "Alpha Bravo Charlie De  1. Echo Foxtrot Go 2. Hotel Alpha Bravo 3. Charlie \
                 Delta Ech 4. Foxtrot G 5. Hotel Alp 6. Bravo Cha"
            ),
            "{md}"
        );
        let md = convert("word6_bullets.doc");
        assert!(md.contains("- Golf Hotel Alpha"), "{md}");
        assert!(md.contains("- Alpha Bravo Charlie Delta Ech"), "{md}");
        assert!(!md.contains("1."), "{md}");
    }

    /// A `tests/data/doc/sources` fixture converted through the backend.
    fn converted(name: &str) -> DoclingDocument {
        let path = format!(
            "{}/tests/data/doc/sources/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        DocBackend::default()
            .convert(&SourceDocument::from_bytes(name, InputFormat::Doc, bytes))
            .expect("converts")
    }

    /// #824: a custom paragraph style based on a built-in heading style —
    /// the ticket's "SectionTitleL1" on Heading 1, "SectionTitleL2" on
    /// Heading 2 and "SubSectionTitleL2" two hops up — is a heading of that
    /// level, as the `.docx` twin's `w:basedOn` makes it there; the body
    /// paragraphs under them stay text. The two-hop style is a heading here
    /// where the `.docx` backend (one hop, docling's) prints bold text.
    #[test]
    fn heading_styles_inherit_through_the_based_on_chain() {
        // docling#4480: with `use_outline_level_for_headings` off, an outline
        // level alone makes no heading; a heading style (by `sti`, here one
        // hop up the chain) still does.
        let mut stis = vec![StyleDef::NONE; 3];
        stis[1] = StyleDef {
            sti: 1,
            ..StyleDef::NONE
        };
        stis[2] = StyleDef {
            sti: 0xFFE,
            outline: Some(0),
            base: 0x0FFF,
            ..StyleDef::NONE
        };
        assert_eq!(style_heading_level(&stis, 2), Some(2));
        let off = style_outlines(stis.clone(), false);
        assert_eq!(style_heading_level(&off, 2), None);
        assert_eq!(style_heading_level(&off, 1), Some(2));
        assert_eq!(style_heading_level(&style_outlines(stis, true), 2), Some(2));

        let doc = converted("doc_inherited_heading_styles.doc");
        let headings: Vec<(u8, &str)> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Heading { level, text } => Some((*level, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            headings,
            [
                (2, "1. Main Specification Section"),
                (3, "1.1. Architecture Subsection"),
                (3, "1.2. Two-Hop Inherited Subsection"),
            ]
        );
        let md = doc.export_to_markdown();
        assert!(
            md.starts_with("## 1. Main Specification Section\n\nFirst body"),
            "{md}"
        );
        assert_eq!(md.matches("\n### 1.").count(), 2, "{md}");
        // A chain that never reaches a heading, or opts out with outline
        // level 9, is body text; a cyclic one ends at the hop limit.
        let mut stis = vec![StyleDef::NONE; 6];
        stis[1] = StyleDef {
            sti: 1,
            ..StyleDef::NONE
        };
        stis[2] = StyleDef {
            base: 1,
            ..StyleDef::NONE
        };
        stis[3] = StyleDef {
            base: 2,
            ..StyleDef::NONE
        };
        stis[4] = StyleDef {
            base: 1,
            outline: Some(9),
            ..StyleDef::NONE
        };
        stis[5] = StyleDef {
            base: 5,
            ..StyleDef::NONE
        };
        assert_eq!(style_heading_level(&stis, 3), Some(2));
        assert_eq!(style_heading_level(&stis, 4), None);
        assert_eq!(style_heading_level(&stis, 5), None);
        assert_eq!(style_heading_level(&stis, 0), None);
    }

    /// #825: cells whose PAPX is a `sprmPHugePapx` into the Data stream —
    /// the ticket's 3×2 table with row 2 stored that way — stay in their
    /// table: one table and one paragraph, as the `.docx` twin has; before,
    /// row 2's cells fell out as text between two one-row tables. The rows
    /// are the file's own: its generator gave row 1's end mark `fInTable`
    /// without `fTtp`, which by Word's rules is an empty cell, so rows 1
    /// and 2 read as one five-cell row (LibreOffice garbles the same file).
    #[test]
    fn huge_papx_keeps_the_row_in_its_table() {
        let doc = converted("doc_huge_papx_table.doc");
        let tables: Vec<Vec<Vec<String>>> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Table(t) => Some(t.rows.iter().map(|r| r.to_vec()).collect()),
                _ => None,
            })
            .collect();
        assert_eq!(tables.len(), 1, "{tables:?}");
        let cells: Vec<&str> = tables[0]
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|c| !c.is_empty())
            .collect();
        assert_eq!(
            cells,
            [
                "Row 1 Col 1",
                "Row 1 Col 2",
                "Row 2 Col 1",
                "Row 2 Col 2",
                "Row 3 Col 1",
                "Row 3 Col 2"
            ]
        );
        assert_eq!(tables[0].len(), 2, "{tables:?}");
        let texts = doc
            .nodes()
            .iter()
            .filter(|n| matches!(n, Node::Paragraph { .. }))
            .count();
        assert_eq!(texts, 1);
        // The sprm itself: a PrcData in `data` carrying `sprmPFInTable`.
        let data = [0u8, 0, 6, 0, 0x16, 0x24, 1, 0x17, 0x24, 1];
        let grpprl = [0x46u8, 0x66, 2, 0, 0, 0];
        let mut props = ParaProps::default();
        apply_pap_sprms(&grpprl, &mut props, &data);
        assert!(props.in_table && props.ttp);
        // An offset outside the stream reads nothing.
        let mut props = ParaProps::default();
        apply_pap_sprms(&[0x46u8, 0x66, 0xFF, 0, 0, 0], &mut props, &data);
        assert!(!props.in_table);
    }

    /// #828: a Word 6.0 "List Bullet"-style list — the `sprmPAnld` in the
    /// style's PAPX UPX, the paragraphs carrying only the `istd` — prints
    /// its items as the `.docx` twin's bullets, not as body text.
    #[test]
    fn word6_style_defined_lists_are_list_items() {
        let doc = converted("word6_style_lists.doc");
        assert_eq!(
            doc.export_to_markdown(),
            "Style-defined bullet list:\n\n- First style bullet item\n- Second style bullet item\n- \
             Third style bullet item\n"
        );
        let json = doc.export_to_json();
        assert_eq!(json.matches("\"label\": \"list_item\"").count(), 3);
        // The style chain: a paragraph of a style based on the list style
        // inherits the autonumber; its own level wins over the style's.
        let mut bullets = vec![12u8, 52, 0xFF, 1, 0, 0x08, 0, 0, 1, 0, 0, 0, 1, 0];
        bullets.extend_from_slice(&[0; 8]);
        bullets.extend_from_slice(&[0xB7]);
        bullets.extend_from_slice(&[0; 31]);
        let mut props = ParaProps::default();
        apply_word6_pap_sprms(&bullets, &mut props);
        let mut stis = vec![StyleDef::NONE; 4];
        stis[1] = StyleDef {
            anld: props.anld.clone(),
            anld_level: Some(2),
            ..StyleDef::NONE
        };
        stis[2] = StyleDef {
            base: 1,
            ..StyleDef::NONE
        };
        let (anld, level) = style_anld(&stis, 2).expect("inherited");
        assert!(anld.bullet());
        assert_eq!(level, Some(2));
        assert!(style_anld(&stis, 3).is_none());
    }

    /// #832: a Word 6.0 inline picture — `sprmCPicLocation` with its count
    /// byte, the PICF in the WordDocument stream, a bare WMF after the
    /// header — comes out with its image, as the `.docx` twin's PNG does.
    #[cfg(feature = "metafile")] // a WMF rasterizes through resvg, as in `metafile.rs` (#1428)
    #[test]
    fn word6_inline_pictures_keep_their_image() {
        let doc = converted("word6_inline_picture.doc");
        let pictures: Vec<bool> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Picture { image, .. } => Some(image.is_some()),
                _ => None,
            })
            .collect();
        assert_eq!(pictures, [true]);
        let json = doc.export_to_json();
        assert!(json.contains("data:image/png;base64,"), "{json}");
        assert_eq!(
            doc.export_to_markdown(),
            "Paragraph before inline picture.\n\n<!-- image -->\n\nParagraph after inline picture.\n"
        );
        // The CHPX of the ticket's anchor run: sprmCFSpec, then
        // sprmCPicLocation `44 04 00 0a 00 00` — fc 0xa00.
        let mut fmt = CharFmt::default();
        apply_word6_chp_sprms(&[0x75, 1, 0x44, 4, 0, 0x0a, 0, 0], &mut fmt);
        assert_eq!(fmt.pic_fc, Some(0xa00));
    }

    /// #699: the annotation story — a comment on the body paragraph (the
    /// ticket's repro) — is a notes-layer `comment_section` group with
    /// docling's `[author: … (initials), time: …]: text` note and a
    /// `comments` back-reference on the paragraph, as the `.docx` twin's; the
    /// Markdown leaves it out as before.
    #[test]
    fn comments_are_notes_layer_sections() {
        let path = format!(
            "{}/tests/data/doc/sources/doc_comment.doc",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let doc = DocBackend::default()
            .convert(&SourceDocument::from_bytes(
                "c.doc",
                InputFormat::Doc,
                bytes,
            ))
            .expect("converts");
        assert_eq!(
            doc.export_to_markdown().trim(),
            "Body paragraph with comment."
        );
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let groups = json["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0]["label"], "comment_section");
        assert_eq!(groups[0]["name"], "comment-0");
        assert_eq!(groups[0]["content_layer"], "notes");
        let note = &json["texts"][1];
        assert_eq!(note["parent"]["$ref"], "#/groups/0");
        assert_eq!(note["content_layer"], "notes");
        // The date from `AtrdExtra` (Word COM wrote a 2002+ FIB): the
        // `.docx` twin's `2026-10-14T09:31:00.000+00:00` without the zone
        // a DTTM does not carry.
        assert_eq!(
            note["text"],
            "[author: Author Anon (AA), time: 2026-10-14T09:31:00.000]: MARK_COMMENT: This is an \
             annotation by author."
        );
        assert_eq!(json["texts"][0]["comments"][0]["$ref"], "#/groups/0");
        assert_eq!(dttm_to_iso(0).as_deref(), None);
        // 2026-10-14 09:31: minutes 31, hour 9, day 14, month 10, year 126.
        let v = 31 | (9 << 6) | (14 << 11) | (10 << 16) | (126 << 20);
        assert_eq!(dttm_to_iso(v).as_deref(), Some("2026-10-14T09:31:00.000"));
    }

    /// #697: a section without a title page and a document without facing
    /// pages show their default header and footer only — the first-page
    /// and even-page stories the file keeps are leftovers Word ignores,
    /// as the `.docx` twin's `headerReference`s are without `titlePg` /
    /// `evenAndOddHeaders`. The furniture is the DOCX backend's shape: a
    /// `page header` and a `page footer` section of `text` items.
    #[test]
    fn unused_first_and_even_stories_are_not_emitted() {
        let path = format!(
            "{}/tests/data/doc/sources/doc_header_variants.doc",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let doc = DocBackend::default()
            .convert(&SourceDocument::from_bytes(
                "h.doc",
                InputFormat::Doc,
                bytes,
            ))
            .expect("converts");
        assert_eq!(doc.export_to_markdown().trim(), "Body paragraph");
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(
            furniture_of(&json),
            [
                ("page header", "HEADER_DEFAULT"),
                ("page footer", "FOOTER_DEFAULT")
            ]
        );
        let groups = json["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["label"], "section");
        assert_eq!(groups[0]["content_layer"], "furniture");
        assert_eq!(groups[0]["parent"]["$ref"], "#/body");
        assert!(!doc.export_to_json().contains("UNUSED"));
    }

    /// #567: prose is Markdown-escaped like the DOCX backend's — `OBJ_DIR`
    /// becomes `OBJ\_DIR` in the Markdown (the reporter's Word 2.133 and
    /// DOCX outputs), and the JSON export restores the raw text.
    #[test]
    fn underscores_are_escaped_in_prose() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/doc/sources/doc_underscores.doc");
        let bytes = std::fs::read(path).expect("fixture");
        let src = SourceDocument::from_bytes("u", InputFormat::Doc, bytes);
        let doc = DocBackend::default().convert(&src).expect("converts");
        assert_eq!(
            doc.export_to_markdown(),
            "Identifiers: OBJ\\_DIR, MER\\_BAX, LO\\_SNO02, plain text.\n"
        );
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(
            json["texts"][0]["text"],
            "Identifiers: OBJ_DIR, MER_BAX, LO_SNO02, plain text."
        );
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let src = SourceDocument::from_bytes("x.doc", InputFormat::Doc, vec![0u8; 128]);
        assert!(DocBackend::default().convert(&src).is_err());
    }

    #[test]
    fn extracts_inline_and_floating_images_with_bytes() {
        let doc = DocBackend::default()
            .convert(&fixture("docx_grouped_images.doc"))
            .expect("converts");
        let images: Vec<_> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Picture { image, .. } => Some(image),
                _ => None,
            })
            .collect();
        // 2 grouped + 2 wrapped (floating, via PlcfSpa → Escher pib → delay
        // stream) + 2 inline (Data-stream PICF) — and every one decodable.
        assert_eq!(images.len(), 6, "expected 6 pictures: {:?}", doc.nodes());
        assert!(
            images.iter().all(|i| i.is_some()),
            "every picture should carry decoded bytes"
        );
        let img = images[0].as_ref().unwrap();
        assert!(img.width > 0 && img.height > 0 && !img.data.is_empty());
    }

    /// #566: a flat Word for Windows 2.0 file (`wIdent` 0xA5DB) converts —
    /// paragraphs, the 4 × 3 table through the `\r\x07` cell marks and the
    /// row-end PAPX, bold / italic from the CHPX — to the Markdown Word's own
    /// `.docx` re-save of it converts to; the sniffer knows the header too.
    #[test]
    fn word2_flat_file_converts_like_its_docx_resave() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/doc/sources/word2_pcjs.doc");
        let bytes = std::fs::read(path).expect("fixture");
        assert!(is_word2(&bytes));
        assert_eq!(crate::sniff::detect(&bytes), Some(InputFormat::Doc));
        let src = SourceDocument::from_bytes("word2", InputFormat::Doc, bytes.clone());
        let doc = DocBackend::default().convert(&src).expect("converts");
        let md = doc.export_to_markdown();
        assert_eq!(
            md.trim_end(),
            "This IS a dummy word document\n\n1.\tsdfsdf\n\n2.\tsdfsdf\n\n3.\tlorem\n\n4.\tipsum\n\n\
             **BOLD TEXT**\n\n***Italic text***\n\n***Underligned***\n\n\
             | Animals     | testa     | testb     |\n\
             |-------------|-----------|-----------|\n\
             | cat         | loremtab  | ipsumtab  |\n\
             | dog         | testacell | testbcell |\n\
             | empty cells |           |           |"
        );
        // A fast-saved file is refused with a reason, not a container error.
        let mut complex = bytes;
        complex[0x0A] |= 0x04;
        let err = DocBackend::default()
            .convert(&SourceDocument::from_bytes("c", InputFormat::Doc, complex))
            .unwrap_err()
            .to_string();
        assert!(err.contains("fast-saved"), "{err}");
    }

    /// #573: a Word 2.0 paragraph in a standard heading style (`stc` 254 =
    /// heading 1) converts to the heading its `.docx` normalization gives
    /// (`##`, docling's level for "heading 1"); the stylesheet's based-on
    /// chain lifts a user style based on a heading too, and the rest stay
    /// body text.
    #[test]
    fn word2_heading_styles_are_headings() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/doc/sources/word2_heading_styles.doc");
        let bytes = std::fs::read(path).expect("fixture");
        let styles = word2_styles(&bytes);
        assert_eq!(styles[254].sti, 1);
        assert_eq!(styles[253].sti, 2);
        assert_eq!(styles[246].sti, 9);
        for stc in [0u8, 1, 2, 222, 255] {
            assert_eq!(styles[stc as usize].sti, 0x0FFF, "stc {stc}");
        }
        let src = SourceDocument::from_bytes("w2", InputFormat::Doc, bytes);
        let md = DocBackend::default()
            .convert(&src)
            .expect("converts")
            .export_to_markdown();
        let headings: Vec<&str> = md.lines().filter(|l| l.starts_with('#')).collect();
        assert_eq!(
            headings,
            ["## HEADING NUMBER ONE TITLE", "## HEADING NUMBER"],
            "{md}"
        );
        // A synthesized stylesheet: user style 7 based on heading 3 (stc 252)
        // is a heading 3; one based on Normal (0) is not; a slot whose base
        // is itself stays plain. Layout: cstcStd 0 → stcp == stc.
        let mut fib = vec![0u8; 0x70];
        fib[0..2].copy_from_slice(&0xA5DBu16.to_le_bytes());
        let stsh_at = fib.len() as u32;
        let mut stsh = Vec::new();
        stsh.extend_from_slice(&0u16.to_le_bytes()); // cstcStd
        for block in [vec![0xFFu8; 9], vec![0xFF; 9], vec![0xFF; 9]] {
            stsh.extend_from_slice(&((block.len() + 2) as u16).to_le_bytes());
            stsh.extend_from_slice(&block);
        }
        stsh.extend_from_slice(&9u16.to_le_bytes()); // iMac
        for stc in 0u8..9 {
            let base = match stc {
                7 => 252,
                8 => 0,
                _ => stc,
            };
            stsh.extend_from_slice(&[0, base]); // stcNext, stcBase
        }
        fib[0x5E..0x62].copy_from_slice(&stsh_at.to_le_bytes());
        fib[0x62..0x64].copy_from_slice(&(stsh.len() as u16).to_le_bytes());
        fib.extend_from_slice(&stsh);
        let styles = word2_styles(&fib);
        assert_eq!(styles[7].sti, 3);
        assert_eq!(styles[8].sti, 0x0FFF);
        assert_eq!(styles[0].sti, 0x0FFF);
        assert_eq!(styles[252].sti, 3);
        // No stylesheet at all: the standard codes still read as headings.
        assert_eq!(word2_styles(&[0xDB, 0xA5])[254].sti, 1);
    }

    /// The PAPX sprm patterns the sample's cells and row ends carry.
    #[test]
    fn word2_papx_table_flags() {
        let cell = [0, 0, 0, 0, 0, 0, 0, 0x11];
        assert_eq!(word2_table_flags(&cell), (true, false));
        let row_end = [0, 0, 0, 0, 0, 0, 0, 0x18, 1, 0x19, 1, 0x94, 0x6c];
        assert_eq!(word2_table_flags(&row_end), (true, true));
        let plain = [0, 0, 0, 0, 0, 0, 0];
        assert_eq!(word2_table_flags(&plain), (false, false));
        assert!(!is_word2(b"\xd0\xcf\x11\xe0 not word 2"));
    }

    /// #641: a paragraph's list comes from its PAPX or, failing that, its
    /// style's based-on chain — `ilfo` and `ilvl` inherited independently,
    /// an explicit `sprmPIlfo` 0 ending the search as "no list", a cyclic
    /// chain ending it too.
    #[test]
    fn style_numbering_resolves_through_the_based_on_chain() {
        let style = |ilfo: Option<u16>, ilvl: Option<u8>, base: u16| StyleDef {
            ilfo,
            ilvl,
            base,
            ..StyleDef::NONE
        };
        // 0 Normal; 1 heading 1 (list 1, level 0); 2 heading 2 based on 1
        // with only its level; 3 a user style based on 2 with nothing; 4 a
        // style in a two-member cycle; 5 its partner.
        let stis = vec![
            style(None, None, 0x0FFF),
            style(Some(1), Some(0), 0),
            style(None, Some(1), 1),
            style(None, None, 2),
            style(None, None, 5),
            style(None, Some(2), 4),
        ];
        let para = |istd: u16, ilfo: Option<u16>, ilvl: Option<u8>| ParaProps {
            istd,
            ilfo,
            ilvl,
            ..ParaProps::default()
        };
        assert_eq!(resolve_numbering(&para(0, None, None), &stis), None);
        assert_eq!(resolve_numbering(&para(1, None, None), &stis), Some((1, 0)));
        // heading 2 takes the list from heading 1 and keeps its own level.
        assert_eq!(resolve_numbering(&para(2, None, None), &stis), Some((1, 1)));
        assert_eq!(resolve_numbering(&para(3, None, None), &stis), Some((1, 1)));
        // The paragraph's own sprms win: another list, or none at all.
        assert_eq!(
            resolve_numbering(&para(2, Some(7), None), &stis),
            Some((7, 1))
        );
        assert_eq!(
            resolve_numbering(&para(2, Some(7), Some(3)), &stis),
            Some((7, 3))
        );
        assert_eq!(resolve_numbering(&para(1, Some(0), None), &stis), None);
        // A level without a list is no list; the cycle ends.
        assert_eq!(resolve_numbering(&para(4, None, None), &stis), None);
        assert_eq!(resolve_numbering(&para(9, None, None), &stis), None);
    }

    /// #641: a heading in a style whose list level numbers visibly carries
    /// docling's heading number; a `none` (0xFF) or bullet level leaves the
    /// text as is, and the heading never becomes a list item.
    #[test]
    fn numbered_heading_styles_prefix_the_heading_text() {
        let lists = |nfc: u8| {
            let lvl = |template: Vec<LvlPart>| LvlInfo {
                nfc,
                start: 1,
                template,
            };
            ListTables {
                lfo_lsids: vec![42],
                lists: std::iter::once((
                    42,
                    vec![
                        lvl(vec![LvlPart::Level(0)]),
                        lvl(vec![
                            LvlPart::Level(0),
                            LvlPart::Text(".".into()),
                            LvlPart::Level(1),
                        ]),
                    ],
                ))
                .collect(),
            }
        };
        let stis = vec![
            StyleDef::NONE,
            StyleDef {
                sti: 1,
                ilfo: Some(1),
                ilvl: Some(0),
                ..StyleDef::NONE
            },
            StyleDef {
                sti: 2,
                ilvl: Some(1),
                base: 1,
                ..StyleDef::NONE
            },
        ];
        let render = |nfc: u8| {
            let mut builder = NodeBuilder::new(lists(nfc));
            let mut doc = DoclingDocument::new("t");
            for (istd, text) in [
                (1, "Introduction"),
                (2, "Context"),
                (2, "Goal"),
                (1, "Design"),
            ] {
                let props = ParaProps {
                    istd,
                    ..ParaProps::default()
                };
                builder.paragraph(
                    text.into(),
                    text.into(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    '\r',
                    props,
                    &stis,
                    &mut doc,
                );
            }
            doc.export_to_markdown().trim_end().to_string()
        };
        assert_eq!(
            render(0x00),
            "## 1 Introduction\n\n### 1.1 Context\n\n### 1.2 Goal\n\n## 2 Design"
        );
        for nfc in [0xFF, 0x17] {
            assert_eq!(
                render(nfc),
                "## Introduction\n\n### Context\n\n### Goal\n\n## Design",
                "nfc {nfc:#x}"
            );
        }
    }

    #[test]
    fn word6_declared_lengths_past_stream_do_not_fabricate_nuls() {
        let mut word = vec![0u8; 0x208];
        word[0..2].copy_from_slice(&0xA5DCu16.to_le_bytes());
        word[2..4].copy_from_slice(&105u16.to_le_bytes());
        word[0x18..0x1C].copy_from_slice(&0x200u32.to_le_bytes()); // fcMin
        word[0x1C..0x20].copy_from_slice(&500_000_000u32.to_le_bytes()); // fcMac
        word[0x34..0x38].copy_from_slice(&10_000_000u32.to_le_bytes()); // ccpText
        word[0x200..0x208].copy_from_slice(b"Hello!!\r");

        let doc = convert_word6("trunc.doc", &word, 0, None, true).expect("converts");
        let text: String = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello!!");
    }

    /// #1518: the character sets that name a single-byte page, a style's
    /// font through its based-on chain, and a font table cut short.
    #[test]
    fn word6_fonts_name_their_code_page() {
        let page = |chs: u8| match FontPage::of(chs) {
            FontPage::Page(p) => p,
            _ => panic!("charset {chs} has a page"),
        };
        for (chs, b, want) in [
            (204, 0xCF, 'П'),
            (238, 0xA3, 'Ł'),
            (161, 0xEA, 'κ'),
            (162, 0xFE, 'ş'),
            (186, 0xF0, 'š'),
            (177, 0xE0, 'א'),
            (204, b'a', 'a'),
        ] {
            assert_eq!(page(chs).decode(b), want, "charset {chs}");
        }
        // 0xAA is no letter of windows-1253: windows-1252's stays.
        assert_eq!(page(161).decode(0xAA), 'ª');
        assert!(matches!(FontPage::of(0), FontPage::Ansi));
        assert!(matches!(FontPage::of(2), FontPage::Fixed));
        assert!(matches!(FontPage::of(128), FontPage::Fixed));

        let mut table = vec![0, 0];
        for chs in [0, 204] {
            table.extend_from_slice(&[7, 0x16, 0x90, 1, chs, 0, b'A', 0]);
        }
        let pages = word6_font_pages(&table);
        assert!(matches!(pages[..], [FontPage::Ansi, FontPage::Page(_)]));
        // Cut in the second font, only a Western one is left.
        assert!(word6_font_pages(&table[..12]).is_empty());
        assert!(word6_font_pages(&[]).is_empty());

        let mut stis = vec![StyleDef::NONE; 3];
        stis[0].ftc = Some(4);
        stis[1].base = 0;
        stis[2].base = 2;
        assert_eq!(style_font(&stis, 1), Some(4));
        assert_eq!(style_font(&stis, 2), None);
        assert_eq!(style_font(&stis, 9), None);
    }

    #[test]
    fn piece_table_clamps_to_stream_and_caps_total_cps() {
        // (a) Single piece declaring cp_end = 10_000_000 past a 16-byte stream.
        let mut clx = vec![0x02];
        let lcb = 4 + 12u32;
        clx.extend_from_slice(&lcb.to_le_bytes());
        clx.extend_from_slice(&0u32.to_le_bytes());
        clx.extend_from_slice(&10_000_000u32.to_le_bytes());
        let mut pcd = [0u8; 8];
        let fc_compressed = 0x4000_0000u32 | (4 * 2); // compressed byte offset 4
        pcd[2..6].copy_from_slice(&fc_compressed.to_le_bytes());
        clx.extend_from_slice(&pcd);

        let pieces = parse_piece_table(&clx, 16, None).expect("parses");
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].cp_start, 0);
        assert_eq!(pieces[0].cp_end, 12);

        // (b) Many pieces reusing fc = 0 on a 64-byte stream (cap is max(2 * 64, 1024) = 1024).
        let n = 50usize;
        let lcb = (4 + n * 12) as u32;
        let mut clx = vec![0x02];
        clx.extend_from_slice(&lcb.to_le_bytes());
        for i in 0..=n {
            clx.extend_from_slice(&((i * 64) as u32).to_le_bytes());
        }
        for _ in 0..n {
            let mut pcd = [0u8; 8];
            pcd[2..6].copy_from_slice(&0x4000_0000u32.to_le_bytes());
            clx.extend_from_slice(&pcd);
        }
        let pieces = parse_piece_table(&clx, 64, None).expect("parses");
        let total: u64 = pieces.iter().map(|p| p.cp_end - p.cp_start).sum();
        assert_eq!(total, 1024);

        // piece_char returns None past EOF instead of synthesizing NULs / U+FFFD.
        let p_comp = Piece {
            cp_start: 0,
            cp_end: 10,
            fc: 0,
            compressed: true,
        };
        assert_eq!(piece_char(b"ab", &p_comp, 2), None);
        let p_wide = Piece {
            cp_start: 0,
            cp_end: 10,
            fc: 0,
            compressed: false,
        };
        assert_eq!(piece_char(b"abc", &p_wide, 1), None);
    }

    #[test]
    fn non_monotonic_story_plcs_and_duplicate_textbox_anchors_emit_once() {
        // PlcftxbxTxt: [0, 10, 0, 10, 0] with lids 1 and 2 — second range overlaps first.
        let mut txbx = Vec::new();
        for cp in [0u32, 10, 0] {
            txbx.extend_from_slice(&cp.to_le_bytes());
        }
        let mut f1 = [0u8; 22];
        f1[14..18].copy_from_slice(&1u32.to_le_bytes());
        let mut f2 = [0u8; 22];
        f2[14..18].copy_from_slice(&2u32.to_le_bytes());
        txbx.extend_from_slice(&f1);
        txbx.extend_from_slice(&f2);
        let map = parse_textboxes(&txbx, 100, 10);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&1), Some(&(100, 110)));

        // Non-monotonic PlcfHdd and duplicate floating textbox anchor (spid 1).
        let text = b"Header\rBoxText\r\x08\x08\r";
        let pieces = [Piece {
            cp_start: 0,
            cp_end: text.len() as u64,
            fc: 0,
            compressed: true,
        }];
        let mut textboxes = HashMap::new();
        textboxes.insert(1u32, (7u64, 15u64));
        let spa = vec![(15u64, 1u32), (16u64, 1u32)];
        let lists = ListTables::default();
        let drawings = Drawings::default();
        let story = Story {
            format: DocFormat::Word97,
            word: text,
            pieces: &pieces,
            bte: &[],
            btec: &[],
            stis: &[],
            data: &[],
            spa: &spa,
            drawings: &drawings,
            textboxes,
            placed: Default::default(),
            fonts: &[],
            pages: &[],
            lists: &lists,
            comment_cps: &[],
            track_changes: None,
            bookmarks: HashMap::new(),
            anchor_cps: Vec::new(),
        };
        let mut cache = ChpxCache::default();
        let mut doc = DoclingDocument::new("t");
        story.walk(&mut cache, 15, text.len() as u64, true, &mut doc);
        let box_count = doc
            .nodes()
            .iter()
            .filter(|n| matches!(n, Node::Group { name: Some(nm), .. } if nm == "textbox"))
            .count();
        assert_eq!(box_count, 1);

        // Two sections' odd-header slots (slot 1) claiming the same non-monotonic range [0, 7].
        let mut hdd_cps = [0u32; 19];
        hdd_cps[7] = 0;
        hdd_cps[8] = 7;
        hdd_cps[13] = 0;
        hdd_cps[14] = 7;
        let hdd: Vec<u8> = hdd_cps.iter().flat_map(|v| v.to_le_bytes()).collect();
        let boxes = HeaderBoxes {
            anchors: Vec::new(),
            stories: HashMap::new(),
        };
        let shown = StorySelection {
            title_pages: vec![false, false],
            facing_pages: false,
        };
        let hf = header_footer_texts(&story, &mut cache, &hdd, 0, 7, &boxes, &shown);
        assert_eq!(hf, vec![(false, vec!["Header".to_string()])]);

        // Non-monotonic PlcfFndTxt: two notes claiming [0, 7].
        let fnd_refs = vec![0u8; 4 + 2 * 6];
        let fnd_txt: Vec<u8> = [0u32, 7, 7].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(
            note_texts(&story, &mut cache, &fnd_refs, &fnd_txt, 0, 7),
            vec!["Header".to_string()]
        );
        let fnd_txt_dup: Vec<u8> = [0u32, 7, 0, 7]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        // With 3 refs (0..7, 7..0, 0..7) only the first emits.
        let fnd_refs3 = vec![0u8; 4 + 3 * 6];
        assert_eq!(
            note_texts(&story, &mut cache, &fnd_refs3, &fnd_txt_dup, 0, 7),
            vec!["Header".to_string()]
        );
    }

    /// A surrogate pair is one character, also when a fast save cut it in
    /// two pieces; half of one is U+FFFD and takes nothing with it.
    #[test]
    fn surrogate_pairs_are_one_character() {
        let units: Vec<u16> = "a🎉b🎯".encode_utf16().chain([0xD83C, 0x63]).collect();
        let mut word: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        word.extend_from_slice(&0xDF89u16.to_le_bytes());
        word.extend_from_slice(&0xD83Cu16.to_le_bytes());
        let piece = |cp_start: u64, cp_end: u64| Piece {
            cp_start,
            cp_end,
            fc: cp_start * 2,
            compressed: false,
        };
        // The cut at CP 2 is inside the first emoji.
        let pieces = [piece(0, 2), piece(2, 10)];
        let lists = ListTables::default();
        let drawings = Drawings::default();
        let story = Story {
            format: DocFormat::Word97,
            word: &word,
            pieces: &pieces,
            bte: &[],
            btec: &[],
            stis: &[],
            data: &[],
            spa: &[],
            drawings: &drawings,
            textboxes: HashMap::new(),
            placed: Default::default(),
            fonts: &[],
            pages: &[],
            lists: &lists,
            comment_cps: &[],
            track_changes: None,
            bookmarks: HashMap::new(),
            anchor_cps: Vec::new(),
        };
        let mut got = Vec::new();
        story.for_each_char(0, 10, |cp, ch, fc| {
            assert_eq!(fc, cp * 2);
            got.push((cp, ch));
        });
        assert_eq!(
            got,
            [
                (0, 'a'),
                (1, '🎉'),
                (3, 'b'),
                (4, '🎯'),
                (6, '\u{FFFD}'),
                (7, 'c'),
                (8, '\u{FFFD}'),
                (9, '\u{FFFD}'),
            ]
        );
    }

    #[test]
    fn story_walk_and_paragraphs_skip_piece_gaps() {
        let word = b"Hello\rWorld!\r";
        // Piece 0: cp 0..6 -> fc 0 ("Hello\r")
        // Piece 1: cp 6..1_000_000_006 -> fc 999_999 (out of bounds, skipped)
        // Piece 2: cp 1_000_000_006..1_000_000_013 -> fc 6 ("World!\r")
        let mut clx = vec![0x02];
        let lcb = (4 + 3 * 12) as u32;
        clx.extend_from_slice(&lcb.to_le_bytes());
        for cp in [0u32, 6, 1_000_000_006, 1_000_000_013] {
            clx.extend_from_slice(&cp.to_le_bytes());
        }
        for fc in [0u32, 999_999, 6] {
            let mut pcd = [0u8; 8];
            let fc_raw = 0x4000_0000u32 | (fc * 2);
            pcd[2..6].copy_from_slice(&fc_raw.to_le_bytes());
            clx.extend_from_slice(&pcd);
        }
        let pieces = parse_piece_table(&clx, word.len(), None).expect("parses");
        assert_eq!(pieces.len(), 2);

        let lists = ListTables::default();
        let drawings = Drawings::default();
        let story = Story {
            format: DocFormat::Word97,
            word,
            pieces: &pieces,
            bte: &[],
            btec: &[],
            stis: &[],
            data: &[],
            spa: &[],
            drawings: &drawings,
            textboxes: HashMap::new(),
            placed: Default::default(),
            fonts: &[],
            pages: &[],
            lists: &lists,
            comment_cps: &[],
            track_changes: None,
            bookmarks: HashMap::new(),
            anchor_cps: Vec::new(),
        };
        let mut cache = ChpxCache::default();
        assert_eq!(
            story.paragraphs(&mut cache, 0, 1_000_000_013),
            vec!["Hello".to_string(), "World!".to_string()]
        );
        let mut doc = DoclingDocument::new("gap");
        story.walk(&mut cache, 0, 1_000_000_013, false, &mut doc);
        let paras: Vec<&str> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(paras, vec!["Hello", "World!"]);

        // Leading gap: `from = 0` starts before the first piece at cp 1_000_000.
        let leading = [Piece {
            cp_start: 1_000_000,
            cp_end: 1_000_007,
            fc: 6,
            compressed: true,
        }];
        let leading_story = Story {
            pieces: &leading,
            ..story
        };
        assert_eq!(
            leading_story.paragraphs(&mut cache, 0, 1_000_007),
            vec!["World!".to_string()]
        );
        let mut doc = DoclingDocument::new("leading");
        leading_story.walk(&mut cache, 0, 1_000_007, false, &mut doc);
        let paras: Vec<&str> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(paras, vec!["World!"]);
    }
}
