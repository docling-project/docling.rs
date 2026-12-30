//! XLS (Excel 97–2004, BIFF8) backend — issue #127.
//!
//! Native parsing of the legacy binary workbook: `calamine`'s `Xls` reader
//! decodes the CFB container and BIFF records, and the sheet content then goes
//! through the *same* region detection as the XLSX backend ([`find_tables_with_gap`]),
//! so a workbook produces identical tables whether it arrives as `.xls` or
//! `.xlsx`. docling proper reaches these files by shelling out to LibreOffice
//! (`docling` PR #3804); here the format is a first-class input instead.
//!
//! Scope: cell data (tables), merged regions, sheet order/visibility and page
//! breaks, the text of text boxes and shapes and the cell comments
//! ([`text_boxes`], #1541 / #1554, read from the BIFF records themselves).
//! Pictures and charts are not read (calamine does not expose them).

use std::io::Cursor;

use calamine::{Reader, Xls};
use docling_core::{DoclingDocument, Node};

use crate::backend::numfmt::{self, SheetFormats};
use crate::backend::xlsx::{find_tables_with_gap, location_value, sheet_frame, Merges};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

#[derive(Default)]
pub struct XlsBackend {
    /// Omit empty cells from sparse-sheet table grids (#271, opt-in) — see
    /// [`find_tables_with_gap`].
    pub skip_empty: bool,
    /// docling's `gap_tolerance` (#1640) — see [`find_tables_with_gap`].
    pub gap_tolerance: usize,
}

