//! XLSX (Excel) backend.
//!
//! Ports docling's `MsExcelDocumentBackend`: every worksheet is scanned for
//! contiguous rectangular data regions ("tables") via a flood fill, and each
//! region becomes a [`Node::Table`]. Sheet order is preserved; there are no
//! per-sheet headings (matching current docling output). Cell values are
//! rendered to match openpyxl's `str(value)`.
//!
//! `calamine` does the heavy lifting (ZIP, shared strings, value typing, date
//! detection); this backend contributes the region detection and the
//! openpyxl-compatible value formatting — through the cell's number format
//! since #634 ([`super::numfmt`]: `$12.50`, `10%`, `Feb-25` as Excel shows
//! them, docling PR #4628's rules).

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::Arc;

use calamine::{Data, Range, Reader, Xlsx};

use super::numfmt::{self, SheetFormats};
use super::xlsx_richdata;

/// The most cells a sheet may lay out: `DOCLING_RS_SHEET_MAX_CELLS`, default
/// ten million (~320 MB of cell storage). calamine materializes a sheet as a
/// *dense* grid over its used area (the bounding box of its non-empty
/// cells), so a 4 KB file with one value in `A1` and one in `XFD1048576`
/// asked for 17 billion cells — a 512 GB allocation that aborted the whole
/// process (and with it a docling-serve instance).
///
/// A used area within the cap is laid out so. A larger one is read from its
/// filled cells ([`SparseSheet`], #1591): one stray value far from the data
/// makes the area huge, not the content. The cap then holds what the sheet
/// still costs — its filled cells, and the positions its tables hold
/// ([`FillBudget::within`]) — and a sheet past it is skipped.
fn sheet_max_cells() -> u64 {
    docling_core::env::parse::<u64>("DOCLING_RS_SHEET_MAX_CELLS").unwrap_or(10_000_000)
}

/// `Xlsx::worksheet_range` with the used area checked *before* the dense grid
/// is allocated: the non-empty cells stream through calamine's cell reader
/// (the same reader and value decoding `worksheet_range` uses), and only a
/// bounding box within [`sheet_max_cells`] is laid out by
/// `Range::from_sparse`; a larger one stays the list of its cells (#1591). A
/// sheet with more filled cells than the cap is skipped (`None`), and
/// [`SheetRange::skipped`] says why — the caller's `page_skipped` notice.
///
/// What cannot be read costs itself and nothing else (#1505, it used to cost
/// the sheet without a word): a cell calamine refuses is left out, a sheet
/// whose XML breaks off keeps the cells before the break, and the string
/// returned says so. `clean` gives the workbook again with what calamine
/// refuses without need taken out of this sheet ([`clean_sheet_xml`]) — asked
/// for only once it did.
fn bounded_worksheet_range<RS: std::io::Read + std::io::Seek>(
    wb: &mut Xlsx<RS>,
    name: &str,
    clean: impl FnOnce() -> Option<Xlsx<Cursor<Vec<u8>>>>,
) -> Result<SheetRange, calamine::XlsxError> {
    let mut read = read_cells(wb, name);
    if read.as_ref().map_or(true, |c| c.refused_node) {
        if let Some(again) = clean().and_then(|mut wb| read_cells(&mut wb, name).ok()) {
            read = Ok(again);
        }
    }
    let SheetCells {
        mut cells,
        lost,
        broken,
        ..
    } = read?;
    let mut problems = Vec::new();
    if let Some((n, first)) = lost {
        let s = if n == 1 { "" } else { "s" };
        problems.push(format!("{n} cell{s} could not be read ({first})"));
    }
    problems.extend(broken.map(|e| format!("the sheet breaks off ({e})")));
    let problem = (!problems.is_empty()).then(|| problems.join("; "));
    if cells.is_empty() {
        return Ok(SheetRange {
            range: Some(SheetGrid::Dense(Range::empty())),
            problem,
            skipped: None,
        });
    }
    // Row order, which `from_sparse` wants too; a sheet's XML may list rows
    // out of order.
    cells.sort_by_key(|c| c.get_position());
    let (range, skipped) = match sheet_grid(cells, sheet_max_cells()) {
        Ok(grid) => (Some(grid), None),
        Err(why) => (None, Some(format!("{why}; sheet skipped"))),
    };
    Ok(SheetRange {
        range,
        problem,
        skipped,
    })
}

/// `cells`, in position order and not empty, laid out in a dense grid when
/// their bounding box is within `cap` positions, else kept as a list (#1591);
/// more filled cells than `cap` are refused, with the reason.
fn sheet_grid(cells: Vec<calamine::Cell<Data>>, cap: u64) -> Result<SheetGrid, String> {
    let (mut first, mut last) = ((u32::MAX, u32::MAX), (0u32, 0u32));
    for (r, c) in cells.iter().map(calamine::Cell::get_position) {
        first = (first.0.min(r), first.1.min(c));
        last = (last.0.max(r), last.1.max(c));
    }
    let area = u64::from(last.0 - first.0 + 1) * u64::from(last.1 - first.1 + 1);
    // calamine caps the dense range itself (#1271) — only reachable when
    // `DOCLING_RS_SHEET_MAX_CELLS` is raised past it.
    if area <= cap.min(calamine::MAX_CELLS as u64) {
        return Range::from_sparse(cells)
            .map(SheetGrid::Dense)
            .map_err(|e| e.to_string());
    }
    let sheet = SparseSheet::new(cells, first, last);
    match sheet.cells.len() as u64 {
        n if n > cap => Err(format!(
            "{n} filled cells exceed DOCLING_RS_SHEET_MAX_CELLS ({cap})"
        )),
        _ => Ok(SheetGrid::Sparse(sheet)),
    }
}

/// The cells of a sheet, positions relative to its first used row and column
/// — what the table search reads, whether they are laid out in calamine's
/// dense [`Range`] or kept as a list ([`SparseSheet`]).
pub(crate) trait CellGrid {
    /// Absolute `(row, column)` of the used area's first and last cell.
    fn first(&self) -> Option<(u32, u32)>;
    fn last(&self) -> Option<(u32, u32)>;
    /// `(rows, columns)` of the used area.
    fn size(&self) -> (usize, usize);
    /// The cell at a relative position; `None` outside the used area, and
    /// for an empty cell of a list.
    fn cell(&self, at: (usize, usize)) -> Option<&Data>;
    /// The cells with a value, in row-major order.
    fn filled(&self) -> Box<dyn Iterator<Item = (usize, usize, &Data)> + '_>;
}

impl CellGrid for Range<Data> {
    fn first(&self) -> Option<(u32, u32)> {
        self.start()
    }
    fn last(&self) -> Option<(u32, u32)> {
        self.end()
    }
    fn size(&self) -> (usize, usize) {
        self.get_size()
    }
    fn cell(&self, at: (usize, usize)) -> Option<&Data> {
        self.get(at)
    }
    fn filled(&self) -> Box<dyn Iterator<Item = (usize, usize, &Data)> + '_> {
        Box::new(self.used_cells())
    }
}

/// A sheet as the list of its filled cells (#1591), for a used area too large
/// to lay out: memory follows the content, not the distance between cells.
struct SparseSheet {
    first: (u32, u32),
    last: (u32, u32),
    /// By position, one per position.
    cells: Vec<calamine::Cell<Data>>,
}

impl SparseSheet {
    /// `cells` in position order, which span `first..=last`.
    fn new(mut cells: Vec<calamine::Cell<Data>>, first: (u32, u32), last: (u32, u32)) -> Self {
        // A position written twice holds its last value, as in the dense
        // grid. `dedup_by` keeps the first of a run, so move the value up.
        cells.dedup_by(|later, kept| {
            let same = later.get_position() == kept.get_position();
            if same {
                std::mem::swap(later, kept);
            }
            same
        });
        SparseSheet { first, last, cells }
    }
}

impl CellGrid for SparseSheet {
    fn first(&self) -> Option<(u32, u32)> {
        Some(self.first)
    }
    fn last(&self) -> Option<(u32, u32)> {
        Some(self.last)
    }
    fn size(&self) -> (usize, usize) {
        (
            (self.last.0 - self.first.0) as usize + 1,
            (self.last.1 - self.first.1) as usize + 1,
        )
    }
    fn cell(&self, (r, c): (usize, usize)) -> Option<&Data> {
        let at = (
            self.first.0.checked_add(u32::try_from(r).ok()?)?,
            self.first.1.checked_add(u32::try_from(c).ok()?)?,
        );
        let ix = self
            .cells
            .binary_search_by_key(&at, |c| c.get_position())
            .ok()?;
        Some(self.cells[ix].get_value())
    }
    fn filled(&self) -> Box<dyn Iterator<Item = (usize, usize, &Data)> + '_> {
        Box::new(self.cells.iter().map(|cell| {
            let (r, c) = cell.get_position();
            (
                (r - self.first.0) as usize,
                (c - self.first.1) as usize,
                cell.get_value(),
            )
        }))
    }
}

/// A sheet's cells, laid out or listed.
enum SheetGrid {
    Dense(Range<Data>),
    Sparse(SparseSheet),
}

impl CellGrid for SheetGrid {
    fn first(&self) -> Option<(u32, u32)> {
        match self {
            SheetGrid::Dense(g) => g.first(),
            SheetGrid::Sparse(g) => g.first(),
        }
    }
    fn last(&self) -> Option<(u32, u32)> {
        match self {
            SheetGrid::Dense(g) => g.last(),
            SheetGrid::Sparse(g) => g.last(),
        }
    }
    fn size(&self) -> (usize, usize) {
        match self {
            SheetGrid::Dense(g) => g.size(),
            SheetGrid::Sparse(g) => g.size(),
        }
    }
    fn cell(&self, at: (usize, usize)) -> Option<&Data> {
        match self {
            SheetGrid::Dense(g) => g.cell(at),
            SheetGrid::Sparse(g) => g.cell(at),
        }
    }
    fn filled(&self) -> Box<dyn Iterator<Item = (usize, usize, &Data)> + '_> {
        match self {
            SheetGrid::Dense(g) => g.filled(),
            SheetGrid::Sparse(g) => g.filled(),
        }
    }
}

/// What [`bounded_worksheet_range`] read of a sheet.
struct SheetRange {
    /// The cells; `None` for a sheet skipped as too large.
    range: Option<SheetGrid>,
    /// What could not be read of a sheet that was otherwise converted.
    problem: Option<String>,
    /// Why the sheet was skipped, when it was.
    skipped: Option<String>,
}

