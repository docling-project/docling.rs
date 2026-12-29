//! XLS (Excel 97–2004, BIFF8) backend — issue #127.
//!
//! Native parsing of the legacy binary workbook: `calamine`'s `Xls` reader
//! decodes the CFB container and BIFF records, and the sheet content then goes
//! through the *same* region detection as the XLSX backend ([`find_tables`]),
//! so a workbook produces identical tables whether it arrives as `.xls` or
//! `.xlsx`. docling proper reaches these files by shelling out to LibreOffice
//! (`docling` PR #3804); here the format is a first-class input instead.
//!
//! Scope: cell data (tables), merged regions, sheet order/visibility and page
//! breaks, and the text of text boxes and shapes ([`text_boxes`], #1541,
//! read from the BIFF records themselves). Pictures, charts and comments
//! are not read (calamine does not expose them).

use std::io::Cursor;

use calamine::{Reader, Xls};
use docling_core::{DoclingDocument, Node};

use crate::backend::numfmt::{self, SheetFormats};
use crate::backend::xlsx::{find_tables, location_value, sheet_frame, Merges};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

#[derive(Default)]
pub struct XlsBackend {
    /// Omit empty cells from sparse-sheet table grids (#271, opt-in) — see
    /// [`find_tables`].
    pub skip_empty: bool,
}

impl DeclarativeBackend for XlsBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let cursor = Cursor::new(source.bytes.clone());
        let mut workbook: Xls<_> = Xls::new(cursor).map_err(|e| match e {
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
            };
            let text = sheet_text.next().unwrap_or_default();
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
            for t in find_tables(
                &range,
                &frame,
                self.skip_empty,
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
            let page_w = items.iter().map(|((_, _, r, _), _)| *r).max().unwrap_or(1);
            let page_h = items.iter().map(|((_, _, _, b), _)| *b).max().unwrap_or(1);
            let hidden = !matches!(visible, calamine::SheetVisible::Visible);
            for ((l, t, r, b), mut node) in items {
                if let Node::Table(table) = &mut node {
                    table.location = Some([
                        location_value(l, page_w),
                        location_value(t, page_h),
                        location_value(r, page_w),
                        location_value(b, page_h),
                    ]);
                }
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
        Ok(doc)
    }
}

/// A text box's cell box `(left col, top row, right col excl, bottom row
/// excl)` and its text.
type TextBox = ((usize, usize, usize, usize), String);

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
fn text_boxes(stream: &[u8]) -> Vec<Vec<TextBox>> {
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
            let mut pos = start;
            let mut first = true;
            let mut anchor = (0, 0, 1, 1);
            let mut is_note = false;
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
            out
        })
        .collect()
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
            text_boxes(&globals),
            vec![vec![((3, 1, 7, 8), "Line one".to_string())]]
        );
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