impl DeclarativeBackend for XlsBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let cursor = Cursor::new(source.bytes.clone());
        let opened = match Xls::new(cursor) {
            // calamine opens the container with the `cfb` crate, which
            // checks the whole directory and stops at its first
            // inconsistency — sibling names out of order, a FAT or DIFAT
            // naming a missing sector, a short last sector (#1587). The
            // Workbook stream itself is often intact: `cfb.rs`, the DOC/PPT
            // readers' tolerant reader, takes it out and it is handed to
            // calamine again alone in a container of its own. A sound file
            // never comes here; when the stream cannot be read either, the
            // first error stands.
            Err(e @ (calamine::XlsError::Cfb(_) | calamine::XlsError::Io(_))) => {
                match rewrapped_workbook(&source.bytes)
                    .and_then(|bytes| Xls::new(Cursor::new(bytes)).ok())
                {
                    Some(workbook) => Ok(workbook),
                    None => Err(e),
                }
            }
            r => r,
        };
        let mut workbook: Xls<_> = opened.map_err(|e| match e {
            // A FILEPASS record (#624): the same error every format gives.
            calamine::XlsError::Password => crate::backend::offcrypto::encrypted("xls"),
            e => ConversionError::with_source("xls", e),
        })?;

        let metas: Vec<(String, calamine::SheetType, calamine::SheetVisible)> = workbook
            .sheets_metadata()
            .iter()
            .map(|s| (s.name.clone(), s.typ, s.visible))
            .collect();

        // Number formats (#634): the Workbook stream's FORMAT/XF records and
        // each sheet's cell `ixfe`s, in BOUNDSHEET order — calamine's.
        let is_1904 = workbook.has_1904_epoch();
        let stream = crate::backend::cfb::CompoundFile::open(&source.bytes)
            .and_then(|cfb| cfb.stream("Workbook").or_else(|| cfb.stream("Book")));
        let (xfs, sheet_cells) = stream
            .as_deref()
            .map(numfmt::biff_formats)
            .unwrap_or_default();
        // The text boxes and shapes of each sheet (#1541), in the same order.
        let mut sheet_text = stream
            .as_deref()
            .map(text_boxes)
            .unwrap_or_default()
            .into_iter();
        let xfs = std::sync::Arc::new(xfs);
        let mut sheet_cells = sheet_cells.into_iter();

        let mut doc = DoclingDocument::new(&source.name);
        // Every sheet's comments (#1554), in workbook order: the order they
        // become `comment_section` groups at the end, which `Node::Commented`
        // indices refer to — the XLSX backend's.
        let mut comments: Vec<(String, String)> = Vec::new();
        let mut prev_item_page = false;
        // The workbook's merge and table fill budgets, in sheet order (#1167).
        let mut merge_budget = super::xlsx::MergeBudget::default();
        let mut fill_budget = super::xlsx::FillBudget::default();
        for (page_ix, (name, typ, visible)) in metas.iter().enumerate() {
            let formats = SheetFormats {
                xfs: xfs.clone(),
                cells: sheet_cells.next().unwrap_or_default(),
                // BIFF has no rich values.
                images: Default::default(),
                links: Default::default(),
            };
            let SheetShapes {
                boxes: text,
                comments: mut sheet_comments,
            } = sheet_text.next().unwrap_or_default();
            if !matches!(typ, calamine::SheetType::WorkSheet) {
                continue;
            }
            let range = match workbook.worksheet_range(name) {
                Ok(range) => range,
                Err(e) => {
                    let notice = super::xlsx::unreadable_sheet(page_ix + 1, name, &e);
                    doc.notices.push(notice);
                    continue;
                }
            };
            let mut merges: Merges = workbook
                .merge_cells_by_sheet_name(name)
                .unwrap_or_default()
                .iter()
                .map(|d| (d.start, d.end))
                .collect();

            // Same shaping as the XLSX backend: absolute cell coordinates, a
            // merge-covered cell counts as content and renders its top-left.
            merge_budget.fit_sheet(&mut merges, &range);
            let frame = sheet_frame(&range, &merges);
            let (or, oc) = frame.origin;

            let mut items: Vec<((usize, usize, usize, usize), Node)> = Vec::new();
            for t in find_tables_with_gap(
                &range,
                &frame,
                self.skip_empty,
                self.gap_tolerance,
                &formats,
                is_1904,
                &mut fill_budget,
            ) {
                if let Some(label) = t.label {
                    items.push((
                        (
                            oc + t.min_c,
                            or + t.min_r.saturating_sub(1),
                            oc + t.max_c + 1,
                            or + t.min_r,
                        ),
                        Node::Paragraph { text: label },
                    ));
                }
                items.push((
                    (
                        oc + t.min_c,
                        or + t.min_r,
                        oc + t.max_c + 1,
                        or + t.max_r + 1,
                    ),
                    Node::Table(t.table),
                ));
            }
            items.extend(
                text.into_iter()
                    .map(|(bbox, text)| (bbox, Node::Paragraph { text })),
            );
            if items.is_empty() {
                continue;
            }
            items.sort_by_key(|((_, t, _, _), _)| *t);
            // Row-major, as docling scans the grid; each comment annotates
            // the item whose cell box covers its cell (docling's
            // `_find_cell_item`).
            sheet_comments.sort_by_key(|c| (c.row, c.col));
            let mut annotations: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
            for c in sheet_comments {
                let slot = comments.len();
                let cell = format!("{}{}", column_name(c.col), c.row + 1);
                let text = if c.author.is_empty() {
                    c.text
                } else {
                    format!("[author: {}]: {}", c.author, c.text)
                };
                comments.push((format!("comment-{name}-{cell}"), text));
                if let Some(ix) = items.iter().position(|((l, t, r, b), _)| {
                    (*l..*r).contains(&c.col) && (*t..*b).contains(&c.row)
                }) {
                    annotations[ix].push(slot);
                }
            }
            let page_w = items.iter().map(|((_, _, r, _), _)| *r).max().unwrap_or(1);
            let page_h = items.iter().map(|((_, _, _, b), _)| *b).max().unwrap_or(1);
            let hidden = !matches!(visible, calamine::SheetVisible::Visible);
            for (ix, ((l, t, r, b), mut node)) in items.into_iter().enumerate() {
                if let Node::Table(table) = &mut node {
                    table.location = Some([
                        location_value(l, page_w),
                        location_value(t, page_h),
                        location_value(r, page_w),
                        location_value(b, page_h),
                    ]);
                }
                let node = if annotations[ix].is_empty() {
                    node
                } else {
                    Node::Commented {
                        comments: std::mem::take(&mut annotations[ix]),
                        inner: Box::new(node),
                    }
                };
                let node = if hidden {
                    Node::Furniture {
                        layer: docling_core::ContentLayer::Invisible,
                        inner: Box::new(node),
                    }
                } else {
                    node
                };
                doc.push(node);
            }
            if prev_item_page {
                doc.push(Node::PageBreak);
            }
            prev_item_page = true;
        }
        for (name, text) in comments {
            doc.push(Node::CommentSection {
                name,
                text,
                // As the XLSX backend's: docling-core's `add_comment` links
                // the note text item itself.
                refs_note_text: true,
                grouped: true,
            });
        }
        Ok(doc)
    }
}