/// How many cells of a worksheet part hold a formula without a stored value
/// (#1593): a workbook written by a program and never opened in a
/// spreadsheet application. calamine reads values only, so such a cell is
/// indistinguishable from an empty one; the count becomes a notice, the
/// cell stays empty — calculating it is not docling's (nor openpyxl's) job.
/// A string formula whose result is the empty string (`t="str"`, empty
/// `<v>`) has its value, and is not counted.
fn formulas_without_value(xml: &str) -> usize {
    use quick_xml::events::Event;
    // Most sheets have no formula at all: skip the walk.
    if !xml.contains("f>") && !xml.contains("<f ") && !xml.contains(":f ") {
        return 0;
    }
    let mut reader = XmlReader::from_str(xml);
    // Inside a cell: (string-typed, has a formula, has a non-empty value or
    // an inline string).
    let mut cell: Option<(bool, bool, bool)> = None;
    let mut in_v = false;
    let mut count = 0;
    while let Ok(event) = reader.read_event() {
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let opens = matches!(event, Event::Start(_));
                match e.local_name().as_ref() {
                    b"c" => {
                        let str_typed = e.attributes().flatten().any(|a| {
                            a.key.local_name().as_ref() == b"t" && a.value.as_ref() == b"str"
                        });
                        cell = opens.then_some((str_typed, false, false));
                    }
                    b"f" => {
                        if let Some(c) = &mut cell {
                            c.1 = true;
                        }
                    }
                    b"v" => {
                        in_v = opens;
                        if let Some(c) = &mut cell {
                            // An empty `<v/>` is a value only for a string.
                            c.2 |= c.0;
                        }
                    }
                    b"is" => {
                        if let Some(c) = &mut cell {
                            c.2 = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) if in_v => {
                if let Some(c) = &mut cell {
                    c.2 |= !t.is_empty();
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"v" => in_v = false,
                b"c" => {
                    if let Some((_, true, false)) = cell.take() {
                        count += 1;
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    count
}

/// The addresses a sheet's cells link to (#1592, docling#5849 /
/// docling#5850's `_cell_hyperlink`), by absolute 0-based `(row, col)`.
/// A `<hyperlink>` names a range and openpyxl gives every cell of it the
/// link; a range too large to list (a whole column) is kept as a range and
/// looked up by containment.
#[derive(Clone, Default, Debug)]
pub(crate) struct CellLinks {
    cells: HashMap<(u32, u32), String>,
    ranges: Vec<((u32, u32, u32, u32), String)>,
}

/// A `<hyperlink>` range listed cell by cell up to this many cells.
const LINK_RANGE_CELLS: u64 = 4096;

impl CellLinks {
    /// The address the cell at absolute `(row, col)` links to.
    pub(crate) fn at(&self, row: usize, col: usize) -> Option<&str> {
        let (row, col) = (u32::try_from(row).ok()?, u32::try_from(col).ok()?);
        if let Some(url) = self.cells.get(&(row, col)) {
            return Some(url);
        }
        self.ranges
            .iter()
            .find(|((r0, c0, r1, c1), _)| (*r0..=*r1).contains(&row) && (*c0..=*c1).contains(&col))
            .map(|(_, url)| url.as_str())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.ranges.is_empty()
    }

    /// The first link a cell gets is its link (openpyxl keeps the last
    /// `<hyperlink>` of a cell, but a sheet naming one cell twice is broken
    /// either way; the `<hyperlinks>` element wins over a formula).
    fn add(&mut self, (min_c, min_r, max_c, max_r): xlsx_drawings::RangeBounds, url: String) {
        let (Ok(r0), Ok(c0), Ok(r1), Ok(c1)) = (
            u32::try_from(min_r),
            u32::try_from(min_c),
            u32::try_from(max_r),
            u32::try_from(max_c),
        ) else {
            return;
        };
        let area = (u64::from(r1 - r0) + 1) * (u64::from(c1 - c0) + 1);
        if area > LINK_RANGE_CELLS {
            self.ranges.push(((r0, c0, r1, c1), url));
            return;
        }
        for r in r0..=r1 {
            for c in c0..=c1 {
                self.cells.entry((r, c)).or_insert_with(|| url.clone());
            }
        }
    }
}

/// Whether a worksheet part may hold a link: a `<hyperlink>` element or a
/// `HYPERLINK` formula. Most sheets have neither, and skip the walk and the
/// read of their relationships.
fn may_have_links(xml: &str) -> bool {
    xml.contains("hyperlink") || xml.contains("HYPERLINK") || xml.contains("yperlink(")
}

/// docling#5850's `_cell_hyperlink`: the address of a link — `None` for a
/// place inside the workbook (a `location` alone, or an address starting
/// with `#`); a `location` beside an address is joined to it after a `#`,
/// as the DOCX backend does. An unsafe address (`javascript:`) is none.
fn link_address(target: Option<&str>, location: Option<&str>) -> Option<String> {
    let target = target.map(str::trim).filter(|t| !t.is_empty())?;
    if target.starts_with('#') || !docling_core::hyperlink::is_safe_hyperlink(target) {
        return None;
    }
    Some(match location.filter(|l| !l.is_empty()) {
        Some(location) if !target.contains('#') => format!("{target}#{location}"),
        _ => target.to_string(),
    })
}

/// The address of a `HYPERLINK("address", …)` formula whose first argument
/// is a plain string — one step past docling (#1592): openpyxl does not
/// evaluate formulas, so docling keeps only the `<hyperlink>` links. A
/// computed address (`HYPERLINK("a"&B1)`, a cell reference) is left alone:
/// there is no value to read it from.
fn hyperlink_formula(formula: &str) -> Option<String> {
    let f = formula.trim_start();
    let f = f.strip_prefix('=').unwrap_or(f).trim_start();
    let name = f.get(..9)?;
    if !name.eq_ignore_ascii_case("HYPERLINK") {
        return None;
    }
    let rest = f.get(9..)?.trim_start().strip_prefix('(')?.trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut address = String::new();
    loop {
        match chars.next()? {
            '"' => {
                let after = chars.as_str();
                if let Some(more) = after.strip_prefix('"') {
                    address.push('"');
                    chars = more.chars();
                    continue;
                }
                // The literal must be the whole argument.
                if !matches!(after.trim_start().chars().next(), Some(',' | ')')) {
                    return None;
                }
                break;
            }
            c => address.push(c),
        }
    }
    link_address(Some(&address), None)
}

/// The links of a worksheet part (#1592): its `<hyperlink ref r:id
/// location>` elements, the address from the sheet's relationship of that
/// id (`parse_rels` unescapes it), and its cells' `HYPERLINK` formulas with
/// a literal address ([`hyperlink_formula`]). A shared formula's other
/// cells carry no text and are not read.
pub(crate) fn sheet_hyperlinks(xml: &str, rels: &[super::ooxml::Relationship]) -> CellLinks {
    let mut links = CellLinks::default();
    let mut formulas: Vec<(xlsx_drawings::RangeBounds, String)> = Vec::new();
    let mut reader = XmlReader::from_str(xml);
    let mut cell: Option<String> = None;
    let mut formula: Option<String> = None;
    let attr = |e: &quick_xml::events::BytesStart, name: &[u8]| -> Option<String> {
        e.attributes()
            .flatten()
            .find(|a| a.key.local_name().as_ref() == name)
            .map(|a| {
                let raw = String::from_utf8_lossy(&a.value);
                quick_xml::escape::unescape(&raw)
                    .map(|v| v.into_owned())
                    .unwrap_or_else(|_| raw.into_owned())
            })
    };
    while let Ok(event) = reader.read_event() {
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let opens = matches!(event, Event::Start(_));
                match e.local_name().as_ref() {
                    b"c" => cell = opens.then(|| attr(e, b"r")).flatten(),
                    b"f" if opens && cell.is_some() => formula = Some(String::new()),
                    b"hyperlink" => {
                        let Some(bounds) = attr(e, b"ref")
                            .and_then(|r| xlsx_drawings::parse_range_ref(r.trim()))
                            .filter(|(sheet, _)| sheet.is_none())
                            .map(|(_, b)| b)
                        else {
                            continue;
                        };
                        let target = attr(e, b"id").and_then(|id| {
                            rels.iter().find(|r| r.id == id).map(|r| r.target.clone())
                        });
                        let location = attr(e, b"location");
                        if let Some(url) = link_address(target.as_deref(), location.as_deref()) {
                            links.add(bounds, url);
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                if let Some(f) = &mut formula {
                    f.push_str(&String::from_utf8_lossy(t));
                }
            }
            // An entity in the formula (`&amp;` in an address).
            Event::GeneralRef(r) => {
                if let Some(f) = &mut formula {
                    let name = String::from_utf8_lossy(r);
                    match r.resolve_char_ref() {
                        Ok(Some(c)) => f.push(c),
                        _ => match quick_xml::escape::resolve_xml_entity(&name) {
                            Some(v) => f.push_str(v),
                            None => {
                                f.push('&');
                                f.push_str(&name);
                                f.push(';');
                            }
                        },
                    }
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"f" => {
                    if let (Some(f), Some(at)) = (formula.take(), cell.as_deref()) {
                        if let (Some(url), Some((None, bounds))) =
                            (hyperlink_formula(&f), xlsx_drawings::parse_range_ref(at))
                        {
                            formulas.push((bounds, url));
                        }
                    }
                }
                b"c" => cell = None,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    // `<hyperlinks>` follows `<sheetData>`: the formulas go in after it.
    for (bounds, url) in formulas {
        links.add(bounds, url);
    }
    links
}

/// A sheet's non-empty cells as calamine's reader gives them, and what it
/// could not read.
#[derive(Default)]
struct SheetCells {
    cells: Vec<calamine::Cell<Data>>,
    /// How many cells it refused, and where and why the first time.
    lost: Option<(usize, String)>,
    /// One of them for an element it does not know.
    refused_node: bool,
    /// Why the sheet ended before its end.
    broken: Option<String>,
}

fn read_cells<RS: std::io::Read + std::io::Seek>(
    wb: &mut Xlsx<RS>,
    name: &str,
) -> Result<SheetCells, calamine::XlsxError> {
    use calamine::XlsxError;
    let mut reader = wb.worksheet_cells_reader(name)?;
    let mut out = SheetCells::default();
    let mut last = None;
    loop {
        match reader.next_cell() {
            Ok(Some(cell)) => {
                last = Some(cell.get_position());
                if !matches!(cell.get_value(), calamine::DataRef::Empty) {
                    out.cells.push(calamine::Cell::new(
                        cell.get_position(),
                        Data::from(cell.get_value().clone()),
                    ));
                }
            }
            Ok(None) => return Ok(out),
            // The XML itself: there is nothing to go on with.
            Err(e @ (XlsxError::Xml(_) | XlsxError::XmlEof(_))) => {
                out.broken = Some(e.to_string());
                return Ok(out);
            }
            // One cell's: the reader stands inside it, and goes on from
            // there to the next.
            Err(e) => {
                out.refused_node |= matches!(e, XlsxError::UnexpectedNode(_));
                match &mut out.lost {
                    Some((n, _)) => *n += 1,
                    None => {
                        let at = match last {
                            Some((r, c)) => format!("after {}{}: ", column_name(c), r + 1),
                            None => String::new(),
                        };
                        out.lost = Some((1, format!("{at}{e}")));
                    }
                }
            }
        }
    }
}

/// `A`, `Z`, `AA`, … for a zero-based column.
fn column_name(col: u32) -> String {
    let mut name = String::new();
    let mut n = col + 1;
    while n > 0 {
        n -= 1;
        name.insert(0, (b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    name
}

/// `xml`, a worksheet part, without what calamine refuses though the values
/// do not need it: a cell's children other than its formula and value — the
/// `extLst` ECMA-376 allows there (Part 1, 18.3.1.4) — and the `dimension`,
/// whose malformed `ref` costs it the sheet. `None` when there is neither.
fn clean_sheet_xml(xml: &str) -> Option<String> {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::with_capacity(xml.len());
    let (mut kept, mut in_cell) = (0usize, false);
    loop {
        let start = reader.buffer_position() as usize;
        // A break in the XML ends the walk; the reading stops there too.
        let Ok(event) = reader.read_event() else {
            break;
        };
        let (tag, opens) = match &event {
            Event::Start(e) => (e, true),
            Event::Empty(e) => (e, false),
            Event::End(e) => {
                in_cell &= e.local_name().as_ref() != b"c";
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        let local = tag.local_name();
        let local = local.as_ref();
        let keep = if in_cell {
            matches!(local, b"f" | b"v" | b"is")
        } else {
            in_cell = opens && local == b"c";
            local != b"dimension"
        };
        // Past the element, unless it is one to look into.
        if opens && (in_cell && local != b"c" || !keep) && reader.read_to_end(tag.name()).is_err() {
            break;
        }
        if !keep {
            out.push_str(xml.get(kept..start)?);
            kept = reader.buffer_position() as usize;
        }
    }
    if kept == 0 {
        return None;
    }
    out.push_str(xml.get(kept..)?);
    Some(out)
}

/// The workbook in `bytes` with `sheet_xml` for its sheet part `part`,
/// opened again. The other sheets and the media are left out: this one's
/// cells do not need them.
fn reopen_with_sheet(bytes: &[u8], part: &str, sheet_xml: &str) -> Option<Xlsx<Cursor<Vec<u8>>>> {
    let bytes = with_part(bytes, part, sheet_xml.as_bytes(), |name| {
        !name.contains("/worksheets/") && !name.contains("/media/")
    })?;
    Xlsx::new(Cursor::new(bytes)).ok()
}

/// The package in `bytes` with `data` for its part `part` and the other
/// members `keep` accepts, copied as they are. `None` when the package does
/// not open or has no member `part`.
fn with_part(
    bytes: &[u8],
    part: &str,
    data: &[u8],
    keep: impl Fn(&str) -> bool,
) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut found = false;
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i).ok()?;
        let name = entry.name().ok()?.into_owned();
        if name == part {
            found = true;
            out.start_file(name, stored).ok()?;
            out.write_all(data).ok()?;
        } else if keep(&name) {
            out.raw_copy_file(entry).ok()?;
        }
    }
    let bytes = out.finish().ok()?.into_inner();
    found.then_some(bytes)
}

/// The workbook in `bytes` without its sheets that name no part (#1547),
/// with their names — `None` when every sheet has one.
///
/// ECMA-376 requires the relationship id of a `<sheet>` (XLSX) or a
/// `BrtBundleSh` record (XLSB), but files in the wild leave it empty —
/// Apache POI's `60825.xlsx` and `Simple.xlsb` — and calamine then refuses
/// the whole workbook ("Relationship not found"). openpyxl, docling's
/// reader, drops such a sheet with a warning and reads the others; so does
/// this: the listing is rewritten without the sheets whose id is empty or
/// names no relationship to a member of the package, and calamine opens
/// that. The sheets are gone from the workbook as from docling's, so the
/// pages are numbered without them.
fn without_partless_sheets(bytes: &[u8]) -> Option<(Vec<u8>, Vec<String>)> {
    let mut pkg = Package::open_slice(bytes)?;
    let names: HashSet<String> = pkg.names().map(str::to_string).collect();
    let main = pkg.main_part().or_else(|| {
        ["xl/workbook.xml", "xl/workbook.bin"]
            .into_iter()
            .find(|p| names.contains(*p))
            .map(str::to_string)
    })?;
    let dir = part_dir(&main).to_string();
    let parts: HashSet<String> = pkg
        .rels_for(&main)
        .into_iter()
        .filter(|r| names.contains(&resolve(&dir, &r.target)))
        .map(|r| r.id)
        .collect();
    let has_part = |rid: &str| !rid.is_empty() && parts.contains(rid);
    let (listing, dropped) = if main.ends_with(".bin") {
        xlsb_without_partless_sheets(&pkg.read_bytes(&main)?, has_part)?
    } else {
        let xml = pkg.read(&main)?;
        let dom = roxmltree::Document::parse(&xml).ok()?;
        let mut kept = String::with_capacity(xml.len());
        let mut at = 0;
        let mut dropped = Vec::new();
        for sheet in sheet_elements(&dom) {
            let (name, rid) = sheet_entry(sheet);
            if !has_part(&rid) {
                kept.push_str(xml.get(at..sheet.range().start)?);
                at = sheet.range().end;
                dropped.push(name);
            }
        }
        kept.push_str(xml.get(at..)?);
        (kept.into_bytes(), dropped)
    };
    if dropped.is_empty() {
        return None;
    }
    Some((with_part(bytes, &main, &listing, |_| true)?, dropped))
}

/// `workbook.bin` without the `BrtBundleSh` records whose relationship id
/// `has_part` refuses, and their sheet names; `None` when a record does not
/// parse ([`xlsb_records`]).
fn xlsb_without_partless_sheets(
    bin: &[u8],
    has_part: impl Fn(&str) -> bool,
) -> Option<(Vec<u8>, Vec<String>)> {
    let mut out = Vec::with_capacity(bin.len());
    let mut dropped = Vec::new();
    for (typ, record, data) in xlsb_records(bin)? {
        if typ == BRT_BUNDLE_SH {
            let (name, rid) = xlsb_sheet_entry(data)?;
            if !has_part(&rid) {
                dropped.push(name);
                continue;
            }
        }
        out.extend_from_slice(record);
    }
    Some((out, dropped))
}

/// The record type of a sheet's entry in `workbook.bin` ([MS-XLSB] 2.4.304).
const BRT_BUNDLE_SH: usize = 156;

/// The sheets `workbook.bin` lists, `(name, relationship id)` in order —
/// what [`workbook_sheets`] reads of an XLSX. Empty when it does not parse.
fn xlsb_sheets(bin: &[u8]) -> Vec<(String, String)> {
    xlsb_records(bin)
        .unwrap_or_default()
        .into_iter()
        .filter(|(typ, _, _)| *typ == BRT_BUNDLE_SH)
        .filter_map(|(_, _, data)| xlsb_sheet_entry(data))
        .collect()
}

/// A binary record: its type, the whole record, and its data.
type XlsbRecord<'a> = (usize, &'a [u8], &'a [u8]);

/// The records of a binary part, `(type, whole record, data)`; `None` when
/// one runs past the end. A record is its type and its size, each a
/// variable-length integer of 7 bits a byte, low bits first ([MS-XLSB]
/// 2.1.4), then the data.
fn xlsb_records(bin: &[u8]) -> Option<Vec<XlsbRecord<'_>>> {
    fn varint(bin: &[u8], at: &mut usize, max_bytes: usize) -> Option<usize> {
        let mut value = 0usize;
        for i in 0..max_bytes {
            let b = *bin.get(*at)?;
            *at += 1;
            value |= ((b & 0x7F) as usize) << (7 * i);
            if b & 0x80 == 0 {
                break;
            }
        }
        Some(value)
    }
    let mut records = Vec::new();
    let mut at = 0;
    while at < bin.len() {
        let start = at;
        let typ = varint(bin, &mut at, 2)?;
        let size = varint(bin, &mut at, 4)?;
        let end = at.checked_add(size)?;
        records.push((typ, bin.get(start..end)?, bin.get(at..end)?));
        at = end;
    }
    Some(records)
}

/// A `BrtBundleSh`'s sheet name and relationship id: after `hsState` and
/// `iTabID` (4 bytes each), the id as an `XLNullableWideString` and the
/// name as an `XLWideString` — a 4-byte character count, then UTF-16; a
/// null id counts `0xFFFFFFFF` and reads as empty.
fn xlsb_sheet_entry(data: &[u8]) -> Option<(String, String)> {
    fn wide(data: &[u8], at: &mut usize) -> Option<String> {
        let count = u32::from_le_bytes(data.get(*at..at.checked_add(4)?)?.try_into().ok()?);
        *at += 4;
        if count == u32::MAX {
            return Some(String::new());
        }
        let len = (count as usize).checked_mul(2)?;
        let units: Vec<u16> = data
            .get(*at..at.checked_add(len)?)?
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        *at += len;
        Some(String::from_utf16_lossy(&units))
    }
    let mut at = 8;
    let rid = wide(data, &mut at)?;
    let name = wide(data, &mut at)?;
    Some((name, rid))
}

use docling_core::{DoclingDocument, Node, PictureDescription, Table, TableCell};
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use rayon::prelude::*;

use crate::backend::ooxml::{resolve, Package};
use crate::backend::xlsx_drawings;
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// A sheet's merged regions as absolute `((start_row, start_col), (end_row,
/// end_col))` cell spans.
pub(crate) type Merges = Vec<((u32, u32), (u32, u32))>;

/// One sheet's assembled content: `(bbox in cell units, node)` items in
/// discovery order, plus the sheet's comments as `(row, col, cell ref, line)` —
/// the coordinates locate the item each comment annotates, the cell ref names
/// its `comment_section` group (docling's `comment-{sheet}-{cell}`).
type SheetComment = (usize, usize, String, String);
type SheetItems = (Vec<((usize, usize, usize, usize), Node)>, Vec<SheetComment>);
/// A sheet item with its docling creation rank: `(seq, bbox, node)`.
type RankedItem = (usize, (usize, usize, usize, usize), Node);

/// Load one sheet's merged regions (`<mergeCells>`), absolute coordinates.
fn sheet_merges<R: std::io::Read + std::io::Seek>(wb: &mut Xlsx<R>, name: &str) -> Merges {
    // A sheet without `<mergeCells>` (or one calamine cannot read) has none.
    wb.merge_cells_by_sheet_name(name)
        .unwrap_or_default()
        .iter()
        .map(|d| (d.start, d.end))
        .collect()
}

#[derive(Default)]
pub struct XlsxBackend {
    /// Omit empty cells from sparse-sheet table grids (#271, opt-in) — see
    /// [`find_tables_with_gap`].
    pub skip_empty: bool,
    /// docling's `MsExcelBackendOptions.gap_tolerance` (#1640, default 0):
    /// how many empty rows or columns a table may hold between its cells —
    /// see [`find_tables_with_gap`].
    pub gap_tolerance: usize,
}

impl DeclarativeBackend for XlsxBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        // Binary workbook (`.xlsb`, issue #210): the same ZIP envelope with
        // binary parts instead of OPC XML — detected by the workbook part
        // (extensions lie) and handed to the slim calamine-`Xlsb` path.
        // The package limits first (#1163): calamine opens the parts itself.
        if let Some(mut pkg) = Package::open_slice(&source.bytes) {
            pkg.check_limits(&super::ooxml::PackageLimits::from_env())
                .map_err(|e| ConversionError::with_source("xlsx", e))?;
        }
        if Package::open(&source.bytes)
            .is_some_and(|mut pkg| pkg.read_bytes("xl/workbook.bin").is_some())
        {
            return convert_xlsb(source, self.skip_empty, self.gap_tolerance);
        }
        let mut shared: Arc<[u8]> = Arc::from(source.bytes.as_slice());
        let mut workbook: Xlsx<_> = match Xlsx::new(Cursor::new(shared.clone())) {
            Ok(workbook) => workbook,
            // A sheet that names no part (#1547): left out, the rest read.
            Err(e) => {
                let Some((bytes, dropped)) = without_partless_sheets(&source.bytes) else {
                    return Err(ConversionError::with_source("xlsx", e));
                };
                warn_partless_sheets("xlsx", &dropped);
                shared = Arc::from(bytes);
                Xlsx::new(Cursor::new(shared.clone()))
                    .map_err(|e| ConversionError::with_source("xlsx", e))?
            }
        };
        let mut pkg =
            Package::open(&shared).ok_or_else(|| ConversionError::Parse("xlsx: bad zip".into()))?;
        // calamine finds the workbook through `_rels/.rels` itself; the
        // package reads below (sheet parts, number formats, placed images)
        // follow the same `officeDocument` relationship (#1236).
        pkg.follow_main_part("xl/workbook.xml", &[("/styles", "xl/styles.xml")]);

        // Every sheet is a page, in workbook order — worksheets *and*
        // chartsheets, visible and hidden alike (docling numbers them all; a
        // hidden sheet's items land in the invisible content layer).
        let metas: Vec<(String, calamine::SheetType, calamine::SheetVisible)> = workbook
            .sheets_metadata()
            .iter()
            .map(|s| (s.name.clone(), s.typ, s.visible))
            .collect();
        // Sheet name -> its part path (via workbook.xml r:id -> workbook rels).
        let wb_xml = pkg.read("xl/workbook.xml").unwrap_or_default();
        let wb_rels_raw = pkg.rels_for("xl/workbook.xml");
        let wb_rels: HashMap<String, String> = wb_rels_raw
            .iter()
            .map(|r| (r.id.clone(), resolve("xl", &r.target)))
            .collect();
        let listed: Vec<(String, String)> = workbook_sheets(&wb_xml)
            .into_iter()
            .filter_map(|(name, rid)| Some((name, wb_rels.get(&rid)?.clone())))
            .collect();
        // docling#5602: a worksheet part named by several `<sheet>`s is read
        // once per sheet, so it counts once per sheet.
        let listed_parts: Vec<String> = listed.iter().map(|(_, p)| p.clone()).collect();
        pkg.check_reference_total(&listed_parts, &super::ooxml::PackageLimits::from_env())
            .map_err(|e| ConversionError::with_source("xlsx", e))?;
        let sheet_parts: HashMap<String, String> = listed.into_iter().collect();
        // Number formats (#634): `cellXfs` → code once per workbook, the
        // cells' style indexes per sheet (below, with the ranges).
        let xfs = Arc::new(numfmt::xlsx_xf_formats(
            &pkg.read("xl/styles.xml").unwrap_or_default(),
        ));
        let is_1904 = workbook.has_1904_epoch();
        // Images placed in cells (docling#5015), by `vm` index — read once
        // per workbook; each sheet then maps its `vm` cells onto them.
        let rich_images = xlsx_richdata::rich_value_images(&mut pkg, &wb_rels_raw);
        // A sheet's number formats and placed images, from its part's XML
        // (read once for both).
        let sheet_formats = |pkg: &mut Package, name: &str, range: &SheetGrid| {
            let part = sheet_parts.get(name);
            let xml = part.and_then(|part| pkg.read(part));
            let uncalculated = xml.as_deref().map_or(0, formulas_without_value);
            // The cells' links (#1592): the sheet's relationships are read
            // only when its XML names a link at all.
            let links = match (part, xml.as_deref()) {
                (Some(part), Some(xml)) if may_have_links(xml) => {
                    sheet_hyperlinks(xml, &pkg.rels_for(part))
                }
                _ => CellLinks::default(),
            };
            let cells = xml
                .as_deref()
                .map(numfmt::xlsx_cell_styles)
                .unwrap_or_default();
            // Only an error cell can hold a placed image (its `#VALUE!`
            // fallback), so a sheet without one skips the scan.
            let images = match xml.as_deref() {
                Some(xml)
                    if !rich_images.is_empty()
                        && range.filled().any(|(_, _, d)| matches!(d, Data::Error(_))) =>
                {
                    xlsx_richdata::cells_with_rich_values(xml)
                        .into_iter()
                        .filter_map(|(at, vm)| Some((at, rich_images.get(&vm)?.clone())))
                        .collect()
                }
                _ => HashMap::new(),
            };
            let formats = SheetFormats {
                xfs: xfs.clone(),
                cells,
                images,
                links,
            };
            (formats, uncalculated)
        };

        // Threaded-comment persons (Excel 365).
        let persons = pkg
            .read("xl/persons/person.xml")
            .map(|xml| xlsx_drawings::parse_persons(&xml))
            .unwrap_or_default();

        // Load every worksheet's cell range + merged regions up front, in
        // parallel — one calamine reader per rayon worker over the shared
        // bytes (opening a reader is ~2ms; the per-sheet XML parse is what
        // dominates on many-sheet files). All ranges must be loaded before
        // any sheet's items assemble: chart series resolve by reference into
        // arbitrary sheets.
        type Loaded = (SheetGrid, Merges, SheetFormats);
        let load = |wb: &mut Xlsx<Cursor<Arc<[u8]>>>,
                    pkg: &mut Package,
                    page_no: usize,
                    name: &str|
         -> (Option<Loaded>, Vec<docling_core::Notice>) {
            let read = bounded_worksheet_range(wb, name, || {
                let part = sheet_parts.get(name)?;
                let xml = clean_sheet_xml(&pkg.read(part)?)?;
                reopen_with_sheet(&shared, part, &xml)
            });
            match read {
                Ok(SheetRange {
                    range,
                    problem,
                    skipped,
                }) => {
                    let mut notices = Vec::new();
                    let loaded = range.map(|range| {
                        let (formats, uncalculated) = sheet_formats(pkg, name, &range);
                        if uncalculated > 0 {
                            let (s, have) = if uncalculated == 1 {
                                ("", "has")
                            } else {
                                ("s", "have")
                            };
                            notices.push(docling_core::Notice::page_incomplete(
                                page_no,
                                format!(
                                    "sheet {name:?}: {uncalculated} formula{s} {have} no stored \
                                     value; open and save the file in a spreadsheet \
                                     application to get it"
                                ),
                            ));
                        }
                        let merges = sheet_merges(wb, name);
                        (range, merges, formats)
                    });
                    notices.extend(problem.map(|p| {
                        let message = format!("sheet {name:?}: {p}; the rest was converted");
                        docling_core::Notice::page_incomplete(page_no, message)
                    }));
                    notices.extend(skipped.map(|why| {
                        docling_core::Notice::page_skipped(
                            page_no,
                            format!("sheet {name:?}: {why}"),
                        )
                    }));
                    (loaded, notices)
                }
                Err(e) => (None, vec![unreadable_sheet(page_no, name, &e)]),
            }
        };
        let sheets: Vec<(usize, &String)> = metas
            .iter()
            .enumerate()
            .filter(|(_, (_, typ, _))| matches!(typ, calamine::SheetType::WorkSheet))
            .map(|(ix, (name, _, _))| (ix + 1, name))
            .collect();
        let loaded: Vec<_> = sheets
            .par_iter()
            .map_init(
                || (Xlsx::new(Cursor::new(shared.clone())).ok(), pkg.clone()),
                |(wb, pkg), &(page_no, name)| Some(load(wb.as_mut()?, pkg, page_no, name)),
            )
            .collect();
        let mut ranges: HashMap<String, Loaded> = HashMap::new();
        let mut notices = Vec::new();
        for (&(page_no, name), sheet) in sheets.iter().zip(loaded) {
            // Safety net: a sheet whose worker had no reader (it shouldn't —
            // the same bytes already opened once above) loads from the main
            // one.
            let (sheet, notice) =
                sheet.unwrap_or_else(|| load(&mut workbook, &mut pkg, page_no, name));
            ranges.extend(sheet.map(|s| (name.clone(), s)));
            notices.extend(notice);
        }
        // The merges of the workbook fit docling's load-time budget, in
        // workbook order (#1167).
        let mut merge_budget = MergeBudget::default();
        for (name, _, _) in &metas {
            if let Some((range, merges, _)) = ranges.get_mut(name) {
                merge_budget.fit_sheet(merges, range);
            }
        }
        let resolve_ref = |reference: &str, own_sheet: &str| -> Vec<String> {
            let Some((sheet, (min_c, min_r, max_c, max_r))) =
                xlsx_drawings::parse_range_ref(reference)
            else {
                return Vec::new();
            };
            let sheet: String = sheet.unwrap_or_else(|| own_sheet.to_string());
            let Some((range, _, _)) = ranges.get(&sheet) else {
                return Vec::new();
            };
            let (rs_r, rs_c) = range.first().unwrap_or((0, 0));
            // A range stops at its sheet's last used row and column — a
            // whole-column `$B:$B`, or one declared to row 1,048,576, reads
            // the cells there are (docling#4812); past them every cell is
            // empty, which the chart table trims anyway.
            let (re_r, re_c) = range.last().unwrap_or((0, 0));
            let max_r = max_r.min(re_r as usize);
            let max_c = max_c.min(re_c as usize);
            let mut out = Vec::new();
            for r in min_r..=max_r {
                for c in min_c..=max_c {
                    // No reader of a reference takes more ([`chart_table`]),
                    // and the area it names is not bounded by the cap any
                    // more (#1591).
                    if out.len() == xlsx_drawings::MAX_CHART_TABLE_CELLS {
                        return out;
                    }
                    let rr = (r as u32).wrapping_sub(rs_r) as usize;
                    let cc = (c as u32).wrapping_sub(rs_c) as usize;
                    // A chart's data is the cell's value, not its display:
                    // `str(value)`, a date as ISO 8601 (docling#4812).
                    let v = if r as u32 >= rs_r && c as u32 >= rs_c {
                        range
                            .cell((rr, cc))
                            .map(|d| numfmt::chart_text(d, is_1904))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    out.push(v);
                }
            }
            out
        };

        // Each sheet's tables, found in parallel with one table fill budget
        // for the workbook (#1167). The speculative runs draw from a shared
        // pool, so together they stay within it; a sheet whose run was ever
        // refused, or that took more than what the sheets before it left,
        // is redone in workbook order with the exact remaining budget. A
        // workbook that never reaches the budget redoes nothing, and the
        // result is the sequential walk's either way.
        let pool = std::sync::atomic::AtomicUsize::new(MAX_TABLE_FILL_CELLS);
        let cap = |name: &str| match ranges.get(name) {
            Some((SheetGrid::Sparse(_), _, _)) => sheet_max_cells(),
            // The used area is within the cap.
            _ => u64::MAX,
        };
        let find = |name: &str, budget: &mut FillBudget| {
            let (range, merges, formats) = ranges.get(name)?;
            let frame = sheet_frame(range, merges);
            let tables = find_tables_with_gap(
                range,
                &frame,
                self.skip_empty,
                self.gap_tolerance,
                formats,
                is_1904,
                budget,
            );
            Some((frame.origin, tables))
        };
        let mut found: Vec<Option<SheetTables>> = metas
            .par_iter()
            .map(|(name, typ, _)| {
                if !matches!(typ, calamine::SheetType::WorkSheet) {
                    return None;
                }
                let mut budget = FillBudget::shared(&pool).within(cap(name));
                let (origin, tables) = find(name, &mut budget)?;
                Some((origin, tables, budget.used, budget.refused, budget.over))
            })
            .collect();
        let mut remaining = MAX_TABLE_FILL_CELLS;
        for ((name, _, _), slot) in metas.iter().zip(found.iter_mut()) {
            let Some((_, _, used, refused, _)) = slot else {
                continue;
            };
            if !*refused && *used <= remaining {
                remaining -= *used;
                continue;
            }
            let mut budget = FillBudget::new(remaining).within(cap(name));
            *slot = find(name, &mut budget).map(|(o, t)| (o, t, budget.used, false, budget.over));
            remaining -= budget.used;
        }

        for (page_ix, ((name, _, _), slot)) in metas.iter().zip(&found).enumerate() {
            if matches!(slot, Some((_, _, _, _, true))) {
                notices.push(docling_core::Notice::page_skipped(
                    page_ix + 1,
                    format!(
                        "sheet {name:?}: its tables hold more cells than \
                         DOCLING_RS_SHEET_MAX_CELLS ({}); sheet skipped",
                        sheet_max_cells()
                    ),
                ));
            }
        }

        let mut doc = DoclingDocument::new(&source.name);
        doc.notices = notices;
        // Every sheet's comments, in workbook order — the order they become
        // `comment_section` groups below, which is the order `Node::Commented`
        // indices refer to.
        let mut comments: Vec<(String, String)> = Vec::new();
        // Each sheet's items (tables, drawings, charts, comments) assemble in
        // parallel, one package clone per worker; the ordered collect and the
        // sequential merge below keep node order, page breaks, and the
        // comments tail identical to the sequential walk.
        let per_sheet: Vec<SheetItems> = metas
            .par_iter()
            .zip(found.into_par_iter())
            .enumerate()
            .map(|(page_ix, ((name, typ, _), tables))| {
                sheet_items(SheetCtx {
                    tables: tables.map(|(origin, tables, _, _, _)| (origin, tables)),
                    pkg: pkg.clone(),
                    name,
                    typ: *typ,
                    page_ix,
                    metas: &metas,
                    sheet_parts: &sheet_parts,
                    persons: &persons,
                    resolve_ref: &resolve_ref,
                })
            })
            .collect();

        // The page number of the most recent sheet that produced items — the
        // DocLang page break trails the *following* sheet's content (docling
        // serializes each sheet group before the page-break node that the
        // item iterator placed inside it).
        let mut prev_item_page: Option<usize> = None;
        for (page_ix, ((sheet_name, _, visible), (mut items, sheet_comments))) in
            metas.iter().zip(per_sheet).enumerate()
        {
            let hidden = !matches!(visible, calamine::SheetVisible::Visible);
            // Each comment takes a slot in the document-wide `comment_section`
            // run — row-major within the sheet, sheets in workbook order, which
            // is the order the groups are appended in below.
            let slots: Vec<(usize, usize, usize)> = sheet_comments
                .iter()
                .map(|(row, col, cell, text)| {
                    let slot = comments.len();
                    comments.push((format!("comment-{sheet_name}-{cell}"), text.clone()));
                    (slot, *row, *col)
                })
                .collect();
            // Every sheet is a page of the JSON (`pages`), sized like docling's
            // `_find_page_size`: the largest right/bottom edge of its items, in
            // cell units — 0×0 for a sheet without any.
            let page_no = page_ix + 1;
            if items.is_empty() {
                doc.push(Node::PageInfo {
                    page_no,
                    width: 0.0,
                    height: 0.0,
                });
                // docling still opens a group for a sheet with no items (an
                // empty chartsheet), so the sheet count survives into the JSON.
                doc.push(sheet_group(sheet_name, hidden, Vec::new()));
                continue;
            }
            // docling creates a sheet's items in three passes — the tables
            // (each label right before its table), then the images, then the
            // charts (in drawing order) — which is the order it numbers them
            // (`#/tables/N`, `#/texts/N`, `#/pictures/N`); the group's
            // children are then sorted by top coordinate, stably, so items
            // sharing a top keep that creation order too. Reproduce both: rank
            // by creation, then sort by top and carry the rank along.
            let pass = |n: &Node| match n {
                Node::Picture { .. } => 1,
                Node::Chart { .. } => 2,
                _ => 0,
            };
            items.sort_by_key(|(_, n)| pass(n));
            let mut items: Vec<RankedItem> = items
                .into_iter()
                .enumerate()
                .map(|(seq, (bbox, node))| (seq, bbox, node))
                .collect();
            items.sort_by_key(|(_, (_, t, _, _), _)| *t);
            // docling's `_find_cell_item`: a comment annotates the item whose
            // cell range covers the commented cell (resolved after the sort, so
            // the indices address the emitted order).
            let mut annotations: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
            for (slot, row, col) in slots {
                if let Some(ix) = items
                    .iter()
                    // The item bboxes are half-open on the right/bottom edge
                    // (`max + 1`), like the ranges `find_tables` reports.
                    .position(|(_, (l, t, r, b), _)| {
                        (*l..*r).contains(&col) && (*t..*b).contains(&row)
                    })
                {
                    annotations[ix].push(slot);
                }
            }
            // Location provenance against the sheet's extent.
            let page_w = items
                .iter()
                .map(|(_, (_, _, r, _), _)| *r)
                .max()
                .unwrap_or(1);
            let page_h = items
                .iter()
                .map(|(_, (_, _, _, b), _)| *b)
                .max()
                .unwrap_or(1);
            doc.push(Node::PageInfo {
                page_no,
                width: page_w as f32,
                height: page_h as f32,
            });
            for (_, (l, t, r, b), node) in &mut items {
                let loc = [
                    location_value(*l, page_w),
                    location_value(*t, page_h),
                    location_value(*r, page_w),
                    location_value(*b, page_h),
                ];
                match node {
                    Node::Table(table) => table.location = Some(loc),
                    Node::Chart { location, .. } => *location = Some(loc),
                    Node::Picture { .. } => {}
                    _ => {}
                }
            }
            let mut children = Vec::with_capacity(items.len());
            for (ix, (seq, (l, t, r, b), node)) in items.into_iter().enumerate() {
                // A SmartArt's points (#1541) stay bare: the list walks
                // group consecutive items into one list, which a wrapper
                // would split — their box rides on the DocLang location.
                let mut node = node;
                if let Node::ListItem { location, .. } = &mut node {
                    *location = Some([
                        location_value(l, page_w),
                        location_value(t, page_h),
                        location_value(r, page_w),
                        location_value(b, page_h),
                    ]);
                    children.push(node);
                    continue;
                }
                let node = if let Node::Picture { .. } = &node {
                    Node::Located {
                        location: [
                            location_value(l, page_w),
                            location_value(t, page_h),
                            location_value(r, page_w),
                            location_value(b, page_h),
                        ],
                        inner: Box::new(node),
                    }
                } else {
                    node
                };
                let node = if annotations[ix].is_empty() {
                    node
                } else {
                    Node::Commented {
                        comments: std::mem::take(&mut annotations[ix]),
                        inner: Box::new(node),
                    }
                };
                // docling's provenance for a sheet item is its cell-index box
                // verbatim (top-left origin) with a `(0, 0)` charspan — for the
                // table, the section label above it, a picture, a chart. The
                // DocLang grid above cannot carry those integers exactly, so
                // the JSON reads them from this wrapper.
                children.push(Node::Prov {
                    page_no,
                    bbox: [l as f32, t as f32, r as f32, b as f32],
                    charspan: [0, 0],
                    bottom_left: false,
                    seq: Some(seq),
                    inner: Box::new(node),
                });
            }
            // A hidden sheet's group carries the invisible layer, which the
            // serializers stamp on every item inside it — the same output the
            // old per-item `Node::Furniture` wrapper produced in DocLang, and
            // docling's shape in the JSON.
            doc.push(sheet_group(sheet_name, hidden, children));
            // DocLang page break: trails this sheet's content when an earlier
            // sheet already produced items (see module docs).
            if prev_item_page.is_some() {
                doc.push(Node::PageBreak);
            }
            prev_item_page = Some(page_ix + 1);
        }
        for (name, text) in comments {
            doc.nodes_mut().push(Node::CommentSection {
                name,
                text,
                // The xlsx backend goes through docling-core's `add_comment`,
                // which links the note text item itself (the docx backend
                // overrides that with the group).
                refs_note_text: true,
                grouped: true,
            });
        }
        Ok(doc)
    }
}

/// The warning for the sheets [`without_partless_sheets`] left out —
/// openpyxl's, which docling prints for them.
fn warn_partless_sheets(format: &str, dropped: &[String]) {
    for name in dropped {
        docling_core::warning!(
            "docling: {format}: sheet {name:?} names no part in the workbook; left out"
        );
    }
}

/// The notice for a sheet nothing could be read of (#1505): it is a page of
/// the document, left out.
pub(super) fn unreadable_sheet(
    page_no: usize,
    name: &str,
    error: &dyn std::fmt::Display,
) -> docling_core::Notice {
    docling_core::Notice::page_skipped(page_no, format!("sheet {name:?}: {error}"))
}

/// docling's per-sheet group: `label: "sheet"`, named after the worksheet, on
/// the invisible content layer when the sheet is hidden. DocLang has no group
/// element, so this is transparent there; the JSON gets docling's `sheet` group
/// with the sheet's items as its children.
fn sheet_group(name: &str, hidden: bool, children: Vec<Node>) -> Node {
    Node::Group {
        label: "sheet".to_string(),
        name: Some(name.to_string()),
        layer: hidden.then_some(docling_core::ContentLayer::Invisible),
        children,
    }
}

/// Binary workbook (`.xlsb`, issue #210). calamine's `Xlsb` reader serves
/// sheet metadata and cell ranges through the same `Reader` trait as `Xlsx`,
/// so table discovery, value formatting, provenance, hidden-sheet layering
/// and the page-break convention reuse the xlsx machinery. What the binary
/// format does not expose through calamine — drawings, charts, comments,
/// merged regions — degrades to absent rather than failing the conversion.
fn convert_xlsb(
    source: &SourceDocument,
    skip_empty: bool,
    gap_tolerance: usize,
) -> Result<DoclingDocument, ConversionError> {
    let mut workbook: calamine::Xlsb<_> =
        match calamine::Xlsb::new(Cursor::new(source.bytes.clone())) {
            Ok(workbook) => workbook,
            // A sheet that names no part (#1547), as in an XLSX.
            Err(e) => {
                let Some((bytes, dropped)) = without_partless_sheets(&source.bytes) else {
                    return Err(ConversionError::with_source("xlsb", e));
                };
                warn_partless_sheets("xlsb", &dropped);
                calamine::Xlsb::new(Cursor::new(bytes))
                    .map_err(|e| ConversionError::with_source("xlsb", e))?
            }
        };
    let metas: Vec<(String, calamine::SheetType, calamine::SheetVisible)> = workbook
        .sheets_metadata()
        .iter()
        .map(|s| (s.name.clone(), s.typ, s.visible))
        .collect();

    // Sheet name -> its part, for the drawings (#1541).
    let mut pkg = Package::open(&source.bytes);
    let sheet_parts: HashMap<String, String> = pkg
        .as_mut()
        .map(|pkg| {
            let rels: HashMap<String, String> = pkg
                .rels_for("xl/workbook.bin")
                .into_iter()
                .map(|r| (r.id, resolve("xl", &r.target)))
                .collect();
            let listing = pkg.read_bytes("xl/workbook.bin").unwrap_or_default();
            xlsb_sheets(&listing)
                .into_iter()
                .filter_map(|(name, rid)| Some((name, rels.get(&rid)?.clone())))
                .collect()
        })
        .unwrap_or_default();

    let mut doc = DoclingDocument::new(&source.name);
    let mut prev_sheet_had_items = false;
    // One table fill budget for the workbook, in sheet order (#1167).
    let mut budget = FillBudget::default();
    for (page_ix, (name, typ, visible)) in metas.iter().enumerate() {
        if !matches!(typ, calamine::SheetType::WorkSheet) {
            continue;
        }
        let range = match workbook.worksheet_range(name) {
            Ok(range) => range,
            Err(e) => {
                doc.notices.push(unreadable_sheet(page_ix + 1, name, &e));
                continue;
            }
        };
        // The binary reader exposes no merges, so the frame is the range itself.
        let frame = sheet_frame(&range, &Merges::new());
        let (or, oc) = frame.origin;
        let mut items: Vec<((usize, usize, usize, usize), Node)> = Vec::new();
        // The binary styles part is not read: every cell prints raw (#634).
        for t in find_tables_with_gap(
            &range,
            &frame,
            skip_empty,
            gap_tolerance,
            &SheetFormats::default(),
            false,
            &mut budget,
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
        if let (Some(pkg), Some(part)) = (pkg.as_mut(), sheet_parts.get(name)) {
            items.extend(sheet_drawing_text(pkg, part));
        }
        if items.is_empty() {
            continue;
        }
        items.sort_by_key(|((_, t, _, _), _)| *t);
        let page_w = items.iter().map(|((_, _, r, _), _)| *r).max().unwrap_or(1);
        let page_h = items.iter().map(|((_, _, _, b), _)| *b).max().unwrap_or(1);
        let hidden = !matches!(visible, calamine::SheetVisible::Visible);
        let mut children = Vec::with_capacity(items.len());
        for ((l, t, r, b), mut node) in items {
            if let Node::Table(table) = &mut node {
                table.location = Some([
                    location_value(l, page_w),
                    location_value(t, page_h),
                    location_value(r, page_w),
                    location_value(b, page_h),
                ]);
            }
            children.push(node);
        }
        doc.push(sheet_group(name, hidden, children));
        // Same trailing page-break convention as the xlsx path above.
        if prev_sheet_had_items {
            doc.push(Node::PageBreak);
        }
        prev_sheet_had_items = true;
    }
    Ok(doc)
}

/// Everything one sheet worker needs, bundled to stay under rayon's closure
/// and keep the call site tidy.
struct SheetCtx<'a, F: Fn(&str, &str) -> Vec<String> + Sync> {
    pkg: Package,
    name: &'a String,
    typ: calamine::SheetType,
    page_ix: usize,
    metas: &'a [(String, calamine::SheetType, calamine::SheetVisible)],
    sheet_parts: &'a HashMap<String, String>,
    persons: &'a HashMap<String, String>,
    resolve_ref: &'a F,
    /// The sheet's tables with its frame origin, found before the sheets
    /// assemble so the workbook's fill budget is spent in sheet order.
    tables: Option<((usize, usize), Vec<FoundTable>)>,
}

/// One sheet's frame origin, tables, and what its table search took from
/// the fill budget (`used`, `refused`, `over`).
type SheetTables = ((usize, usize), Vec<FoundTable>, usize, bool, bool);

/// Assemble one sheet's `(bbox, node)` items and its comment lines — the
/// per-sheet half of `convert`, run under rayon; the caller merges results
/// in workbook order.
fn sheet_items<F: Fn(&str, &str) -> Vec<String> + Sync>(ctx: SheetCtx<'_, F>) -> SheetItems {
    let SheetCtx {
        mut pkg,
        name,
        typ,
        page_ix,
        metas,
        sheet_parts,
        persons,
        resolve_ref,
        tables,
    } = ctx;
    let mut comments: Vec<SheetComment> = Vec::new();
    // (bbox in cell units, node) items for this sheet/page.
    let mut items: Vec<((usize, usize, usize, usize), Node)> = Vec::new();

    if matches!(typ, calamine::SheetType::WorkSheet) {
        if let Some(((or, oc), tables)) = tables {
            // docling's bboxes are in *absolute* cell indices; calamine's
            // range is clipped to its first non-empty row/column, and the
            // frame reaches back over any merge that starts before it.
            for mut t in tables {
                set_cell_picture_page(&mut t.table, page_ix + 1);
                if let Some(label) = t.label {
                    // The label row sits directly above the table's region.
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
        }
    }

    // Drawings: anchored images and chart frames.
    if let Some(part) = sheet_parts.get(name) {
        let drawing_targets: Vec<String> = pkg
            .rels_for(part)
            .iter()
            .filter(|r| r.rel_type.ends_with("/drawing"))
            .map(|r| resolve(part_dir(part), &r.target))
            .collect();
        for dpath in drawing_targets {
            let Some(dxml) = pkg.read(&dpath) else {
                continue;
            };
            let dimages = pkg.image_rels(&dpath, part_dir(&dpath));
            let drels: HashMap<String, String> = pkg
                .rels_for(&dpath)
                .iter()
                .map(|r| (r.id.clone(), resolve(part_dir(&dpath), &r.target)))
                .collect();
            for item in xlsx_drawings::parse_drawing(&dxml) {
                match item.kind {
                    xlsx_drawings::DrawingKind::Image(rid) => {
                        items.push((
                            item.bbox,
                            Node::Picture {
                                caption: None,
                                caption_href: None,
                                image: dimages.get(&rid).cloned(),
                                classification: None,
                                description: item.alt.map(PictureDescription::alt_text),
                                caption_parent: Default::default(),
                                caption_location: None,
                            },
                        ));
                    }
                    kind @ (xlsx_drawings::DrawingKind::Text(_)
                    | xlsx_drawings::DrawingKind::Diagram(_)) => {
                        let nodes = drawing_text(&mut pkg, &drels, kind);
                        items.extend(nodes.into_iter().map(|node| (item.bbox, node)));
                    }
                    xlsx_drawings::DrawingKind::Chart(rid) => {
                        let Some(cpath) = drels.get(&rid) else {
                            continue;
                        };
                        let Some(cxml) = pkg.read(cpath) else {
                            continue;
                        };
                        let Some(spec) = xlsx_drawings::parse_chart(&cxml) else {
                            continue;
                        };
                        let table = chart_table(&spec, name, &resolve_ref);
                        let Some(table) = table else { continue };
                        items.push((
                            item.bbox,
                            Node::Chart {
                                // The back-most plot's label: one prediction,
                                // where docling gives one per plot type.
                                kind: spec.kinds[0].to_string(),
                                table,
                                caption: spec.title.clone(),
                                location: None,
                            },
                        ));
                    }
                }
            }
        }

        // Cell comments: legacy part order gives the cells; threaded
        // XML (matched by worksheet index) overrides author/time.
        let legacy: Vec<(String, String, String)> = pkg
            .rels_for(part)
            .iter()
            .filter(|r| r.rel_type.ends_with("/comments"))
            .filter_map(|r| pkg.read(&resolve(part_dir(part), &r.target)))
            .flat_map(|xml| xlsx_drawings::parse_legacy_comments(&xml))
            .collect();
        if !legacy.is_empty() {
            let ws_index = metas
                .iter()
                .filter(|(_, t, _)| matches!(t, calamine::SheetType::WorkSheet))
                .position(|(n, _, _)| n == name)
                .map(|i| i + 1)
                .unwrap_or(page_ix + 1);
            let threaded = pkg
                .read(&format!(
                    "xl/threadedComments/threadedComment{ws_index}.xml"
                ))
                .map(|xml| xlsx_drawings::parse_threaded_comments(&xml, persons))
                .unwrap_or_default();
            // Row-major over commented cells (docling scans the grid). A
            // threaded cell yields one line per message of the thread, in
            // thread order (docling#4353); the legacy comment (which holds
            // the thread flattened into one blob) only stands in when the
            // cell has no threaded messages.
            let mut cells: Vec<(usize, usize, usize, String, String)> = legacy
                .iter()
                .filter_map(|(cell, author, text)| {
                    let (c, r) = cell_ref_pub(cell)?;
                    let lines: Vec<String> = match threaded.get(cell) {
                        Some(thread) if !thread.is_empty() => thread
                            .iter()
                            .map(|(a, t, time)| match time {
                                Some(ts) => format!("[author: {a}, time: {ts}]: {t}"),
                                None => format!("[author: {a}]: {t}"),
                            })
                            .collect(),
                        _ => vec![format!("[author: {author}]: {text}")],
                    };
                    Some((r, c, cell.clone(), lines))
                })
                .flat_map(|(r, c, cell, lines)| {
                    lines
                        .into_iter()
                        .enumerate()
                        .map(move |(k, line)| (r, c, k, cell.clone(), line))
                })
                .collect();
            cells.sort_by_key(|(r, c, k, _, _)| (*r, *c, *k));
            let cells: Vec<SheetComment> = cells
                .into_iter()
                .map(|(r, c, _, cell, line)| (r, c, cell, line))
                .collect();
            comments.extend(cells);
        }
    }

    (items, comments)
}

/// The items of a text box or shape, or of a SmartArt graphic, in a sheet's
/// drawing (#1541): a paragraph each, or a SmartArt's points nested as PPTX
/// reads them (#1411), one bulleted list. `drels` resolves the drawing's
/// relationship ids to parts. Empty for a picture or a chart.
fn drawing_text(
    pkg: &mut Package,
    drels: &HashMap<String, String>,
    kind: xlsx_drawings::DrawingKind,
) -> Vec<Node> {
    match kind {
        xlsx_drawings::DrawingKind::Text(paragraphs) => paragraphs
            .into_iter()
            .map(|text| Node::Paragraph { text })
            .collect(),
        xlsx_drawings::DrawingKind::Diagram(rid) => {
            let Some(data) = drels.get(&rid).and_then(|p| pkg.read(p)) else {
                return Vec::new();
            };
            super::pptx::smart_art_outline(&data)
                .into_iter()
                .enumerate()
                .map(|(ix, (level, text))| Node::ListItem {
                    ordered: false,
                    number: 0,
                    first_in_list: ix == 0,
                    text,
                    level: level.min(u8::MAX as usize) as u8,
                    marker: None,
                    location: None,
                    split: None,
                    anchors: Vec::new(),
                    dclx: None,
                    href: None,
                    layer: None,
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The text items of the drawings of the sheet part `part` (#1541), with
/// their cell boxes — for the binary workbook, whose drawings are the same
/// XML parts as an XLSX's but whose pictures and charts are not read.
fn sheet_drawing_text(pkg: &mut Package, part: &str) -> Vec<((usize, usize, usize, usize), Node)> {
    let drawings: Vec<String> = pkg
        .rels_for(part)
        .iter()
        .filter(|r| r.rel_type.ends_with("/drawing"))
        .map(|r| resolve(part_dir(part), &r.target))
        .collect();
    let mut items = Vec::new();
    for dpath in drawings {
        let Some(dxml) = pkg.read(&dpath) else {
            continue;
        };
        let drels: HashMap<String, String> = pkg
            .rels_for(&dpath)
            .iter()
            .map(|r| (r.id.clone(), resolve(part_dir(&dpath), &r.target)))
            .collect();
        for item in xlsx_drawings::parse_drawing(&dxml) {
            let bbox = item.bbox;
            items.extend(
                drawing_text(pkg, &drels, item.kind)
                    .into_iter()
                    .map(|node| (bbox, node)),
            );
        }
    }
    items
}

/// The directory of an OPC part path (`xl/worksheets/sheet1.xml` → `xl/worksheets`).
fn part_dir(part: &str) -> &str {
    part.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

/// Public wrapper for `xlsx_drawings`' cell-ref parser (`B7` → `(col, row)`).
fn cell_ref_pub(cell: &str) -> Option<(usize, usize)> {
    let (sheet, (c, r, _, _)) = xlsx_drawings::parse_range_ref(cell)?;
    if sheet.is_some() {
        return None;
    }
    Some((c, r))
}

/// docling's `_chart_to_table_data` (docling#4812): the series of every
/// plot as columns, the categories of the first series with a category
/// reference down the first column under its plot's category axis title
/// (or, for cached multi-level categories, one column per level — #1296),
/// laid out by `build_chart_table`. Each reference reads at most its share
/// of the table's cell cap.
fn chart_table(
    spec: &xlsx_drawings::ChartSpec,
    own_sheet: &str,
    resolve_ref: &dyn Fn(&str, &str) -> Vec<String>,
) -> Option<Table> {
    if spec.series.is_empty() {
        return None;
    }
    let column_cells = (xlsx_drawings::MAX_CHART_TABLE_CELLS / (1 + spec.series.len())).max(1);
    let read = |reference: &str, max: usize| {
        let mut cells = resolve_ref(reference, own_sheet);
        cells.truncate(max);
        cells
    };
    // The first series with multi-level cached categories (docling#5683:
    // one column per level, outer first) or a category reference.
    let mut levels: Option<Vec<Vec<String>>> = None;
    let mut categories: Vec<String> = Vec::new();
    let mut corner = String::new();
    for s in &spec.series {
        if let Some(raw) = &s.cat_levels {
            levels = Some(xlsx_drawings::build_category_levels(
                raw.clone(),
                column_cells,
            ));
            corner = s.axis_title.clone();
            break;
        }
        if let Some(r) = s.cat_ref.as_deref() {
            categories = read(r, column_cells);
            corner = s.axis_title.clone();
            break;
        }
    }
    let columns: Vec<(String, Vec<String>)> = spec
        .series
        .iter()
        .map(|s| {
            let values = s
                .val_ref
                .as_deref()
                .map(|r| read(r, column_cells))
                .unwrap_or_default();
            let name = match &s.name_ref {
                Some(r) => read(r, 1).into_iter().next().unwrap_or_default(),
                None => s.name_lit.clone().unwrap_or_default(),
            };
            (name, values)
        })
        .collect();
    if let Some(levels) = levels.filter(|l| !l.is_empty()) {
        return xlsx_drawings::build_chart_grid(
            xlsx_drawings::category_level_columns(levels, &corner),
            columns,
        );
    }
    xlsx_drawings::build_chart_table(categories, columns, corner)
}

/// Parse `<sheet name="…" r:id="…">` entries from `workbook.xml`, in order.
///
/// By namespace, not by spelling (#1549): the element and the `name` are
/// read by their local names, the relationship id as the `id` attribute of
/// whatever prefix the relationships namespace has (`r:` is only Excel's
/// habit), and the name unescaped — `P&amp;L` is the sheet calamine calls
/// `P&L`, and a raw key missed it, which lost the sheet's formats,
/// drawings, charts and comments without a word.
fn workbook_sheets(xml: &str) -> Vec<(String, String)> {
    let Ok(dom) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    sheet_elements(&dom).map(sheet_entry).collect()
}

/// The `<sheet>` elements of a workbook's `<sheets>`, in order.
fn sheet_elements<'a, 'i>(
    dom: &'a roxmltree::Document<'i>,
) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    dom.descendants().filter(|n| {
        n.is_element()
            && n.tag_name().name() == "sheet"
            && n.parent().is_some_and(|p| p.tag_name().name() == "sheets")
    })
}

/// A `<sheet>`'s name and relationship id — the id is the namespaced `id`
/// attribute (`r:id`), not the unprefixed `sheetId`.
fn sheet_entry(n: roxmltree::Node) -> (String, String) {
    let attr = |namespaced: bool, local: &str| {
        n.attributes()
            .find(|a| a.namespace().is_some() == namespaced && a.name() == local)
            .map(|a| a.value().to_string())
            .unwrap_or_default()
    };
    (attr(false, "name"), attr(true, "id"))
}

/// Find every contiguous data region in a sheet (flood fill, strict adjacency —
/// The DocLang location resolution (docling's default `xsize`/`ysize`).
const LOC_RESOLUTION: u32 = 512;

/// Normalize a cell-index coordinate against the sheet extent and quantize it to
/// the DocLang location grid — `clamp(round(512 * coord / page), 0, 511)`,
/// matching docling's `_create_location_tokens_for_bbox` + `_quantize_to_resolution`.
pub(crate) fn location_value(coord: usize, page: usize) -> u16 {
    if page == 0 {
        return 0;
    }
    let v = (LOC_RESOLUTION as f64 * coord as f64 / page as f64).round() as i64;
    v.clamp(0, LOC_RESOLUTION as i64 - 1) as u16
}

/// The cell frame one sheet is scanned in — docling's `_find_true_data_bounds`:
/// the union of the cells carrying a value and *every* merged range, so a merge
/// that starts above or to the left of the first value still fits.
///
/// calamine's `Range` is clipped to the first non-empty row/column, and merges
/// are absolute, so rebasing a merge on the range origin underflowed for a
/// merge that begins before any data (#395: `attempt to subtract with
/// overflow`, an empty `A1:C1` above a table starting at `A3`). The frame
/// origin is the minimum of the two instead, and `shift` records how far it
/// reaches beyond the range so cell lookups can rebase back.
pub(crate) struct SheetFrame {
    /// Rows/columns the frame extends above/left of calamine's range origin.
    pub(crate) shift: (usize, usize),
    /// Frame origin in absolute cell coordinates (docling's bbox space).
    pub(crate) origin: (usize, usize),
    pub(crate) height: usize,
    pub(crate) width: usize,
    /// Frame position → the top-left of the merge covering it.
    pub(crate) merge_of: HashMap<(usize, usize), (usize, usize)>,
}

pub(crate) fn sheet_frame(range: &impl CellGrid, merges: &Merges) -> SheetFrame {
    // docling's `_MergedCellIndex` (docling#5483, #1167): the cells a merge
    // covers outside the values' bounds are kept up to
    // [`MAX_MERGED_CELLS_OUTSIDE_DATA`] per sheet; a merge that does not fit
    // is clipped to the values' bounds. A label merged across all 16,384
    // columns of a row widened its table to 16,384 columns, and `C3:XFD1048576`
    // next to two values aborted on a 4 GB allocation.
    let bounds = value_bounds(range);
    let mut outside_left = MAX_MERGED_CELLS_OUTSIDE_DATA;
    let merges: Merges = merges
        .iter()
        .map(|&m| match bounds {
            Some(b) => {
                let outside = cells_outside(m, b);
                if outside <= outside_left {
                    outside_left -= outside;
                    m
                } else {
                    clip_to_bounds(m, b)
                }
            }
            None => m,
        })
        .collect();
    let merges = &merges;
    let (rs_r, rs_c) = range.first().unwrap_or((0, 0));
    // Reach back to the earliest merge start, never past cell (0, 0).
    let (mut or, mut oc) = (rs_r, rs_c);
    for &((sr, sc), _) in merges {
        or = or.min(sr);
        oc = oc.min(sc);
    }
    let shift = ((rs_r - or) as usize, (rs_c - oc) as usize);
    let mut merge_of: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    for &((sr, sc), (er, ec)) in merges {
        let tl = ((sr - or) as usize, (sc - oc) as usize);
        for r in sr..=er {
            for c in sc..=ec {
                merge_of.insert(((r - or) as usize, (c - oc) as usize), tl);
            }
        }
    }
    let (rh, rw) = range.size();
    let height = (rh + shift.0).max(merge_of.keys().map(|(r, _)| r + 1).max().unwrap_or(0));
    let width = (rw + shift.1).max(merge_of.keys().map(|(_, c)| c + 1).max().unwrap_or(0));
    SheetFrame {
        shift,
        origin: (or as usize, oc as usize),
        height,
        width,
        merge_of,
    }
}

/// The smallest region holding every cell with a value, absolute and
/// inclusive: `(min_row, min_col, max_row, max_col)` — docling's
/// `_value_bounds`. `None` for a sheet without values.
fn value_bounds(range: &impl CellGrid) -> Option<(u32, u32, u32, u32)> {
    let (r0, c0) = range.first()?;
    let mut b: Option<(u32, u32, u32, u32)> = None;
    for (r, c, _) in range.filled() {
        let (r, c) = (r0 + r as u32, c0 + c as u32);
        b = Some(match b {
            None => (r, c, r, c),
            Some((a, bb, cc, d)) => (a.min(r), bb.min(c), cc.max(r), d.max(c)),
        });
    }
    b
}

/// The cells of a merge outside `bounds` (docling's `_cells_outside`).
fn cells_outside(m: ((u32, u32), (u32, u32)), b: (u32, u32, u32, u32)) -> u64 {
    let ((sr, sc), (er, ec)) = m;
    let area = u64::from(er - sr + 1) * u64::from(ec - sc + 1);
    let (r0, r1) = (sr.max(b.0), er.min(b.2));
    let (c0, c1) = (sc.max(b.1), ec.min(b.3));
    let inside = if r0 <= r1 && c0 <= c1 {
        u64::from(r1 - r0 + 1) * u64::from(c1 - c0 + 1)
    } else {
        0
    };
    area - inside
}

/// A merge clipped to end within `bounds`, never before its own start.
fn clip_to_bounds(
    m: ((u32, u32), (u32, u32)),
    b: (u32, u32, u32, u32),
) -> ((u32, u32), (u32, u32)) {
    let ((sr, sc), (er, ec)) = m;
    ((sr, sc), (sr.max(er.min(b.2)), sc.max(ec.min(b.3))))
}

/// docling's `_MAX_MERGED_CELLS_OUTSIDE_DATA`: the cells merges may cover
/// outside a sheet's values before a merge is clipped to them.
const MAX_MERGED_CELLS_OUTSIDE_DATA: u64 = 1_000;

/// docling's `_MAX_MERGED_CELLS`: the cells the merges of one workbook may
/// cover (beyond their top-left cells) — openpyxl creates one object for
/// each, and here each is a frame position.
const MAX_MERGED_CELLS: u64 = 100_000;

/// docling's `_RangeBudget` for merged ranges (docling#5483, #1167): the
/// merges of a workbook, in workbook order, keep their extent while they fit
/// [`MAX_MERGED_CELLS`]; one that does not is clipped to its sheet's values,
/// and to its top-left cell if it still does not fit.
pub(crate) struct MergeBudget {
    remaining: u64,
}

impl Default for MergeBudget {
    fn default() -> Self {
        MergeBudget {
            remaining: MAX_MERGED_CELLS,
        }
    }
}

impl MergeBudget {
    /// Clip one sheet's merges in place, `range` giving its values.
    pub(crate) fn fit_sheet(&mut self, merges: &mut Merges, range: &impl CellGrid) {
        let bounds = value_bounds(range);
        for m in merges.iter_mut() {
            let covered = |m: ((u32, u32), (u32, u32))| {
                let ((sr, sc), (er, ec)) = m;
                u64::from(er - sr + 1) * u64::from(ec - sc + 1) - 1
            };
            let mut c = covered(*m);
            if c <= self.remaining {
                self.remaining -= c;
                continue;
            }
            if let Some(b) = bounds {
                *m = clip_to_bounds(*m, b);
                c = covered(*m);
            }
            if c > self.remaining {
                *m = (m.0, m.0);
                c = 0;
            }
            self.remaining -= c;
        }
    }
}

/// docling's `_TABLE_FILL_RATIO`: a region whose empty positions are at most
/// this many times its content cells is one table, whatever the budget.
const TABLE_FILL_RATIO: usize = 4;

/// docling's `_MAX_TABLE_FILL_CELLS`: the empty positions beyond that ratio
/// the tables of one workbook may hold.
pub(crate) const MAX_TABLE_FILL_CELLS: usize = 100_000;

/// docling's `_TableFillBudget` (docling#5483, #1167): a table holds every
/// position of its region's bounding box, so a sparse region — a staircase
/// of values, a long row beside a narrow table — held one cell per position
/// of a huge box (a 2000-step staircase: 4,002,000 cells for 4,000 values).
/// A region whose empty positions exceed [`TABLE_FILL_RATIO`] × its content
/// takes the excess from this workbook-wide budget; one that does not fit is
/// split into denser rectangles ([`split_region`]).
///
/// `shared` is a pool the sheets assembled in parallel draw from, so their
/// speculative runs stay within the budget together; a run that was ever
/// refused is redone in workbook order with the exact remaining budget
/// (`XlsxBackend::convert`), which keeps the output deterministic.
pub(crate) struct FillBudget<'a> {
    remaining: usize,
    pub(crate) used: usize,
    pub(crate) refused: bool,
    /// The positions the tables may still hold ([`within`](Self::within)),
    /// and whether one did not fit.
    cells: usize,
    over: bool,
    shared: Option<&'a std::sync::atomic::AtomicUsize>,
}

impl Default for FillBudget<'_> {
    fn default() -> Self {
        FillBudget::new(MAX_TABLE_FILL_CELLS)
    }
}

impl<'a> FillBudget<'a> {
    pub(crate) fn new(remaining: usize) -> Self {
        FillBudget {
            remaining,
            used: 0,
            refused: false,
            cells: usize::MAX,
            over: false,
            shared: None,
        }
    }

    /// Hold the tables found under this budget to `cells` positions in all —
    /// for a sheet read as a list of cells (#1591), whose used area is past
    /// the cap that bounds them otherwise. A table past it ends the search
    /// before it is built, with `over` set and no tables.
    fn within(mut self, cells: u64) -> Self {
        self.cells = usize::try_from(cells).unwrap_or(usize::MAX);
        self
    }

    fn lay_out(&mut self, positions: usize) -> bool {
        match self.cells.checked_sub(positions) {
            Some(left) => self.cells = left,
            None => self.over = true,
        }
        !self.over
    }

    /// A speculative run drawing from `pool` as well.
    pub(crate) fn shared(pool: &'a std::sync::atomic::AtomicUsize) -> Self {
        FillBudget {
            shared: Some(pool),
            ..FillBudget::new(MAX_TABLE_FILL_CELLS)
        }
    }

    /// Whether a region of `content` cells and `empty` positions is kept
    /// whole, its excess taken from the budget if so.
    fn fit(&mut self, empty: usize, content: usize) -> bool {
        let extra = empty.saturating_sub(TABLE_FILL_RATIO * content);
        if extra == 0 {
            return true;
        }
        if extra > self.remaining {
            self.refused = true;
            return false;
        }
        if let Some(pool) = self.shared {
            // Take `extra` from the shared pool unless that would underflow.
            // A plain compare-exchange loop: `fetch_update` is deprecated
            // since Rust 1.96 in favour of `try_update`, which the MSRV
            // (1.92) does not have.
            use std::sync::atomic::Ordering;
            let mut current = pool.load(Ordering::SeqCst);
            loop {
                let Some(next) = current.checked_sub(extra) else {
                    self.refused = true;
                    return false;
                };
                match pool.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => break,
                    Err(seen) => current = seen,
                }
            }
        }
        self.remaining -= extra;
        self.used += extra;
        true
    }
}

/// The positions of an inclusive `(min_r, max_r, min_c, max_c)` rectangle.
/// Saturating: a region of a sheet kept as a list (#1591) can span all 2³⁴
/// positions of a sheet, which a 32-bit `usize` (wasm) does not hold.
fn rect_area((min_r, max_r, min_c, max_c): (usize, usize, usize, usize)) -> usize {
    (max_r + 1 - min_r).saturating_mul(max_c + 1 - min_c)
}

/// docling's `_split_table_region`: a region's cells as rectangles with few
/// empty positions. Consecutive rows join one rectangle while its empty
/// positions stay within [`TABLE_FILL_RATIO`] × its cells; a single row that
/// breaks the ratio is cut at its gaps wider than `gap_tolerance`. Inclusive
/// `(min_r, max_r, min_c, max_c)`, in row order.
fn split_region(
    cells: &HashSet<(usize, usize)>,
    gap_tolerance: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let mut by_row: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for &(r, c) in cells {
        by_row.entry(r).or_default().push(c);
    }
    let mut rects = Vec::new();
    let mut band: Option<(usize, usize, usize, usize)> = None;
    let mut first_cols: Vec<usize> = Vec::new();
    let mut count = 0usize;
    let close = |band: Option<(usize, usize, usize, usize)>,
                 count: usize,
                 first_cols: &[usize],
                 rects: &mut Vec<(usize, usize, usize, usize)>| {
        let Some(b) = band else { return };
        if rect_area(b) - count <= TABLE_FILL_RATIO * count {
            rects.push(b);
            return;
        }
        // Only a single row breaks the ratio: its runs of columns.
        let (mut start, mut prev) = (first_cols[0], first_cols[0]);
        for &c in &first_cols[1..] {
            if c - prev > gap_tolerance + 1 {
                rects.push((b.0, b.1, start, prev));
                start = c;
            }
            prev = c;
        }
        rects.push((b.0, b.1, start, prev));
    };
    for (row, mut cols) in by_row {
        cols.sort_unstable();
        if let Some(b) = band {
            let grown = (b.0, row, b.2.min(cols[0]), b.3.max(*cols.last().unwrap()));
            let grown_count = count + cols.len();
            if rect_area(grown) - grown_count <= TABLE_FILL_RATIO * grown_count {
                band = Some(grown);
                count = grown_count;
                continue;
            }
            close(band, count, &first_cols, &mut rects);
        }
        band = Some((row, row, cols[0], *cols.last().unwrap()));
        count = cols.len();
        first_cols = cols;
    }
    close(band, count, &first_cols, &mut rects);
    rects
}

/// A discovered table with its cell-index bounding box (inclusive), used to
/// compute the DocLang `<location>` provenance.
pub(crate) struct FoundTable {
    pub(crate) table: Table,
    /// A "section label" split off the region's first row (docling PR #3727):
    /// a single merged cell spanning several columns directly above a real
    /// header row is a caption, not part of the table — it emits as a
    /// separate paragraph and the table starts at the next row.
    pub(crate) label: Option<String>,
    pub(crate) min_r: usize,
    pub(crate) min_c: usize,
    pub(crate) max_r: usize,
    pub(crate) max_c: usize,
}

/// docling's default `gap_tolerance = 0`, [`find_tables_with_gap`] for
/// another), in row-major discovery order. A cell
/// covered by a merge counts as content even if its own value is empty.
///
/// `skip_empty` (#271, opt-in — docling materialises the full box too): omit
/// empty, non-merge-covered positions from each row instead of padding the
/// region's bounding box. A ragged/diagonal region's box is mostly padding —
/// a sparse sheet inflated ~7× over its content — and every flood-fill row
/// holds at least one content cell, so whole rows never vanish. Rows keep
/// their surviving cells in column order; a table that loses cells this way
/// also drops its span/structure overlay (the grid positions no longer line
/// up), while a dense region is byte-identical to the default path.
#[cfg(test)]
pub(crate) fn find_tables(
    range: &impl CellGrid,
    frame: &SheetFrame,
    skip_empty: bool,
    formats: &SheetFormats,
    is_1904: bool,
    budget: &mut FillBudget,
) -> Vec<FoundTable> {
    find_tables_with_gap(range, frame, skip_empty, 0, formats, is_1904, budget)
}

/// [`find_tables`] with docling's `gap_tolerance` (#1640): the flood fill
/// joins a cell to one up to `gap_tolerance` empty positions away in each
/// of the four directions — the nearest first, never jumping over a cell of
/// the region — so a blank row or column inside a table (between its
/// groups) no longer cuts it in two. `0` is the default, 4-connected cells.
pub(crate) fn find_tables_with_gap(
    range: &impl CellGrid,
    frame: &SheetFrame,
    skip_empty: bool,
    gap_tolerance: usize,
    formats: &SheetFormats,
    is_1904: bool,
    budget: &mut FillBudget,
) -> Vec<FoundTable> {
    let SheetFrame {
        shift,
        origin,
        height,
        width,
        merge_of,
    } = frame;
    let (height, width) = (*height, *width);
    // A frame position rebased onto calamine's clipped range — `None` where the
    // frame reaches above/left of it (rows only a merge extends into).
    let value_at = |r: usize, c: usize| -> Option<&Data> {
        range.cell((r.checked_sub(shift.0)?, c.checked_sub(shift.1)?))
    };
    let has_value =
        |r: usize, c: usize| -> bool { value_at(r, c).is_some_and(|d| !matches!(d, Data::Empty)) };
    let has_content =
        |r: usize, c: usize| -> bool { merge_of.contains_key(&(r, c)) || has_value(r, c) };
    // A grid position renders the value of its merge's top-left cell, if
    // merged — through that cell's number format (#634; absolute coordinates
    // are the frame's origin plus the position).
    // The image placed in a grid position's cell (docling#5015) — only an
    // error cell holds one: its `#VALUE!` is the fallback for readers without
    // rich data, and docling keys the lookup on the error type the same way.
    let image_at = |r: usize, c: usize| -> Option<&Arc<xlsx_richdata::CellImage>> {
        let (sr, sc) = merge_of.get(&(r, c)).copied().unwrap_or((r, c));
        if !matches!(value_at(sr, sc), Some(Data::Error(_))) {
            return None;
        }
        formats
            .images
            .get(&((origin.0 + sr) as u32, (origin.1 + sc) as u32))
    };
    let cell_text = |r: usize, c: usize| -> String {
        if image_at(r, c).is_some() {
            // An image cell's text is empty, as docling's `ExcelCell`; the
            // picture is the cell's content (see `cell_blocks` below).
            return String::new();
        }
        let (sr, sc) = merge_of.get(&(r, c)).copied().unwrap_or((r, c));
        value_at(sr, sc)
            .map(|d| numfmt::displayed_text(d, formats.at(origin.0 + sr, origin.1 + sc), is_1904))
            .unwrap_or_default()
    };

    // The address a grid position's cell links to (#1592) — its merge's
    // top-left cell's, as docling reads the merge's first cell — when the
    // cell shows text (docling links only a cell with text; an image cell
    // is the picture).
    let link_at = |r: usize, c: usize| -> Option<&str> {
        if formats.links.is_empty() || image_at(r, c).is_some() {
            return None;
        }
        let (sr, sc) = merge_of.get(&(r, c)).copied().unwrap_or((r, c));
        formats.links.at(origin.0 + sr, origin.1 + sc)
    };

    let mut visited: HashSet<(usize, usize)> = HashSet::new();
    let mut tables = Vec::new();
    // The frame columns of the cells with a value, by frame row, ascending:
    // the seeds in row-major order, and what a found table marks visited
    // without a walk over every position of its box (docling's
    // `value_cols`, docling#5483).
    let mut value_cols: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for (r, c, _) in range.filled() {
        value_cols.entry(r + shift.0).or_default().push(c + shift.1);
    }
    for cols in value_cols.values_mut() {
        cols.sort_unstable();
    }
    let seeds: Vec<(usize, usize)> = value_cols
        .iter()
        .flat_map(|(&r, cols)| cols.iter().map(move |&c| (r, c)))
        .collect();

    for (r, c) in seeds {
        {
            // docling seeds a table only from a cell that carries a value
            // (`if cell.value is None: continue`); a merge is absorbed by the
            // flood fill below, but an empty one never starts a table of its
            // own (#395).
            if !has_value(r, c) || visited.contains(&(r, c)) {
                continue;
            }
            // Flood fill from this seed over 4-connected content cells.
            let mut stack = vec![(r, c)];
            let mut cells: HashSet<(usize, usize)> = HashSet::new();
            cells.insert((r, c));
            let (mut min_r, mut max_r, mut min_c, mut max_c) = (r, r, c, c);
            // (min_r may advance past a section-label row below.)
            while let Some((cr, cc)) = stack.pop() {
                min_r = min_r.min(cr);
                max_r = max_r.max(cr);
                min_c = min_c.min(cc);
                max_c = max_c.max(cc);
                // docling's `for step in range(1, GAP_TOLERANCE + 2)`: the
                // nearest content cell in each direction, at most
                // `gap_tolerance` empty positions away; a cell already in
                // the region stops the look.
                for (dr, dc) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                    for step in 1..=gap_tolerance.saturating_add(1) {
                        let (Some(nr), Some(nc)) = (
                            cr.checked_add_signed(dr * step as isize),
                            cc.checked_add_signed(dc * step as isize),
                        ) else {
                            break;
                        };
                        if nr >= height || nc >= width || cells.contains(&(nr, nc)) {
                            break;
                        }
                        if has_content(nr, nc) {
                            cells.insert((nr, nc));
                            stack.push((nr, nc));
                            break;
                        }
                    }
                }
            }
            // The region is one table over its bounding box while its empty
            // positions fit the workbook's fill budget; otherwise it is split
            // into denser rectangles (docling#5483, #1167).
            let content = cells.len();
            let empty = rect_area((min_r, max_r, min_c, max_c)) - content;
            let rects = if budget.fit(empty, content) {
                vec![(min_r, max_r, min_c, max_c)]
            } else {
                let rects = split_region(&cells, gap_tolerance);
                eprintln!(
                    "docling: split a table region of {} x {} cells into {} tables: the \
                     tables of the workbook hold more than {MAX_TABLE_FILL_CELLS} empty cells",
                    max_r + 1 - min_r,
                    max_c + 1 - min_c,
                    rects.len()
                );
                rects
            };
            let positions = rects
                .iter()
                .fold(0usize, |sum, &r| sum.saturating_add(rect_area(r)));
            if !budget.lay_out(positions) {
                return Vec::new();
            }
            for (rect_min_r, max_r, min_c, max_c) in rects {
                let mut min_r = rect_min_r;
                // A table holds every cell of its rectangle, disconnected values
                // included: they are visited, or a stray value inside it seeds a
                // second, duplicate fragment table (docling#4302). Only the value
                // cells are marked — the seeds are values — not every position.
                for (&vr, cols) in value_cols.range(min_r..=max_r) {
                    let lo = cols.partition_point(|&c| c < min_c);
                    let hi = cols.partition_point(|&c| c <= max_c);
                    visited.extend(cols[lo..hi].iter().map(|&vc| (vr, vc)));
                }

                // Split a leading "section label" off the region (docling's
                // `_split_leading_section_label`, PR #3727): the region is at
                // least 2×2, its first row holds exactly one non-empty cell that
                // starts at the region's first column and spans >1 columns (but
                // only 1 row), and the second row reads as a real header (≥2
                // non-empty unmerged cells). The label becomes a separate
                // paragraph; the table starts at the next row.
                let mut label: Option<String> = None;
                if max_r > min_r && max_c > min_c {
                    let first_row_cells: Vec<(usize, usize)> = (min_c..=max_c)
                        .map(|c| merge_of.get(&(min_r, c)).copied().unwrap_or((min_r, c)))
                        // An image cell is content (docling: `cell.text.strip()
                        // or cell.image is not None`); the header test below
                        // counts text cells only, as docling's does.
                        .filter(|&(r, c)| {
                            !cell_text(r, c).trim().is_empty() || image_at(r, c).is_some()
                        })
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect();
                    if let [(lr, lc)] = first_row_cells[..] {
                        let span_cols = (min_c..=max_c)
                            .filter(|&c| merge_of.get(&(min_r, c)) == Some(&(lr, lc)))
                            .count();
                        let spans_rows = merge_of.get(&(min_r + 1, lc)) == Some(&(lr, lc));
                        let header_cells = (min_c..=max_c)
                            .filter(|&c| {
                                !merge_of.contains_key(&(min_r + 1, c))
                                    && !cell_text(min_r + 1, c).trim().is_empty()
                            })
                            .count();
                        if (lr, lc) == (min_r, min_c)
                            && span_cols > 1
                            && !spans_rows
                            && header_cells >= 2
                        {
                            label = Some(cell_text(lr, lc));
                            min_r += 1;
                        }
                    }
                }

                // Materialise the region's bounding box; gaps become empty cells —
                // or, with `skip_empty`, only the occupied positions per row.
                let mut omitted = false;
                // An image cell is a `RichTableCell` holding the picture
                // (docling#5015): its blocks are the picture with the cell's own
                // box as exact provenance (the page is the sheet's, set by the
                // caller), and its flat text is what docling's Markdown prints
                // for it — the placeholder, then the alt-text description (the
                // picture's `meta`, which docling-core serializes after the item),
                // the blocks' blank line flattened to two spaces.
                let mut cell_blocks: Vec<Vec<Vec<Node>>> = Vec::new();
                let mut any_rich = false;
                let rows: Vec<Vec<String>> = (min_r..=max_r)
                    .map(|gr| {
                        let mut blocks_row = Vec::new();
                        let row = (min_c..=max_c)
                            .filter(|&gc| {
                                if skip_empty && !has_content(gr, gc) {
                                    omitted = true;
                                    return false;
                                }
                                true
                            })
                            .map(|gc| {
                                let Some(img) = image_at(gr, gc) else {
                                    let text = cell_text(gr, gc);
                                    // A linked cell (#1592, docling#5850) is a
                                    // `RichTableCell` over a text item with the
                                    // link, its box the cell's; its flat text is
                                    // the link's Markdown, what docling prints.
                                    let link = link_at(gr, gc).filter(|_| !text.trim().is_empty());
                                    let Some(url) = link else {
                                        blocks_row.push(Vec::new());
                                        return text;
                                    };
                                    any_rich = true;
                                    let (tr, tc) =
                                        merge_of.get(&(gr, gc)).copied().unwrap_or((gr, gc));
                                    let anchor = (gr, gc) == (tr.max(min_r), tc.max(min_c));
                                    blocks_row.push(if anchor {
                                        let link = Node::LabeledText {
                                            label: "text".into(),
                                            text: text.clone(),
                                            href: Some(url.to_string()),
                                            level: None,
                                        };
                                        vec![cell_block(link, frame, (gr, gc), (max_r, max_c))]
                                    } else {
                                        Vec::new()
                                    });
                                    return docling_core::hyperlink::markdown_link(&text, url);
                                };
                                any_rich = true;
                                let (tr, tc) = merge_of.get(&(gr, gc)).copied().unwrap_or((gr, gc));
                                let anchor = (gr, gc) == (tr.max(min_r), tc.max(min_c));
                                blocks_row.push(if anchor {
                                    vec![cell_picture(img, frame, (gr, gc), (max_r, max_c))]
                                } else {
                                    Vec::new()
                                });
                                match img.alt_text.as_deref() {
                                    Some(alt) => format!("<!-- image -->  {alt}"),
                                    None => "<!-- image -->".to_string(),
                                }
                            })
                            .collect();
                        cell_blocks.push(blocks_row);
                        row
                    })
                    .collect();
                // Merge spans as OTSL continuations (docling's table cells carry
                // row/col spans from the merged regions): a covered cell continues
                // the span horizontally (`<lcel/>`), vertically (`<ucel/>`), or
                // both (`<xcel/>`) relative to the merge's top-left.
                let nrows = max_r - min_r + 1;
                let ncols = max_c - min_c + 1;
                let mut col_cont = vec![vec![false; ncols]; nrows];
                let mut row_cont = vec![vec![false; ncols]; nrows];
                let mut any_span = false;
                for gr in min_r..=max_r {
                    for gc in min_c..=max_c {
                        if let Some(&(tr, tc)) = merge_of.get(&(gr, gc)) {
                            if (gr, gc) == (tr, tc) {
                                continue;
                            }
                            any_span = true;
                            if gc > tc {
                                col_cont[gr - min_r][gc - min_c] = true;
                            }
                            if gr > tr && gc == tc {
                                row_cont[gr - min_r][gc - min_c] = true;
                            }
                            if gr > tr && gc > tc {
                                // A 2-D covered cell is both (`<xcel/>`).
                                row_cont[gr - min_r][gc - min_c] = true;
                            }
                        }
                    }
                }
                let structure = (any_span && !omitted).then(|| {
                    let mut header_row = vec![false; nrows];
                    if let Some(h) = header_row.first_mut() {
                        *h = true;
                    }
                    docling_core::TableStructure {
                        header_row,
                        col_continuation: col_cont,
                        row_continuation: row_cont,
                        row_header: Vec::new(),
                        col_header: Vec::new(),
                    }
                });
                // A compacted table keeps its geometry for the JSON through
                // first-class cells: the surviving positions at their true grid
                // offsets, one cell per merged range with its span — what the
                // default path's overlay yields (#410), minus the empty
                // positions, which is what `skip_empty` promises. The ragged
                // `rows` (Markdown, DocLang) cannot carry offsets, and padding
                // them back at export made the "sparse" JSON *larger* than the
                // dense one (16 cells for an 8-column row that holds three).
                let cells = (skip_empty && omitted).then(|| {
                    let mut out = Vec::new();
                    for gr in min_r..=max_r {
                        for gc in min_c..=max_c {
                            if !has_content(gr, gc) {
                                continue;
                            }
                            let (tr, tc) = merge_of.get(&(gr, gc)).copied().unwrap_or((gr, gc));
                            // A merge is one cell, anchored where it enters the
                            // box (its top-left may sit above a split-off label
                            // row or left of the clipped range).
                            if (gr, gc) != (tr.max(min_r), tc.max(min_c)) {
                                continue;
                            }
                            let covered =
                                |r: usize, c: usize| merge_of.get(&(r, c)) == Some(&(tr, tc));
                            out.push(TableCell {
                                text: cell_text(gr, gc),
                                bbox: None,
                                start_row: gr - min_r,
                                start_col: gc - min_c,
                                row_span: (gr..=max_r)
                                    .take_while(|&r| covered(r, gc))
                                    .count()
                                    .max(1),
                                col_span: (gc..=max_c)
                                    .take_while(|&c| covered(gr, c))
                                    .count()
                                    .max(1),
                                column_header: gr == min_r,
                                row_header: false,
                                row_section: false,
                            });
                        }
                    }
                    out
                });
                tables.push(FoundTable {
                    table: Table {
                        exact_cell_boxes: None,
                        cell_anchors: Vec::new(),
                        footnotes: Vec::new(),
                        footnotes_as_runs: false,
                        rows,
                        location: None,
                        structure,
                        cell_blocks: any_rich.then_some(cell_blocks),
                        cells,
                        caption: None,
                        caption_parent: Default::default(),
                        caption_location: None,
                        document_index: false,
                    },
                    label,
                    min_r,
                    min_c,
                    max_r,
                    max_c,
                });
            }
        }
    }
    tables
}

/// The block content of an image cell (docling's `_add_cell_image`): the
/// picture, its alt text as docling's own `meta.description` (not the opt-in
/// #676 alt text of a drawing — docling#5015 writes this one itself), wrapped in the exact provenance
/// of the cell's box — absolute cell indices, top-left origin, spans
/// included, like every sheet item's. `page_no` is left 0 for the sheet's
/// caller to fill ([`set_cell_picture_page`]). The JSON export turns this
/// shape — a cell whose blocks are one [`Node::Prov`]-wrapped picture — into
/// a picture item under the table that the cell's `ref` points at.
fn cell_picture(
    img: &xlsx_richdata::CellImage,
    frame: &SheetFrame,
    at: (usize, usize),
    max: (usize, usize),
) -> Node {
    let picture = Node::Picture {
        caption: None,
        caption_href: None,
        image: img.image.clone(),
        classification: None,
        description: img.alt_text.clone().map(PictureDescription::docling_meta),
        caption_parent: Default::default(),
        caption_location: None,
    };
    cell_block(picture, frame, at, max)
}

/// A rich cell's one block — its picture ([`cell_picture`]) or its linked
/// text (#1592) — wrapped in the provenance of the cell's box.
fn cell_block(
    inner: Node,
    frame: &SheetFrame,
    (gr, gc): (usize, usize),
    (max_r, max_c): (usize, usize),
) -> Node {
    let (tr, tc) = frame.merge_of.get(&(gr, gc)).copied().unwrap_or((gr, gc));
    let covered = |r: usize, c: usize| frame.merge_of.get(&(r, c)) == Some(&(tr, tc));
    let row_span = (gr..=max_r).take_while(|&r| covered(r, gc)).count().max(1);
    let col_span = (gc..=max_c).take_while(|&c| covered(gr, c)).count().max(1);
    let (or, oc) = frame.origin;
    let (l, t) = ((oc + gc) as f32, (or + gr) as f32);
    Node::Prov {
        page_no: 0,
        bbox: [l, t, l + col_span as f32, t + row_span as f32],
        charspan: [0, 0],
        bottom_left: false,
        seq: None,
        inner: Box::new(inner),
    }
}

/// Stamp the sheet's page on the in-cell pictures [`cell_picture`] built.
fn set_cell_picture_page(table: &mut Table, page: usize) {
    for cell in table.cell_blocks.iter_mut().flatten().flatten().flatten() {
        if let Node::Prov { page_no, .. } = cell {
            *page_no = page;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};

    /// Every sheet's items live inside that sheet's group, so tests that look
    /// for a node by kind flatten the groups away first.
    /// The item nodes, looking through sheet groups and the provenance /
    /// comment wrappers each item sits in.
    fn flatten(nodes: &[Node]) -> Vec<&Node> {
        nodes
            .iter()
            .flat_map(|n| match n {
                Node::Group { children, .. } => flatten(children),
                Node::Prov { inner, .. } | Node::Commented { inner, .. } => {
                    flatten(std::slice::from_ref(inner))
                }
                other => vec![other],
            })
            .collect()
    }

    /// docling#5483 (#1167): a label merged across all 16,384 columns of a
    /// row is clipped to the sheet's values — the 50 × 30 table stays 50 ×
    /// 30 (it was 50 × 16,384) and `Section` spans its 30 columns. docling's
    /// `test_row_merged_across_the_sheet_keeps_the_data_width`.
    #[test]
    fn a_row_merged_across_the_sheet_keeps_the_data_width() {
        let mut range: Range<Data> = Range::new((0, 0), (49, 29));
        for r in 0..50u32 {
            for c in 0..30u32 {
                if r != 9 {
                    range.set_value((r, c), Data::Int(i64::from(r * 30 + c)));
                }
            }
        }
        range.set_value((9, 0), Data::String("Section".into()));
        let frame = sheet_frame(&range, &vec![((9, 0), (9, 16_383))]);
        assert_eq!(frame.width, 30);
        let found = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(found.len(), 1);
        let t = &found[0].table;
        assert_eq!((t.rows.len(), t.rows[0].len()), (50, 30));
        let cont = &t.structure.as_ref().expect("spans").col_continuation[9];
        assert!(
            !cont[0] && cont[1..].iter().all(|&c| c),
            "Section spans 30 columns"
        );
    }

    /// docling's `test_whole_sheet_merged_range_is_clipped_to_data`: a merge
    /// from `C3` to the sheet's last cell beside two values is clipped to
    /// them — two 1 × 1 tables, at once. It aborted on a 4 GB allocation
    /// after 13 s (#1167).
    #[test]
    fn a_whole_sheet_merge_is_clipped_to_the_data() {
        let mut range: Range<Data> = Range::new((0, 0), (1, 1));
        range.set_value((0, 0), Data::String("a".into()));
        range.set_value((1, 1), Data::String("b".into()));
        let start = std::time::Instant::now();
        let mut merges: Merges = vec![((2, 2), (1_048_575, 16_383))];
        MergeBudget::default().fit_sheet(&mut merges, &range);
        let frame = sheet_frame(&range, &merges);
        let found = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        let rows: Vec<_> = found.iter().map(|t| t.table.rows.clone()).collect();
        assert_eq!(rows, [vec![vec!["a"]], vec![vec!["b"]]]);
        assert!(start.elapsed().as_secs_f64() < 2.0, "{:?}", start.elapsed());
    }

    /// A staircase of values (`(r, r)` and `(r, r + 1)`) is one region whose
    /// bounding box is nearly all empty: one 2000 × 2001 table held 4,002,000
    /// cells for 4,000 values. Past the fill budget the region is split into
    /// denser tables (docling's `_split_table_region`, #1167): every value is
    /// kept, and the tables stay under 100,000 cells together.
    #[test]
    fn a_staircase_is_split_within_the_fill_budget() {
        let n = 2000u32;
        let mut range: Range<Data> = Range::new((0, 0), (n - 1, n));
        for r in 0..n {
            range.set_value((r, r), Data::Int(i64::from(2 * r)));
            range.set_value((r, r + 1), Data::Int(i64::from(2 * r + 1)));
        }
        let frame = sheet_frame(&range, &Merges::new());
        let found = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert!(found.len() > 1);
        let cells: usize = found
            .iter()
            .map(|t| t.table.rows.iter().map(Vec::len).sum::<usize>())
            .sum();
        assert!(cells < 100_000, "{cells} cells");
        let mut values: Vec<i64> = found
            .iter()
            .flat_map(|t| t.table.rows.iter().flatten())
            .filter_map(|v| v.parse().ok())
            .collect();
        values.sort_unstable();
        assert_eq!(values, (0..i64::from(2 * n)).collect::<Vec<_>>());
    }

    /// #395: calamine clips a sheet's range to its first non-empty row/column,
    /// so a merge that begins before any data used to underflow the subtraction
    /// that rebased it (`attempt to subtract with overflow`). The frame reaches
    /// back to the earliest merge instead — docling's `_find_true_data_bounds`.
    #[test]
    fn a_merge_before_the_data_does_not_underflow_the_frame() {
        // Data at C3:D4, an empty merge at A1:B2 — above *and* left of it.
        let mut range: Range<Data> = Range::new((2, 2), (3, 3));
        range.set_value((2, 2), Data::String("Name".into()));
        range.set_value((2, 3), Data::String("Qty".into()));
        range.set_value((3, 2), Data::String("Bolt".into()));
        range.set_value((3, 3), Data::Int(4));
        let frame = sheet_frame(&range, &vec![((0, 0), (1, 1))]);
        assert_eq!(frame.origin, (0, 0), "the frame starts at the merge");
        assert_eq!(frame.shift, (2, 2), "two rows/columns before the range");
        assert_eq!((frame.height, frame.width), (4, 4));
        assert_eq!(frame.merge_of.get(&(0, 0)), Some(&(0, 0)));
        assert_eq!(frame.merge_of.get(&(1, 1)), Some(&(0, 0)));

        // An *empty* merge is not a table of its own: docling seeds a table
        // only from a cell that carries a value, so only the data is found —
        // and it keeps its absolute position in the frame.
        let found = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(found.len(), 1, "the empty merge seeds nothing");
        assert_eq!(
            found[0].table.rows,
            vec![vec!["Name", "Qty"], vec!["Bolt", "4"]]
        );
        assert_eq!(
            (
                found[0].min_r,
                found[0].min_c,
                found[0].max_r,
                found[0].max_c
            ),
            (2, 2, 3, 3)
        );
    }

    /// The reporter's own geometry (#395): an empty `B1:N1` above *and to the
    /// right of* the only value, in `A2`. The row axis underflowed; the column
    /// axis had to grow instead.
    #[test]
    fn a_merge_above_and_right_of_the_data_keeps_both_axes() {
        let mut range: Range<Data> = Range::new((1, 0), (1, 0));
        range.set_value((1, 0), Data::String("data".into()));
        let frame = sheet_frame(&range, &vec![((0, 1), (0, 13))]);
        assert_eq!(
            frame.origin,
            (0, 0),
            "up to the merge's row, out to column A"
        );
        assert_eq!(frame.shift, (1, 0), "one row before the range, no columns");
        assert_eq!(
            (frame.height, frame.width),
            (2, 14),
            "the merge's row above, and out to column N"
        );
        // Only the valued cell is a table; the empty merge beside it is not.
        let found = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].table.rows, vec![vec!["data"]]);
        assert_eq!((found[0].min_r, found[0].min_c), (1, 0));
    }

    /// Without merges the frame is calamine's range, unshifted — the ordinary
    /// case, and the one the binary (xlsb) reader always takes.
    #[test]
    fn a_sheet_without_merges_keeps_the_range_frame() {
        let mut range: Range<Data> = Range::new((1, 1), (2, 2));
        range.set_value((1, 1), Data::String("a".into()));
        let frame = sheet_frame(&range, &Merges::new());
        assert_eq!(frame.origin, (1, 1));
        assert_eq!(frame.shift, (0, 0));
        assert_eq!((frame.height, frame.width), (2, 2));
        assert!(frame.merge_of.is_empty());
    }

    /// #271: `skip_empty` omits empty positions from each row of a ragged
    /// region instead of padding its bounding box; a dense region (or the
    /// default mode) is untouched, and a table that lost cells drops its
    /// span/structure overlay.
    #[test]
    fn skip_empty_compacts_ragged_regions() {
        // A 3×3 "staircase": (0,0)-(0,1), (1,1), (2,1)-(2,2) — connected via
        // column 1, bounding box 3×3 with 4 empty positions.
        let mut range: Range<Data> = Range::new((0, 0), (2, 2));
        range.set_value((0, 0), Data::String("a".into()));
        range.set_value((0, 1), Data::String("b".into()));
        range.set_value((1, 1), Data::String("c".into()));
        range.set_value((2, 1), Data::String("d".into()));
        range.set_value((2, 2), Data::String("e".into()));
        let frame = |merge_of: HashMap<(usize, usize), (usize, usize)>,
                     height: usize,
                     width: usize| SheetFrame {
            shift: (0, 0),
            origin: (0, 0),
            height,
            width,
            merge_of,
        };

        let padded = find_tables(
            &range,
            &frame(HashMap::new(), 3, 3),
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(
            padded[0].table.rows,
            vec![vec!["a", "b", ""], vec!["", "c", ""], vec!["", "d", "e"]],
            "default: the full bounding box materialises"
        );

        let compact = find_tables(
            &range,
            &frame(HashMap::new(), 3, 3),
            true,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(
            compact[0].table.rows,
            vec![vec!["a", "b"], vec!["c"], vec!["d", "e"]],
            "skip_empty: rows keep only their occupied cells"
        );
        // …and the JSON keeps their true offsets through first-class cells.
        let placed: Vec<(&str, usize, usize, bool)> = compact[0]
            .table
            .cells
            .as_deref()
            .expect("a compacted table carries first-class cells")
            .iter()
            .map(|c| (c.text.as_str(), c.start_row, c.start_col, c.column_header))
            .collect();
        assert_eq!(
            placed,
            vec![
                ("a", 0, 0, true),
                ("b", 0, 1, true),
                ("c", 1, 1, false),
                ("d", 2, 1, false),
                ("e", 2, 2, false),
            ]
        );
        assert!(
            padded[0].table.cells.is_none(),
            "the default path keeps the overlay representation"
        );
        // Provenance keeps the true region box either way.
        assert_eq!(
            (
                compact[0].min_r,
                compact[0].min_c,
                compact[0].max_r,
                compact[0].max_c
            ),
            (0, 0, 2, 2)
        );

        // A merge-covered position counts as content (span continuation text
        // repeats), and a dense region keeps its structure overlay untouched.
        // (Vertical merge in column 0 — a full-width merge above a header row
        // would trip the #3727 section-label split instead.)
        let mut merged: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
        merged.insert((0, 0), (0, 0));
        merged.insert((1, 0), (0, 0));
        let mut range2: Range<Data> = Range::new((0, 0), (1, 1));
        range2.set_value((0, 0), Data::String("tall".into()));
        range2.set_value((0, 1), Data::String("a".into()));
        range2.set_value((1, 1), Data::String("b".into()));
        let dense = find_tables(
            &range2,
            &frame(merged, 2, 2),
            true,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(
            dense[0].table.rows,
            vec![vec!["tall", "a"], vec!["tall", "b"]],
            "nothing to omit: identical to the default grid"
        );
        assert!(
            dense[0].table.structure.is_some(),
            "dense region keeps its span overlay under skip_empty"
        );
        assert!(dense[0].table.cells.is_none());

        // A ragged region with a merge: the compacted rows repeat the span
        // text, the first-class cells carry the range once with its span —
        // a 3-wide merge on row 1 under a header row holding two of the
        // three columns.
        let mut merged: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
        for c in 0..3 {
            merged.insert((1, c), (1, 0));
        }
        let mut range3: Range<Data> = Range::new((0, 0), (1, 2));
        range3.set_value((0, 0), Data::String("h0".into()));
        range3.set_value((0, 2), Data::String("h2".into()));
        range3.set_value((1, 0), Data::String("wide".into()));
        let ragged = find_tables(
            &range3,
            &frame(merged, 2, 3),
            true,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(
            ragged[0].table.rows,
            vec![vec!["h0", "h2"], vec!["wide", "wide", "wide"]]
        );
        assert!(ragged[0].table.structure.is_none());
        let cells = ragged[0].table.cells.as_deref().unwrap();
        let shaped: Vec<(&str, usize, usize, usize, usize)> = cells
            .iter()
            .map(|c| {
                (
                    c.text.as_str(),
                    c.start_row,
                    c.start_col,
                    c.row_span,
                    c.col_span,
                )
            })
            .collect();
        assert_eq!(
            shaped,
            vec![("h0", 0, 0, 1, 1), ("h2", 0, 2, 1, 1), ("wide", 1, 0, 1, 3)]
        );
    }

    /// A minimal workbook with one sheet whose cells sit at `A1` and at `far`.
    fn tiny_xlsx(far: &str) -> Vec<u8> {
        tiny_xlsx_with(&format!(
            r#"<c r="{far}" t="inlineStr"><is><t>b</t></is></c>"#
        ))
    }

    /// [`tiny_xlsx`] with `cell`, an `<c>` element, in its second row.
    fn tiny_xlsx_with(cell: &str) -> Vec<u8> {
        use std::io::Write;
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let parts: [(&str, String); 5] = [
            ("[Content_Types].xml", r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#.into()),
            ("_rels/.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#.into()),
            ("xl/workbook.xml", r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet" sheetId="1" r:id="rId1"/></sheets></workbook>"#.into()),
            ("xl/_rels/workbook.xml.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#.into()),
            ("xl/worksheets/sheet1.xml", format!(r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>a</t></is></c></row><row>{cell}</row></sheetData></worksheet>"#)),
        ];
        for (name, body) in parts {
            zw.start_file(name, opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        }
        zw.finish().unwrap().into_inner()
    }

    /// #1236: a workbook whose main part is `xl/book2.xml` (named by the
    /// `officeDocument` relationship) converts like the conventional one —
    /// calamine and the package reads both follow the relationship.
    #[test]
    fn workbook_main_part_named_by_relationship() {
        use std::io::{Read, Write};
        let convert = |bytes: Vec<u8>| {
            let src = SourceDocument::from_bytes("t.xlsx", InputFormat::Xlsx, bytes);
            XlsxBackend::default()
                .convert(&src)
                .unwrap()
                .export_to_markdown()
        };
        let conventional = tiny_xlsx("B2");
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(conventional.clone())).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).unwrap();
            let name = f.name().unwrap().replace("workbook.xml", "book2.xml");
            let mut body = String::new();
            f.read_to_string(&mut body).unwrap();
            zw.start_file(name, opts).unwrap();
            zw.write_all(body.replace("xl/workbook.xml", "xl/book2.xml").as_bytes())
                .unwrap();
        }
        let renamed = zw.finish().unwrap().into_inner();
        assert_eq!(crate::sniff::detect(&renamed), Some(InputFormat::Xlsx));
        assert_eq!(convert(renamed), convert(conventional));
    }

    /// [`tiny_xlsx`] with `sheet` for its worksheet part.
    fn xlsx_with_sheet(sheet: &str) -> Vec<u8> {
        use std::io::{Read, Write};
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(tiny_xlsx("B2"))).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..zip.len() {
            let mut part = zip.by_index(i).unwrap();
            let name = part.name().unwrap().into_owned();
            let mut body = Vec::new();
            part.read_to_end(&mut body).unwrap();
            if name.contains("worksheets/") {
                body = sheet.as_bytes().to_vec();
            }
            zw.start_file(name, opts).unwrap();
            zw.write_all(&body).unwrap();
        }
        zw.finish().unwrap().into_inner()
    }

    /// #1592 (docling#5849 / docling#5850): a sheet's `<hyperlink>`s name
    /// their address through the sheet's relationships — every cell of the
    /// range gets it, a `location` alone (a place in the workbook) or an
    /// address starting with `#` gives none, a `location` beside an
    /// address is joined after `#` — and a `HYPERLINK` formula links its
    /// cell when its address is a plain string.
    #[test]
    fn cell_links_are_read_from_hyperlinks_and_formulas() {
        let rel = |id: &str, target: &str| super::super::ooxml::Relationship {
            id: id.into(),
            rel_type:
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink"
                    .into(),
            target: target.into(),
            external: true,
        };
        let rels = [
            rel("rId1", "https://example.org/a?x=1&y=2"),
            rel("rId2", "https://example.org/page"),
            rel("rId3", "#Other!A1"),
            rel("rId4", "javascript:alert(1)"),
            rel("rId5", "https://example.org/col"),
        ];
        let xml = r##"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData>
            <row r="1"><c r="C1" t="str"><f>HYPERLINK("https://example.org/f?a=1&amp;b=""q""", "shown")</f><v>shown</v></c>
            <c r="D1" t="str"><f>hyperlink( "#Sheet2!A1" ,"inside")</f><v>inside</v></c>
            <c r="E1" t="str"><f>HYPERLINK("https://example.org/"&amp;A1,"computed")</f><v>computed</v></c>
            <c r="F1" t="str"><f>HYPERLINK(A1)</f><v>ref</v></c></row>
            <row r="2"><c r="A2" t="str"><f>HYPERLINK("https://example.org/formula","both")</f><v>both</v></c></row>
            </sheetData><hyperlinks>
            <hyperlink ref="A1:B2" r:id="rId1"/>
            <hyperlink ref="A3" r:id="rId2" location="part"/>
            <hyperlink ref="A4" location="Other!A1"/>
            <hyperlink ref="A5" r:id="rId3"/>
            <hyperlink ref="A6" r:id="rId4"/>
            <hyperlink ref="A7" r:id="rMissing"/>
            <hyperlink ref="H:H" r:id="rId5"/>
            </hyperlinks></worksheet>"##;
        let links = sheet_hyperlinks(xml, &rels);
        // `(row, col)`, 0-based.
        for at in [(0, 0), (0, 1), (1, 1)] {
            assert_eq!(
                links.at(at.0, at.1),
                Some("https://example.org/a?x=1&y=2"),
                "{at:?}"
            );
        }
        // The `<hyperlinks>` element wins over the formula of its cell.
        assert_eq!(links.at(1, 0), Some("https://example.org/a?x=1&y=2"));
        assert_eq!(links.at(2, 0), Some("https://example.org/page#part"));
        for row in [3, 4, 5, 6] {
            assert_eq!(links.at(row, 0), None, "row {row}");
        }
        assert_eq!(links.at(0, 2), Some("https://example.org/f?a=1&b=\"q\""));
        for col in [3, 4, 5] {
            assert_eq!(links.at(0, col), None, "col {col}");
        }
        // A whole column is looked up, not listed.
        assert_eq!(links.at(1_000_000, 7), Some("https://example.org/col"));
        assert!(links.cells.len() < 16);
        assert!(!may_have_links("<worksheet><sheetData/></worksheet>"));
    }

    /// #1592 end to end: a linked cell is a `RichTableCell` over a text
    /// item with its `hyperlink` (docling#5850's shape) and Markdown's
    /// `[text](address)`; a merged linked cell keeps its span.
    #[test]
    fn a_linked_cell_keeps_its_address() {
        let src = SourceDocument::from_bytes(
            "xlsx_cell_links.xlsx",
            InputFormat::Xlsx,
            fixture("xlsx_cell_links.xlsx"),
        );
        let doc = XlsxBackend::default().convert(&src).unwrap();
        let md = doc.export_to_markdown();
        for link in [
            "[the manual](https://example.org/manual)",
            "[the annex](https://example.org/annex)",
            "[section](https://example.org/page#part)",
            "[write to us](mailto:team@example.org)",
        ] {
            assert!(md.contains(link), "{link} in\n{md}");
        }
        assert!(md.contains("| go to Other "), "{md}");
        let json = doc.export_to_json_value();
        let cells = json["tables"][0]["data"]["table_cells"].as_array().unwrap();
        let wide = cells
            .iter()
            .find(|c| c["text"] == "wide link")
            .expect("the merged linked cell");
        assert_eq!(wide["col_span"], 2);
        let item = wide["ref"]["$ref"].as_str().unwrap();
        let ix: usize = item.rsplit('/').next().unwrap().parse().unwrap();
        assert_eq!(json["texts"][ix]["text"], "wide link");
        assert_eq!(json["texts"][ix]["hyperlink"], "https://example.org/wide");
        assert_eq!(json["texts"][ix]["parent"]["$ref"], "#/tables/0");
        let inside = cells.iter().find(|c| c["text"] == "go to Other").unwrap();
        assert!(inside.get("ref").is_none());
    }

    /// #1505: what cannot be read of a sheet costs itself, not the sheet, and
    /// is said on the document — and a cell's `extLst`, which is valid, costs
    /// nothing.
    #[test]
    fn an_unreadable_cell_does_not_drop_its_sheet() {
        use docling_core::NoticeKind;
        let convert = |sheet: &str| {
            let src =
                SourceDocument::from_bytes("t.xlsx", InputFormat::Xlsx, xlsx_with_sheet(sheet));
            let doc = XlsxBackend::default().convert(&src).unwrap();
            let rows = flatten(doc.nodes()).into_iter().find_map(|n| match n {
                Node::Table(t) => Some(t.rows.clone()),
                _ => None,
            });
            (rows.unwrap_or_default(), doc.notices)
        };
        let sheet = |head: &str, last: &str| {
            format!(
                "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{head}<sheetData>\
                 <row r=\"1\"><c r=\"A1\"><v>1</v></c><c r=\"B1\"><v>2</v></c></row>\
                 <row r=\"2\"><c r=\"A2\"><v>3</v></c>{last}</row>\
                 <row r=\"3\"><c r=\"A3\"><v>5</v></c><c r=\"B3\"><v>6</v></c></row></sheetData></worksheet>"
            )
        };
        let whole = [["1", "2"], ["3", "4"], ["5", "6"]];
        let holed = [["1", "2"], ["3", ""], ["5", "6"]];

        for (head, cell) in [
            (
                "",
                "<c r=\"B2\"><v>4</v><extLst><ext uri=\"x\"><v>9</v></ext></extLst></c>",
            ),
            ("", "<c r=\"B2\"><extLst/><f>2+2</f><v>4</v></c>"),
            ("<dimension ref=\"?\"/>", "<c r=\"B2\"><v>4</v></c>"),
        ] {
            let (rows, notices) = convert(&sheet(head, cell));
            assert_eq!(rows, whole, "{head}{cell}");
            assert!(notices.is_empty(), "{notices:?}");
        }

        let (rows, notices) = convert(&sheet("", "<c r=\"B\"><v>4</v></c>"));
        assert_eq!(rows, holed);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, NoticeKind::PageIncomplete { page_no: 1 });
        let message = &notices[0].message;
        assert!(
            message.starts_with("sheet \"Sheet\": 1 cell could not be read (after A2: "),
            "{message}"
        );

        // The XML breaks off: what came before it stays.
        let cut = sheet("", "<c r=\"B2\"><v>4</v></c>");
        let cut = cut.split("<row r=\"3\">").next().unwrap();
        let (rows, notices) = convert(cut);
        assert_eq!(rows, [["1", "2"], ["3", "4"]]);
        assert!(notices[0].message.contains("breaks off"), "{notices:?}");

        // No sheet at all: a page left out.
        let (rows, notices) = convert("<worksheet/>");
        assert!(rows.is_empty());
        assert_eq!(notices[0].kind, NoticeKind::PageSkipped { page_no: 1 });
    }

    /// #1593: a formula without a stored value is counted; a string
    /// formula whose value is the empty string, a computed formula and a
    /// plain value are not.
    #[test]
    fn formulas_without_value_are_counted() {
        let xml = r#"<worksheet><sheetData><row r="1">
            <c r="A1"><f>SUM(B1:B2)</f></c>
            <c r="A2"><f>SUM(B1:B2)</f><v></v></c>
            <c r="A3" t="str"><f>"" &amp; ""</f><v></v></c>
            <c r="A4"><f>1+1</f><v>2</v></c>
            <c r="A5"><v>7</v></c>
            <c r="A6"><f t="shared" si="0"/></c>
            <c r="A7"/>
        </row></sheetData></worksheet>"#;
        assert_eq!(formulas_without_value(xml), 3);
        assert_eq!(
            formulas_without_value("<worksheet><c><v>1</v></c></worksheet>"),
            0
        );

        // `A2` a formula with no value.
        let bytes = tiny_xlsx_with(r#"<c r="A2"><f>A1</f></c>"#);
        let src = SourceDocument::from_bytes("x.xlsx", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");
        assert_eq!(doc.notices.len(), 1, "{:?}", doc.notices);
        assert_eq!(
            doc.notices[0].kind,
            docling_core::NoticeKind::PageIncomplete { page_no: 1 }
        );
        assert_eq!(
            doc.notices[0].message,
            "sheet \"Sheet\": 1 formula has no stored value; open and save the file \
             in a spreadsheet application to get it"
        );
    }

    #[test]
    fn columns_are_named_as_excel_does() {
        let names = [0, 25, 26, 701, 702, 16383].map(column_name);
        assert_eq!(names, ["A", "Z", "AA", "ZZ", "AAA", "XFD"]);
    }

    /// The tables of a one-sheet workbook as `(rows, notices)`.
    fn sheet_rows(bytes: Vec<u8>) -> (Vec<Vec<Vec<String>>>, usize) {
        let src = SourceDocument::from_bytes("x.xlsx", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");
        let tables = flatten(doc.nodes())
            .into_iter()
            .filter_map(|n| match n {
                Node::Table(t) => Some(t.rows.clone()),
                _ => None,
            })
            .collect();
        (tables, doc.notices.len())
    }

    /// A 4 KB workbook with a value in `A1` and one in `XFD1048576` spans 17
    /// billion cells: calamine's dense grid for it is a 512 GB allocation
    /// that aborted the process, and skipping the sheet lost its content for
    /// one stray value (#1591). It is read from its two cells.
    #[test]
    fn a_value_far_from_the_others_keeps_the_sheet() {
        let one = |t: &str| vec![vec![t.to_string()]];
        assert_eq!(
            sheet_rows(tiny_xlsx("XFD1048576")),
            (vec![one("a"), one("b")], 0)
        );
        // (`A2`, not `B2`: diagonal cells are two regions under docling's
        // 4-neighbour flood fill.)
        assert_eq!(
            sheet_rows(tiny_xlsx("A2")),
            (vec![vec![vec!["a".into()], vec!["b".into()]]], 0)
        );
    }

    fn cells_of(at: &[(u32, u32)]) -> Vec<calamine::Cell<Data>> {
        let mut cells: Vec<_> = at
            .iter()
            .enumerate()
            .map(|(i, &at)| calamine::Cell::new(at, Data::String(format!("v{i}"))))
            .collect();
        cells.sort_by_key(|c| c.get_position());
        cells
    }

    /// The cap holds the used area for a dense grid and the filled cells for
    /// a list; a position written twice holds its last value in both.
    #[test]
    fn a_sheet_is_laid_out_listed_or_refused_by_its_cells() {
        let cells = cells_of(&[(0, 0), (4, 4), (0, 0)]);
        for (cap, dense) in [(25, true), (24, false), (2, false)] {
            let grid = sheet_grid(cells.clone(), cap).unwrap();
            assert_eq!(matches!(grid, SheetGrid::Dense(_)), dense, "{cap}");
            assert_eq!((grid.first(), grid.last()), (Some((0, 0)), Some((4, 4))));
            assert_eq!(grid.cell((0, 0)), Some(&Data::String("v2".into())));
            assert_eq!(grid.filled().count(), 2);
        }
        let refused = sheet_grid(cells, 1).err().unwrap();
        assert!(refused.contains("2 filled cells exceed"), "{refused}");
    }

    /// The two forms of a sheet give the same tables: random cells and
    /// merges, the used area starting anywhere.
    #[test]
    fn a_listed_sheet_finds_the_tables_a_dense_one_does() {
        let mut seed = 0x9e37_79b9_u32;
        let mut rnd = |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n
        };
        let mut tables_seen = 0;
        for round in 0..300 {
            let (h, w) = (1 + rnd(14), 1 + rnd(9));
            let origin = (rnd(5), rnd(5));
            let at: Vec<(u32, u32)> = (0..1 + rnd(h * w))
                .map(|_| (origin.0 + rnd(h), origin.1 + rnd(w)))
                .collect();
            let merges: Merges = (0..rnd(3))
                .map(|_| {
                    let (r, c) = (rnd(12), rnd(9));
                    ((r, c), (r + rnd(3), c + rnd(4)))
                })
                .collect();
            let cells = cells_of(&at);
            let dense = Range::from_sparse(cells.clone()).unwrap();
            let sparse = SparseSheet::new(cells, dense.start().unwrap(), dense.end().unwrap());
            for skip_empty in [false, true] {
                fn found(
                    grid: &impl CellGrid,
                    merges: &Merges,
                    skip_empty: bool,
                ) -> (SheetFrame, Vec<FoundTable>) {
                    let frame = sheet_frame(grid, merges);
                    let tables = find_tables(
                        grid,
                        &frame,
                        skip_empty,
                        &SheetFormats::default(),
                        false,
                        // A small budget, so that regions are split too.
                        &mut FillBudget::new(10),
                    );
                    (frame, tables)
                }
                let print = |(frame, tables): (SheetFrame, Vec<FoundTable>)| {
                    let tables: Vec<String> = tables
                        .iter()
                        .map(|t| {
                            let at = (t.min_r, t.max_r, t.min_c, t.max_c);
                            format!("{:?} {at:?} {:?}", t.table, t.label)
                        })
                        .collect();
                    (frame.origin, frame.height, frame.width, tables)
                };
                let want = print(found(&dense, &merges, skip_empty));
                tables_seen += want.3.len();
                assert_eq!(
                    print(found(&sparse, &merges, skip_empty)),
                    want,
                    "round {round}: {at:?} {merges:?}"
                );
            }
        }
        assert!(tables_seen > 600, "{tables_seen}");
    }

    /// A listed sheet's tables hold no more positions than the cap: its used
    /// area does not bound them, as a dense sheet's does.
    #[test]
    fn a_listed_sheets_tables_stay_within_the_cap() {
        // A 10 × 10 frame of 19 cells: one region, 100 positions.
        let at: Vec<(u32, u32)> = (0..10)
            .map(|i| (i, 0))
            .chain((1..10).map(|i| (0, i)))
            .collect();
        let Ok(grid) = sheet_grid(cells_of(&at), 99) else {
            panic!("19 filled cells")
        };
        assert!(matches!(grid, SheetGrid::Sparse(_)));
        let frame = sheet_frame(&grid, &Merges::new());
        for (cap, over) in [(100, false), (99, true)] {
            let mut budget = FillBudget::default().within(cap);
            let formats = SheetFormats::default();
            let tables = find_tables(&grid, &frame, false, &formats, false, &mut budget);
            assert_eq!((budget.over, tables.len()), (over, usize::from(!over)));
        }
    }

    /// docling's sheet groups and cell comments: each worksheet becomes a
    /// `sheet` group named after it, and every cell note becomes a
    /// `comment-{sheet}-{cell}` section that the item covering the cell points
    /// at (docling's `_find_cell_item`).
    #[test]
    fn sheet_groups_and_cell_comments() {
        let path = format!(
            "{}/../../tests/data/xlsx/sources/xlsx_comments.xlsx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.xlsx", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");

        // The sheet's page marker leads; the group follows it.
        let Some(Node::Group {
            label,
            name,
            layer,
            children,
        }) = doc.nodes().iter().find(|n| matches!(n, Node::Group { .. }))
        else {
            panic!("no sheet group in {:?}", doc.nodes());
        };
        assert_eq!(
            (label.as_str(), name.as_deref(), *layer),
            ("sheet", Some("Sheet1"), None)
        );
        assert_eq!(children.len(), 3, "the sheet's three tables");

        // The comment sections follow the sheets, in row-major cell order; a
        // threaded cell contributes one section node per message (the JSON
        // export folds same-named neighbours into one group, docling#4353).
        let sections: Vec<&str> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::CommentSection { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            sections,
            [
                "comment-Sheet1-A1",
                "comment-Sheet1-B2",
                "comment-Sheet1-F7",
                "comment-Sheet1-F7",
                "comment-Sheet1-G12"
            ]
        );
        // A1 annotates the first table, B2 the second, F7 and G12 both land in
        // the third — the item whose cell range covers each commented cell.
        let annotated: Vec<Vec<usize>> = children
            .iter()
            .map(|c| match c {
                Node::Prov { inner, .. } => match inner.as_ref() {
                    Node::Commented { comments, .. } => comments.clone(),
                    _ => Vec::new(),
                },
                Node::Commented { comments, .. } => comments.clone(),
                _ => Vec::new(),
            })
            .collect();
        // The third table is annotated by both F7 messages and G12's.
        assert_eq!(annotated, vec![vec![0], vec![1], vec![2, 3, 4]]);
    }

    /// docling#5015 (`test_images_placed_in_cells`): an image placed in a
    /// cell is a picture under the table, which the cell — a
    /// `RichTableCell` with empty text — refers to; Excel's alt text is the
    /// picture's description. An error value without an image keeps its
    /// text, and a lone image cell is a one-cell table of it.
    #[test]
    fn images_placed_in_cells_are_rich_cell_pictures() {
        let path = format!(
            "{}/../../tests/data/xlsx/sources/xlsx_10_place_in_cell.xlsx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.xlsx", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");
        let json = doc.export_to_json_value();
        let table = &json["tables"][0];
        let cells = table["data"]["table_cells"].as_array().unwrap();
        let cell = |r: u64, c: u64| {
            cells
                .iter()
                .find(|x| x["start_row_offset_idx"] == r && x["start_col_offset_idx"] == c)
                .unwrap()
        };
        for (row, pic, alt) in [(1, 0, "A red square"), (2, 1, "A green square")] {
            let cell = cell(row, 1);
            assert_eq!(cell["text"], "");
            let pic_ref = format!("#/pictures/{pic}");
            assert_eq!(cell["ref"]["$ref"], pic_ref.as_str());
            let picture = &json["pictures"][pic];
            assert_eq!(picture["parent"]["$ref"], "#/tables/0");
            assert!(picture["image"]["uri"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png"));
            // docling's own description: text only, no legacy annotation.
            assert_eq!(
                picture["meta"]["description"],
                serde_json::json!({ "text": alt })
            );
            assert_eq!(picture["annotations"], serde_json::json!([]));
            // The picture's box is its cell's, on the sheet's page.
            assert_eq!(picture["prov"][0]["page_no"], 1);
            assert_eq!(picture["prov"][0]["bbox"]["t"], row as f64);
            assert_eq!(picture["prov"][0]["bbox"]["l"], 1.0);
        }
        assert_eq!(
            table["children"],
            serde_json::json!([{ "$ref": "#/pictures/0" }, { "$ref": "#/pictures/1" }])
        );
        // An error value without an image is cell content.
        assert!(cell(1, 3).get("ref").is_none());
        assert!(!cell(1, 3)["text"].as_str().unwrap().is_empty());
        // The "Logo" sheet: one image cell, a one-cell table holding it.
        let logo = &json["tables"][1];
        assert_eq!(
            logo["data"]["table_cells"][0]["ref"]["$ref"],
            "#/pictures/2"
        );
        assert_eq!(json["pictures"][2]["prov"][0]["page_no"], 2);
        assert!(json["pictures"][2]["meta"].is_null());

        let md = doc.export_to_markdown();
        assert!(
            md.contains("| apple  | <!-- image -->  A red square   |"),
            "{md}"
        );
        assert!(md.contains("| <!-- image -->   |"), "{md}");
    }

    /// docling#5015 (`test_image_cell_next_to_a_section_label`): an image
    /// cell in the first row is content, so a merged label beside it is not
    /// split off as a section label; the header test counts text cells only.
    #[test]
    fn an_image_cell_keeps_a_merged_label_in_its_table() {
        let mut range: Range<Data> = Range::new((0, 0), (3, 2));
        range.set_value((0, 0), Data::String("Fruit list".into()));
        range.set_value((0, 2), Data::Error(calamine::CellErrorType::Value));
        for (r, row) in [
            ["name", "qty", "note"],
            ["apple", "1", "x"],
            ["pear", "2", "y"],
        ]
        .iter()
        .enumerate()
        {
            for (c, v) in row.iter().enumerate() {
                range.set_value((r as u32 + 1, c as u32), Data::String((*v).into()));
            }
        }
        let frame = sheet_frame(&range, &vec![((0, 0), (0, 1))]);
        let image = Arc::new(xlsx_richdata::CellImage {
            image: None,
            alt_text: Some("Section icon".into()),
        });
        let formats = SheetFormats {
            images: HashMap::from([((0, 2), image)]),
            ..SheetFormats::default()
        };
        let found = find_tables(
            &range,
            &frame,
            false,
            &formats,
            false,
            &mut FillBudget::default(),
        );
        assert_eq!(found.len(), 1);
        let t = &found[0];
        assert!(t.label.is_none(), "the label stays in the table");
        assert_eq!((t.table.rows.len(), t.table.rows[0].len()), (4, 3));
        assert_eq!(t.table.rows[0][2], "<!-- image -->  Section icon");
        let blocks = t.table.cell_blocks.as_ref().expect("a rich cell");
        let [Node::Prov { bbox, inner, .. }] = blocks[0][2].as_slice() else {
            panic!("{:?}", blocks[0][2]);
        };
        assert_eq!(*bbox, [2.0, 0.0, 3.0, 1.0]);
        assert!(matches!(**inner, Node::Picture { .. }));
        assert!(blocks[0][0].is_empty() && blocks[1][2].is_empty());
        // Without the rich value the error cell is ordinary content.
        let plain = find_tables(
            &range,
            &frame,
            false,
            &SheetFormats::default(),
            false,
            &mut FillBudget::default(),
        );
        assert!(plain[0].table.cell_blocks.is_none());
    }

    /// docling PR #3727: a merged full-width cell directly above a real
    /// header row is a section label — a paragraph before the table, not a
    /// swallowed header.
    #[test]
    fn section_label_splits_off_the_table() {
        let path = format!(
            "{}/../../tests/data/xlsx/sources/xlsx_09_section_label_header.xlsx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.xlsx", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");
        let nodes = flatten(doc.nodes());
        let para = nodes
            .iter()
            .position(|n| matches!(n, Node::Paragraph { text } if text == "Reading List"));
        let table_ix = nodes
            .iter()
            .position(|n| matches!(n, Node::Table(_)))
            .expect("a table");
        let para = para.expect("section label emitted as a paragraph");
        assert!(para < table_ix, "label precedes the table");
        if let Node::Table(t) = nodes[table_ix] {
            assert_eq!(t.rows[0][0], "#", "real header row leads the table");
            assert!(
                t.rows.iter().all(|r| r[0] != "Reading List"),
                "label absorbed into the table: {:?}",
                t.rows
            );
        }
    }

    #[test]
    fn workbook_sheets_read_by_namespace_and_unescaped() {
        // #1549: another prefix for both namespaces, and an escaped name.
        let xml = r#"<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
            xmlns:rel="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <x:sheets><x:sheet name="P&amp;L" sheetId="1" rel:id="rId7"/>
            <x:sheet name="Module" sheetId="2" rel:id=""/></x:sheets></x:workbook>"#;
        assert_eq!(
            workbook_sheets(xml),
            vec![
                ("P&L".to_string(), "rId7".to_string()),
                ("Module".to_string(), String::new()),
            ]
        );
    }

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/tests/data/xlsx/sources/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(path).expect("fixture exists")
    }

    fn paragraphs(doc: &DoclingDocument) -> Vec<String> {
        flatten(doc.nodes())
            .into_iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_sheet_without_a_part_is_left_out() {
        // #1547: `r:id=""` (XLSX) or an empty `strRelID` (XLSB) on the
        // second sheet refused the whole workbook.
        for name in ["xlsx_empty_sheet_id.xlsx", "xlsb_empty_sheet_id.xlsb"] {
            let src = SourceDocument::from_bytes(name, InputFormat::Xlsx, fixture(name));
            let doc = XlsxBackend::default().convert(&src).expect(name);
            let tables = flatten(doc.nodes())
                .into_iter()
                .filter(|n| matches!(n, Node::Table(_)))
                .count();
            assert_eq!(tables, 1, "{name}");
        }
    }

    #[test]
    fn text_boxes_and_smart_art_are_read() {
        // #1541.
        for name in ["xlsx_text_box.xlsx", "xlsb_text_box.xlsb"] {
            let src = SourceDocument::from_bytes(name, InputFormat::Xlsx, fixture(name));
            let doc = XlsxBackend::default().convert(&src).expect(name);
            assert_eq!(paragraphs(&doc), vec!["Text of the box"], "{name}");
        }
        let name = "xlsx_smartart.xlsx";
        let src = SourceDocument::from_bytes(name, InputFormat::Xlsx, fixture(name));
        let doc = XlsxBackend::default().convert(&src).expect(name);
        let items: Vec<&str> = flatten(doc.nodes())
            .into_iter()
            .filter_map(|n| match n {
                Node::ListItem { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(items, vec!["Plan", "Build"]);
    }

    #[test]
    fn formats_reach_a_sheet_named_with_an_ampersand_and_cells_without_references() {
        // #1549: sheet "P&L", prefixed XML, cells without `r`.
        let name = "xlsx_prefixed_ampersand_sheet.xlsx";
        let src = SourceDocument::from_bytes(name, InputFormat::Xlsx, fixture(name));
        let doc = XlsxBackend::default().convert(&src).expect(name);
        let nodes = flatten(doc.nodes());
        let Some(Node::Table(table)) = nodes.iter().find(|n| matches!(n, Node::Table(_))) else {
            panic!("no table");
        };
        assert_eq!(table.rows[1], vec!["A", "25%", "31 Jan 2024"]);
        assert!(nodes.iter().any(|n| matches!(n, Node::Chart { .. })));
    }

    /// Binary workbook (issue #210): the visible sheet's table converts with
    /// openpyxl-style values, the hidden sheet's group carries the invisible
    /// content layer, and the second sheet trails a page break.
    #[test]
    fn xlsb_tables_and_hidden_sheet() {
        let path = format!(
            "{}/tests/data/xlsx/sources/xlsb-tables.xlsb",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.xlsb", InputFormat::Xlsx, bytes);
        let doc = XlsxBackend::default().convert(&src).expect("converts");
        let nodes = flatten(doc.nodes());
        let Some(Node::Table(sales)) = nodes.iter().find(|n| matches!(n, Node::Table(_))) else {
            panic!("no visible table in {:?}", doc.nodes());
        };
        assert_eq!(sales.rows[0], vec!["region", "q1", "q2"]);
        assert_eq!(sales.rows[1], vec!["EMEA", "100", "110.5"]);
        let hidden = doc.nodes().iter().any(|n| {
            matches!(
                n,
                Node::Group { layer: Some(docling_core::ContentLayer::Invisible), children, .. }
                    if children.iter().any(|c| matches!(c, Node::Table(_)))
            )
        });
        assert!(
            hidden,
            "hidden sheet's group on the invisible layer: {:?}",
            doc.nodes()
        );
        assert!(doc.nodes().iter().any(|n| matches!(n, Node::PageBreak)));
    }
}