/// A text box's cell box `(left col, top row, right col excl, bottom row
/// excl)` and its text.
type TextBox = ((usize, usize, usize, usize), String);

/// A cell comment (#1554): its cell `(row, col)`, author and text.
#[derive(Debug, PartialEq)]
struct CellComment {
    row: usize,
    col: usize,
    author: String,
    text: String,
}

/// What a sheet's drawing records hold besides its cells.
#[derive(Debug, Default, PartialEq)]
struct SheetShapes {
    boxes: Vec<TextBox>,
    comments: Vec<CellComment>,
}

/// The text boxes and shapes with text of each sheet of a BIFF8 workbook
/// stream (#1541), per `BOUNDSHEET` in file order — calamine's sheet order —
/// each in drawing order. calamine reads cells only, and docling's
/// LibreOffice route keeps no drawing text either; but the text is visible
/// content, kept here as in DOCX, PPTX and XLSX.
///
/// A shape's text is a `TXO` record ([MS-XLS] 2.4.329: the character count
/// at offset 10) whose characters follow in `CONTINUE` records, each
/// starting with its own flag byte (1 = UTF-16, else one byte a character).
/// The `OBJ` before it says what the shape is: a cell comment (`ot` 0x19)
/// has a `TXO` too, and is not a text box. Its place is the last client
/// anchor (`OfficeArtClientAnchorSheet`, record 0xF010: column and row of
/// each corner) in the `MSODRAWING` records before it. Anything malformed
/// ends the sheet's walk with what was read; BIFF5 has no `TXO` of this
/// form and gives nothing.
///
/// A comment's text is its `TXO` too, kept by the `OBJ`'s id (`ftCmo`'s
/// `id` at 6); a `NOTE` record ([MS-XLS] 2.4.179: row, column, flags,
/// `idObj`, then the author as an `XLUnicodeString`) names the cell it is
/// on (#1554). docling reads them through LibreOffice's XLSX.
fn text_boxes(stream: &[u8]) -> Vec<SheetShapes> {
    let u16_at = |o: usize| -> Option<u16> {
        Some(u16::from_le_bytes(
            stream.get(o..o.checked_add(2)?)?.try_into().ok()?,
        ))
    };
    let u32_at = |o: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            stream.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let mut sheet_offsets = Vec::new();
    let mut pos = 0usize;
    while let (Some(id), Some(len)) = (u16_at(pos), u16_at(pos + 2)) {
        match id {
            0x0085 => sheet_offsets.extend(u32_at(pos + 4).map(|o| o as usize)),
            0x000A => break,
            _ => {}
        }
        pos += 4 + len as usize;
    }
    sheet_offsets
        .into_iter()
        .map(|start| {
            let mut out = Vec::new();
            let mut note_text: std::collections::HashMap<u16, String> = Default::default();
            let mut notes = Vec::new();
            let mut pos = start;
            let mut first = true;
            let mut anchor = (0, 0, 1, 1);
            let mut is_note = false;
            let mut obj_id = 0u16;
            while let (Some(id), Some(len)) = (u16_at(pos), u16_at(pos + 2)) {
                let data = pos + 4;
                let len = len as usize;
                let Some(record) = stream.get(data..data + len) else {
                    break;
                };
                pos = data + len;
                match id {
                    // A BOF that is not the substream's own opens an embedded
                    // object's stream (a chart); the sheet ends there.
                    0x0809 if !first => break,
                    0x000A => break,
                    // MSODRAWING: the last client anchor in it.
                    0x00EC => {
                        if let Some(a) = last_client_anchor(record) {
                            anchor = a;
                        }
                    }
                    // OBJ: its first subrecord is the `ftCmo`, `ot` at 4.
                    0x005D => {
                        is_note = record.get(4..6) == Some(&[0x19, 0x00]);
                        obj_id = record
                            .get(6..8)
                            .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                    }
                    // NOTE: the cell of a comment, its object and author.
                    0x001C => {
                        let v = |i: usize| {
                            record
                                .get(i..i + 2)
                                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        };
                        let (Some(row), Some(col), Some(id)) = (v(0), v(2), v(6)) else {
                            continue;
                        };
                        let author = v(8)
                            .and_then(|cch| {
                                let wide = record.get(10)? & 1 == 1;
                                let chars = record.get(11..)?;
                                Some(if wide {
                                    let units: Vec<u16> = chars
                                        .chunks_exact(2)
                                        .take(cch as usize)
                                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                                        .collect();
                                    String::from_utf16_lossy(&units)
                                } else {
                                    chars
                                        .iter()
                                        .take(cch as usize)
                                        .map(|&b| b as char)
                                        .collect()
                                })
                            })
                            .unwrap_or_default();
                        notes.push((row as usize, col as usize, id, author));
                    }
                    // TXO: the text follows in CONTINUE records.
                    0x01B6 => {
                        let Some(count) = record.get(10..12) else {
                            continue;
                        };
                        let mut left = u16::from_le_bytes([count[0], count[1]]) as usize;
                        let mut text = String::new();
                        while left > 0 && u16_at(pos) == Some(0x003C) {
                            let Some(clen) = u16_at(pos + 2) else { break };
                            let Some(chunk) = stream.get(pos + 4..pos + 4 + clen as usize) else {
                                break;
                            };
                            pos += 4 + clen as usize;
                            let Some((&wide, chars)) = chunk.split_first() else {
                                continue;
                            };
                            if wide & 1 == 1 {
                                let units: Vec<u16> = chars
                                    .chunks_exact(2)
                                    .take(left)
                                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                                    .collect();
                                left -= units.len();
                                text.push_str(&String::from_utf16_lossy(&units));
                            } else {
                                let bytes = &chars[..chars.len().min(left)];
                                left -= bytes.len();
                                text.extend(bytes.iter().map(|&b| b as char));
                            }
                        }
                        if is_note {
                            note_text.insert(obj_id, text);
                            continue;
                        }
                        // Excel ends a line with CR or LF; each line a paragraph.
                        for line in text.split(['\r', '\n']) {
                            let line = line.trim();
                            if !line.is_empty() {
                                out.push((anchor, line.to_string()));
                            }
                        }
                    }
                    _ => {}
                }
                first = false;
            }
            let comments = notes
                .into_iter()
                .filter_map(|(row, col, id, author)| {
                    // Excel ends a line of a comment with LF; the lines
                    // stay, as an XLSX comment's.
                    let text = note_text
                        .get(&id)?
                        .replace("\r\n", "\n")
                        .replace('\r', "\n");
                    let text = text.trim();
                    (!text.is_empty()).then(|| CellComment {
                        row,
                        col,
                        author: author.trim().to_string(),
                        text: text.to_string(),
                    })
                })
                .collect();
            SheetShapes {
                boxes: out,
                comments,
            }
        })
        .collect()
}

/// A column's letters (`0` → `A`, `26` → `AA`), for a comment's name.
/// The `Workbook` (or BIFF5 `Book`) stream of a container the `cfb` crate
/// refuses, read by `cfb.rs` and written alone into a new compound file
/// (#1587) — what calamine needs to open the workbook. `None` when the
/// tolerant reader cannot find or read the stream either.
fn rewrapped_workbook(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let stream = crate::backend::cfb::CompoundFile::open(data)
        .and_then(|cfb| cfb.stream("Workbook").or_else(|| cfb.stream("Book")))?;
    let mut comp = cfb::CompoundFile::create(Cursor::new(Vec::new())).ok()?;
    comp.create_stream("/Workbook")
        .ok()?
        .write_all(&stream)
        .ok()?;
    comp.flush().ok()?;
    Some(comp.into_inner().into_inner())
}

fn column_name(mut col: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// The cell box of the last `OfficeArtClientAnchorSheet` (record type
/// 0xF010, 18 bytes: flags, then column, offset, row, offset of the top-left
/// corner and of the bottom-right one) in an `MSODRAWING` record.
fn last_client_anchor(drawing: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let at = drawing
        .windows(6)
        .rposition(|w| w == [0x10, 0xF0, 0x12, 0x00, 0x00, 0x00])?;
    let a = drawing.get(at + 6..at + 6 + 18)?;
    let v = |i: usize| u16::from_le_bytes([a[i], a[i + 1]]) as usize;
    Some((v(2), v(6), v(10) + 1, v(14) + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InputFormat;

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let src = SourceDocument::from_bytes("x.xls", InputFormat::Xls, vec![0u8; 64]);
        assert!(XlsBackend::default().convert(&src).is_err());
    }

    /// RUSTSEC-2026-0436 (#979, calamine < 0.38): the CFB/OLE2 reader panicked
    /// on a directory stream whose length is not a multiple of 128 and grew
    /// the DIFAT without bound along a self-referential chain. Both must be
    /// plain errors now — crafted `.xls` input is a DoS vector otherwise.
    fn cfb_header(num_fat: u32, dir_start: u32, difat_start: u32, num_difat: u32) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        h[24..26].copy_from_slice(&0x003Eu16.to_le_bytes());
        h[26..28].copy_from_slice(&3u16.to_le_bytes());
        h[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
        h[30..32].copy_from_slice(&9u16.to_le_bytes());
        h[32..34].copy_from_slice(&6u16.to_le_bytes());
        h[44..48].copy_from_slice(&num_fat.to_le_bytes());
        h[48..52].copy_from_slice(&dir_start.to_le_bytes());
        h[56..60].copy_from_slice(&4096u32.to_le_bytes());
        h[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
        h[68..72].copy_from_slice(&difat_start.to_le_bytes());
        h[72..76].copy_from_slice(&num_difat.to_le_bytes());
        for i in 0..109 {
            h[76 + i * 4..80 + i * 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        h
    }

    #[test]
    fn crafted_ole2_is_an_error_not_a_panic_or_oom() {
        // Self-referential DIFAT: sector 0 chains to itself.
        let mut selfref = cfb_header(1, 0, 0, u32::MAX);
        let mut sector = vec![0xFFu8; 512];
        sector[508..512].copy_from_slice(&0u32.to_le_bytes());
        selfref.extend(sector);
        // Directory stream (one FAT sector at 0 → dir at 1) cut to 64 bytes:
        // a short final `chunks(128)` entry.
        let mut shortdir = cfb_header(1, 1, 0xFFFF_FFFE, 0);
        shortdir[76..80].copy_from_slice(&0u32.to_le_bytes());
        let mut fat = vec![0xFFu8; 512];
        fat[0..4].copy_from_slice(&0xFFFF_FFFDu32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
        shortdir.extend(fat);
        shortdir.extend(vec![0u8; 64]);
        for bytes in [selfref, shortdir] {
            let src = SourceDocument::from_bytes("x.xls", InputFormat::Xls, bytes);
            let r = std::panic::catch_unwind(|| XlsBackend::default().convert(&src).is_err());
            assert_eq!(r.ok(), Some(true), "crafted OLE2 must be a plain error");
        }
    }

    /// #1587: a container whose directory names are out of order — what
    /// the `cfb` crate refuses and calamine with it — reads like the sound
    /// file: its Workbook stream is taken out by `cfb.rs` and re-wrapped.
    #[test]
    fn misordered_directory_reads_like_the_sound_file() {
        use std::io::Write;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let sound = std::fs::read(root.join("tests/data/xls/sources/xlsx_05_table_with_title.xls"))
            .unwrap();
        let workbook = crate::backend::cfb::CompoundFile::open(&sound)
            .and_then(|c| c.stream("Workbook"))
            .unwrap();
        let mut comp = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        comp.create_stream("/Workbook")
            .unwrap()
            .write_all(&workbook)
            .unwrap();
        comp.create_stream("/Zzzzzzzz")
            .unwrap()
            .write_all(b"other")
            .unwrap();
        comp.flush().unwrap();
        let mut bytes = comp.into_inner().into_inner();
        // Rename the second stream in its directory entry to one that sorts
        // before `Workbook`: the red-black tree now lists them out of order.
        let utf16 = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>()
        };
        let (from, to) = (utf16("Zzzzzzzz"), utf16("Aaaaaaaa"));
        let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
        bytes[at..at + to.len()].copy_from_slice(&to);
        let err = Xls::new(Cursor::new(bytes.clone())).err().unwrap();
        assert!(err.to_string().contains("name ordering"), "{err}");

        let md = |bytes: Vec<u8>| {
            let src = SourceDocument::from_bytes("x.xls", InputFormat::Xls, bytes);
            let doc = XlsBackend::default().convert(&src).unwrap();
            doc.export_to_markdown()
        };
        let expected = md(sound);
        assert!(expected.contains('|'), "{expected}");
        assert_eq!(md(bytes), expected);
        // Bytes no reader can open stay an error.
        let src =
            SourceDocument::from_bytes("x.xls", InputFormat::Xls, b"\xD0\xCF\x11\xE0".repeat(200));
        assert!(XlsBackend::default().convert(&src).is_err());
    }

    /// One BIFF record: type, length, payload.
    fn biff(typ: u16, data: &[u8]) -> Vec<u8> {
        let mut r = typ.to_le_bytes().to_vec();
        r.extend((data.len() as u16).to_le_bytes());
        r.extend_from_slice(data);
        r
    }

    /// #1541: a text box's `TXO` text (its `CONTINUE`, one byte a
    /// character) at the client anchor before it; a cell comment's `TXO`
    /// (`OBJ` type 0x19) is not a text box.
    #[test]
    fn text_boxes_read_from_txo_records_but_not_comments() {
        let mut anchor = vec![0u8, 0, 0x10, 0xF0, 0x12, 0, 0, 0];
        for v in [0u16, 3, 0, 1, 0, 6, 0, 7, 0] {
            anchor.extend(v.to_le_bytes());
        }
        let obj = |ot: u8| {
            let mut d = vec![0x15, 0x00, 0x12, 0x00, ot, 0x00];
            d.resize(26, 0);
            d
        };
        let txo = |count: u16| {
            let mut d = vec![0u8; 18];
            d[10..12].copy_from_slice(&count.to_le_bytes());
            d
        };
        let mut sheet = biff(0x0809, &[0, 6, 0x10, 0]);
        sheet.extend(biff(0x00EC, &anchor));
        sheet.extend(biff(0x005D, &obj(0x02)));
        sheet.extend(biff(0x01B6, &txo(9)));
        sheet.extend(biff(0x003C, b"\0Line one\n"));
        sheet.extend(biff(0x005D, &obj(0x19)));
        sheet.extend(biff(0x01B6, &txo(4)));
        sheet.extend(biff(0x003C, b"\0note"));
        sheet.extend(biff(0x000A, &[]));
        let mut globals = biff(0x0809, &[0, 6, 5, 0]);
        let boundsheet_len = 4 + 10;
        let eof_len = 4;
        let start = globals.len() + boundsheet_len + eof_len;
        let mut bs = (start as u32).to_le_bytes().to_vec();
        bs.extend([0, 0, 1, 0, b'S']);
        bs.push(0);
        globals.extend(biff(0x0085, &bs));
        globals.extend(biff(0x000A, &[]));
        assert_eq!(globals.len(), start);
        globals.extend(sheet);
        assert_eq!(
            text_boxes(&globals)
                .into_iter()
                .map(|s| s.boxes)
                .collect::<Vec<_>>(),
            vec![vec![((3, 1, 7, 8), "Line one".to_string())]]
        );
    }

    /// #1554: a cell comment is its `OBJ` (type 0x19, id) + `TXO` text,
    /// placed by the `NOTE` record naming the same id, with its author.
    #[test]
    fn cell_comments_read_from_note_records() {
        let obj = |ot: u8, id: u16| {
            let mut d = vec![0x15, 0x00, 0x12, 0x00, ot, 0x00];
            d.extend(id.to_le_bytes());
            d.resize(26, 0);
            d
        };
        let txo = |count: u16| {
            let mut d = vec![0u8; 18];
            d[10..12].copy_from_slice(&count.to_le_bytes());
            d
        };
        let note = |row: u16, col: u16, id: u16, author: &str| {
            let mut d = Vec::new();
            for v in [row, col, 0, id, author.len() as u16] {
                d.extend(v.to_le_bytes());
            }
            d.push(0);
            d.extend(author.as_bytes());
            d.push(0);
            d
        };
        let mut sheet = biff(0x0809, &[0, 6, 0x10, 0]);
        sheet.extend(biff(0x005D, &obj(0x19, 7)));
        sheet.extend(biff(0x01B6, &txo(19)));
        sheet.extend(biff(0x003C, b"\0Text of the comment"));
        sheet.extend(biff(0x005D, &obj(0x19, 8)));
        sheet.extend(biff(0x01B6, &txo(5)));
        // UTF-16: two units, then three one-byte characters.
        sheet.extend(biff(0x003C, b"\x01A\0b\0"));
        sheet.extend(biff(0x003C, b"\0\ncd"));
        sheet.extend(biff(0x001C, &note(4, 27, 8, "Ann")));
        sheet.extend(biff(0x001C, &note(0, 0, 7, "")));
        sheet.extend(biff(0x000A, &[]));
        let mut globals = biff(0x0809, &[0, 6, 5, 0]);
        let start = globals.len() + 4 + 10 + 4;
        let mut bs = (start as u32).to_le_bytes().to_vec();
        bs.extend([0, 0, 1, 0, b'S']);
        bs.push(0);
        globals.extend(biff(0x0085, &bs));
        globals.extend(biff(0x000A, &[]));
        globals.extend(sheet);
        let comment = |row, col, author: &str, text: &str| CellComment {
            row,
            col,
            author: author.into(),
            text: text.into(),
        };
        assert_eq!(
            text_boxes(&globals),
            vec![SheetShapes {
                boxes: Vec::new(),
                comments: vec![
                    comment(4, 27, "Ann", "Ab\ncd"),
                    comment(0, 0, "", "Text of the comment"),
                ],
            }]
        );
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(27), "AB");
        assert_eq!(column_name(702), "AAA");
    }

    /// RUSTSEC-2026-0628 (#1271, calamine < 0.39): a well-formed OLE2
    /// container whose `Workbook` stream's BoundSheet8 points its sheet's
    /// substream (`lbPlyPos`) past the stream's end. calamine 0.38 sliced
    /// `&stream[pos..]` unchecked and panicked in `Xls::new`; 0.39 bounds
    /// the offset. A crafted upload must be a plain error, not a crash.
    #[test]
    fn boundsheet_offset_past_stream_is_an_error_not_a_panic() {
        use std::io::Write;
        // BOF: BIFF8, workbook globals.
        let mut bof = vec![0u8; 16];
        bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        // BoundSheet8: lbPlyPos = i32::MAX, visible worksheet, name "S".
        let mut sheet = 0x7FFF_FFFFu32.to_le_bytes().to_vec();
        sheet.extend([0, 0, 1, 0, b'S']);
        let mut stream = biff(0x0809, &bof);
        stream.extend(biff(0x0085, &sheet));
        stream.extend(biff(0x000A, &[]));

        let mut comp = cfb::CompoundFile::create(std::io::Cursor::new(Vec::new())).unwrap();
        comp.create_stream("/Workbook")
            .unwrap()
            .write_all(&stream)
            .unwrap();
        comp.flush().unwrap();
        let bytes = comp.into_inner().into_inner();

        let src = SourceDocument::from_bytes("x.xls", InputFormat::Xls, bytes);
        let r = std::panic::catch_unwind(|| XlsBackend::default().convert(&src).is_err());
        assert_eq!(
            r.ok(),
            Some(true),
            "crafted BoundSheet8 must be a plain error"
        );
    }
}
