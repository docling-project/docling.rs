//! docling's item tree for OpenDocument files — the structure the JSON export
//! serializes.
//!
//! `odf.rs` walks `content.xml` into the flat node stream Markdown / DocLang /
//! LaTeX render. Upstream's `opendocument_backend` hands docling-core a
//! different shape: a paragraph of several formatting/hyperlink runs is an
//! `inline` group of one `text` item per run, a heading or title with mixed
//! runs is an empty block over such a group, lists are `list` groups whose
//! items carry docling's marker (`1.`, or the level style's `num-suffix`) and
//! nest under the previous item, a table cell holding lists, several
//! paragraphs, images or a nested table is a `RichTableCell` whose content
//! lives in a `rich_cell_group_{table}_{col}_{row}` group under the table,
//! an embedded chart is a classified picture with its data, a presentation
//! is one `chapter` group per slide, and a spreadsheet one `section` group
//! per sheet with every table's cell-range provenance on the sheet's page.
//! Every item is numbered in creation order.
//!
//! This module ports that construction call-for-call (docling 2.129,
//! `_add_odf_children` / `_add_odf_paragraph` / `_add_odf_list` /
//! `_add_table_from_odf`, the `Odt`/`Odp`/`Ods` converters) into a
//! [`docling_core::tree::ItemTree`], reading the XML through `odf.rs`'s own
//! style, run, list and cell helpers so both walks read the file alike.

use std::collections::{HashMap, HashSet, VecDeque};

use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeKind, TreeNote, TreeProv};
use docling_core::{ContentLayer, PictureDescription, PictureImage, Script, Table, TableCell};
use roxmltree::Node as XmlNode;

use super::odf_drawing::OdfDrawings;

use super::odf::{
    attr, box_blocks, cell_has_image, collect_runs, comment_threads, dense_table_width,
    element_has_text, fit_repeats, image_can_be_bitmap, in_text_box, inline_chart, is_list_tag,
    is_rich_cell, is_slide_title_element, is_text_box, is_transparent_container, item_has_content,
    item_headings, level_is_enumerated, level_start, list_has_direct_text, list_has_renderable,
    list_items, list_level, list_starts_with_empty_nested, max_repeated_cells, odf_item_content,
    odf_marker, ods_cell_text, para_plain_text, paragraph_fmt, paragraph_list_style,
    paragraph_style_names, section_is_hidden, slide_has_visible_title, slide_is_hidden, text_boxes,
    Annotation, Fmt, MasterPart, OdfLevel, Repeats, Run, Styles,
};

/// The tree plus the spreadsheet pages docling adds (`page_no`, width,
/// height) — the JSON's `pages` map comes from the flat stream's markers, so
/// the caller pushes them there.
pub(super) struct Built {
    pub(super) tree: ItemTree,
    pub(super) pages: Vec<(usize, f64, f64)>,
    /// What the walk left out to stay within a limit (#1603).
    pub(super) notices: Vec<docling_core::Notice>,
}

/// docling's `_OdfListState`: what a following sibling list may continue.
#[derive(Clone, Copy)]
struct ListState {
    group: usize,
    last_item: Option<usize>,
    enumerated: bool,
    counter: i64,
    /// Its numbers, in [`Walker::numbers`].
    numbers: usize,
}

/// The `list` group a run of style-numbered paragraphs (#826) shares.
struct StyleListGroup {
    style: String,
    group: usize,
    enumerated: bool,
    counter: i64,
    level: Option<OdfLevel>,
}

/// A comment thread (#829): its first comment's holding `<text:p>` /
/// `<text:h>`, the comments, and whether its group exists yet.
struct CommentThread {
    anchor: Option<roxmltree::NodeId>,
    comments: Vec<usize>,
    attached: bool,
}

/// The shapes of a notes page that show the slide or a field rather than the
/// speaker notes (docling's `_ODP_NOTES_PAGE_FIELD_CLASSES`): the slide
/// thumbnail, and the slide number, date, header and footer fields.
pub(super) const NOTES_PAGE_FIELD_CLASSES: &[&str] =
    &["page", "page-number", "date-time", "header", "footer"];

struct Walker<'s> {
    tree: ItemTree,
    styles: &'s Styles,
    tables: usize,
    /// `<text:note>` calls placed in text items: `(item, offset, note)` —
    /// hung on the items once the note bodies exist (#538).
    note_calls: Vec<(usize, usize, roxmltree::NodeId)>,
    /// The body's reviewer comments and their threads (#829).
    annotations: Vec<Annotation>,
    threads: Vec<CommentThread>,
    /// The workbook's repeat budget, spent sheet by sheet in order, and the
    /// current sheet's kept repetitions (#1172).
    repeat_budget: usize,
    sheet_repeats: Option<Repeats>,
    /// The current sheet's rows with the grid row each starts at, read once
    /// per sheet (#1584): each of its regions reads only its own rows.
    sheet_rows: Option<Vec<(usize, roxmltree::NodeId)>>,
    /// The current sheet's page number and name, for its notices (#1603).
    sheet: Option<(usize, String)>,
    /// What a sheet lost to a limit (#1603): the result says so.
    notices: Vec<docling_core::Notice>,
    /// The last number given at each level of every list, and which of them a
    /// list style and an `xml:id` name last (#1553, [`Walker::list_numbers`]).
    numbers: Vec<Vec<i64>>,
    numbers_by_style: HashMap<String, usize>,
    numbers_by_id: HashMap<String, usize>,
    /// Inside a slide's frame, whose pictures were all added with it.
    in_slide_frame: bool,
    /// A text document: its tables keep their empty rows and columns.
    whole_tables: bool,
}

/// `<office:text>` body children.
pub(super) fn build_text(
    body: XmlNode,
    styles: &Styles,
    annotations: &[Annotation],
    furniture: &[MasterPart],
) -> Built {
    let mut w = Walker::new(styles);
    w.whole_tables = true;
    w.detach_annotations(annotations);
    w.add_children(body.children().filter(XmlNode::is_element), None, None);
    // The master pages' headers and footers (#830): the DOCX backend's
    // `_add_header_footer` shape — a furniture-layer `page header` /
    // `page footer` section per part, holding the part's blocks.
    for part in furniture {
        let group = w.tree.add(
            None,
            Some(ContentLayer::Furniture),
            TreeKind::Group {
                label: "section".into(),
                name: if part.footer {
                    "page footer".into()
                } else {
                    "page header".into()
                },
            },
        );
        w.add_children(
            part.el.children().filter(XmlNode::is_element),
            Some(group),
            Some(ContentLayer::Furniture),
        );
    }
    // `_add_footnotes` (docling#4375): each note body a furniture `footnote`
    // text on the body, after the whole walk.
    let mut bodies = std::collections::HashMap::new();
    // #1600: the note's paragraphs are read as the body's are (their links,
    // spaces, tabs and line breaks), one line each — docling's footnote
    // text (odfdo's `text_content`) has the same lines. A note with a link
    // is an inline group of `footnote` runs, the link on its run, as the
    // DOCX backend has a linked note (docling#5322); docling writes the
    // link's Markdown into the footnote's text instead.
    for (note, paragraphs) in super::odf::note_bodies(body) {
        let doc = body.document();
        let paras: Vec<Vec<Run>> = paragraphs
            .iter()
            .filter_map(|&p| doc.get_node(p))
            .map(|p| runs_of(p, styles))
            .filter(|runs| !text_from_runs(runs).is_empty())
            .collect();
        let text = paras
            .iter()
            .map(|runs| text_from_runs(runs))
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            continue;
        }
        let linked = paras.iter().flatten().any(|r| r.href.is_some());
        let id = if linked {
            // The paragraphs' runs with a plain line break between two
            // paragraphs, merged into the plain runs beside it.
            let mut runs = Vec::new();
            for (ix, para) in paras.into_iter().enumerate() {
                if ix > 0 {
                    runs.push(Run {
                        text: "\n".into(),
                        fmt: Fmt::default(),
                        href: None,
                        formula: false,
                    });
                }
                runs.extend(para);
            }
            let runs = normalize_runs(runs);
            w.add_text_runs(&runs, "footnote", None, Some(ContentLayer::Furniture))
                .expect("a note with text has runs")
        } else {
            w.tree.add(
                None,
                Some(ContentLayer::Furniture),
                TreeKind::Text {
                    label: "footnote".into(),
                    text: text.clone(),
                    orig: None,
                    formatting: None,
                    hyperlink: None,
                    level: None,
                    list: None,
                },
            )
        };
        // The footnote's items: the item, or the group and its runs.
        let items = id..w.tree.items.len();
        // A comment in the note's body hangs on the footnote item.
        let note_el = body.document().get_node(note).expect("note node");
        w.attach_comments(
            note_el
                .descendants()
                .filter(|n| n.has_tag_name("p") || n.has_tag_name("h"))
                .map(|n| n.id()),
            Some(id),
        );
        bodies.insert(note, (items, text));
    }
    // #538: each note on the text item that calls it, for the Pandoc AST.
    for (item, offset, note) in std::mem::take(&mut w.note_calls) {
        if let Some((body_items, text)) = bodies.get(&note) {
            w.tree.items[item].notes.push(TreeNote {
                offset,
                text: text.clone(),
                marker: 0,
            });
            for body_item in body_items.clone() {
                w.tree.items[body_item].note_body = true;
            }
        }
    }
    w.attach_rest();
    Built {
        tree: w.tree,
        pages: Vec::new(),
        notices: w.notices,
    }
}

/// `<office:presentation>`: `OdpDocumentBackend.convert`.
pub(super) fn build_presentation(
    pres: XmlNode,
    styles: &Styles,
    masters: &HashMap<String, XmlNode>,
) -> Built {
    let mut w = Walker::new(styles);
    let decls = SlideDecls::read(pres);
    for (idx, page) in pres
        .children()
        .filter(|c| c.has_tag_name("page"))
        .enumerate()
    {
        let slide_name = attr(page, "name")
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("slide-{}", idx + 1));
        let slide = w.tree.add(
            None,
            None,
            TreeKind::Group {
                label: "chapter".into(),
                name: format!("slide-{idx}"),
            },
        );
        if !slide_has_visible_title(page) {
            w.tree.add(
                Some(slide),
                None,
                text_kind("title", &slide_name, None, None),
            );
        }
        w.walk_slide(page, slide);
        w.add_slide_furniture(page, slide, masters, &decls);
        w.add_slide_comments(page, idx);
        // `_hide_slide` (#753, docling#4767): the slide group and its body
        // items move to the invisible layer, its furniture with them.
        if slide_is_hidden(page, styles) {
            for item in &mut w.tree.items[slide..] {
                if item.layer.is_none() || item.layer == Some(ContentLayer::Furniture) {
                    item.layer = Some(ContentLayer::Invisible);
                }
            }
        }
    }
    Built {
        tree: w.tree,
        pages: Vec::new(),
        notices: w.notices,
    }
}

/// A presentation's footer and date declarations by name (#1616): the
/// text Impress's "Header and Footer" writes once, which each slide that
/// shows it names. A date that is the current one (`presentation:source`
/// `current`) has no text of the slide's.
#[derive(Default)]
struct SlideDecls {
    footers: HashMap<String, String>,
    dates: HashMap<String, String>,
}

impl SlideDecls {
    fn read(pres: XmlNode) -> Self {
        let mut decls = Self::default();
        for el in pres.children().filter(XmlNode::is_element) {
            let map = match el.tag_name().name() {
                "footer-decl" => &mut decls.footers,
                "date-time-decl" if attr(el, "source") != Some("current") => &mut decls.dates,
                _ => continue,
            };
            let text: String = el
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if let (Some(name), false) = (attr(el, "name"), text.is_empty()) {
                map.insert(name.to_string(), text);
            }
        }
        decls
    }
}

/// `<office:spreadsheet>`: `OdsDocumentBackend.convert`.
pub(super) fn build_spreadsheet(
    sheet: XmlNode,
    styles: &Styles,
    annotations: &[Annotation],
) -> Built {
    let mut w = Walker::new(styles);
    // A deliberate divergence: upstream detaches the comments of a text
    // document only (`OdtDocumentBackend.convert` → `_detach_annotations`),
    // so its spreadsheet cell reads `Unknown Author 2026-… Why Python?
    // Python is great` — the comment's author, date and body spliced ahead
    // of the cell's text. Here a cell's comment is detached the same way:
    // out of the cell, and its thread — the cell makes no item to hang it
    // on — a `comment_section` under the root, after the sheets, as the
    // XLSX backend has a cell's comment.
    w.detach_annotations(annotations);
    let mut pages = Vec::new();
    for (ix, table) in sheet
        .children()
        .filter(|c| c.has_tag_name("table"))
        .enumerate()
    {
        let page_no = ix + 1;
        // #1599: OpenDocument hides a sheet in its table style's
        // `style:table-properties` (`table:display="false"`) — where
        // LibreOffice writes it, also for the hidden copy of another
        // workbook's values it keeps for an external reference; docling
        // reads the attribute on `table:table`, which is kept.
        let hidden = attr(table, "display") == Some("false")
            || attr(table, "style-name").is_some_and(|s| w.styles.hidden_tables.contains(s));
        let layer = hidden.then_some(ContentLayer::Invisible);
        let group = w.tree.add(
            None,
            layer,
            TreeKind::Group {
                label: "section".into(),
                name: format!("sheet: {}", attr(table, "name").unwrap_or("")),
            },
        );
        let first = w.tree.items.len();
        w.convert_sheet(table, group, page_no, layer);
        // #1382: the sheet's drawings, after its tables.
        w.add_drawings(|| OdfDrawings::find(table, true), Some(group), layer);
        w.sheet_repeats = None;
        w.sheet_rows = None;
        w.sheet = None;
        // `_find_page_size` (docling#5300, #1173): the largest right and
        // bottom edge of the page's items, every content layer, in cell
        // units — 0×0 for a sheet without any. It used to be the extent
        // (`right − left`, `bottom − top`), which made the page smaller than
        // an offset table, and docling-core's clamp then cut the table's box.
        let mut ext: Option<(f64, f64)> = None;
        for item in &w.tree.items[first..] {
            if let Some(p) = &item.prov {
                let [_, _, r, b] = p.bbox;
                ext = Some(match ext {
                    None => (r, b),
                    Some((er, eb)) => (er.max(r), eb.max(b)),
                });
            }
        }
        let (w_, h_) = ext.unwrap_or((0.0, 0.0));
        pages.push((page_no, w_, h_));
    }
    w.attach_rest();
    Built {
        tree: w.tree,
        pages,
        notices: w.notices,
    }
}

fn text_kind(
    label: &str,
    text: &str,
    formatting: Option<Formatting>,
    hyperlink: Option<&str>,
) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting,
        hyperlink: hyperlink.map(str::to_string),
        level: None,
        list: None,
    }
}

/// docling's `Formatting` for a run, `None` when nothing is set
/// (`_formatting_or_none`).
fn formatting_of(fmt: Fmt) -> Option<Formatting> {
    (fmt != Fmt::default()).then_some(Formatting {
        bold: fmt.bold,
        italic: fmt.italic,
        underline: fmt.underline,
        strikethrough: fmt.strike,
        script: match fmt.script {
            1 => Script::Sub,
            2 => Script::Super,
            _ => Script::Baseline,
        },
    })
}

/// `_normalize_odf_text_runs`: merge same-format/same-link neighbours and
/// trim the paragraph's two ends (`trim_run_edges`). A hyperlink boundary is
/// not special under the whitespace contract (docling#3891): the boundary
/// space stays in whichever run owns it, and the serializer places it
/// outside the link markup.
fn normalize_runs(runs: Vec<Run>) -> Vec<Run> {
    let mut merged: Vec<Run> = Vec::new();
    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.fmt == run.fmt && last.href == run.href && !last.formula && !run.formula {
                last.text.push_str(&run.text);
                continue;
            }
        }
        merged.push(run);
    }
    docling_core::inline::trim_run_edges(merged, |r| r.text.as_str(), |r, t| r.text = t, |_| true)
}

/// A run's item: a `formula` for an embedded LibreOffice Math formula
/// (#1386) — the DOCX tree's item for an inline `oMath` — else a `label`
/// text with the run's formatting and link.
fn run_kind(run: &Run, label: &str) -> TreeKind {
    if run.formula {
        text_kind("formula", &run.text, None, None)
    } else {
        text_kind(
            label,
            &run.text,
            formatting_of(run.fmt),
            run.href.as_deref(),
        )
    }
}

/// `_odf_text_from_runs`.
fn text_from_runs(runs: &[Run]) -> String {
    runs.iter()
        .map(|r| r.text.as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

/// `_odf_text_runs(element)`, normalized.
fn runs_of(el: XmlNode, styles: &Styles) -> Vec<Run> {
    let mut runs = Vec::new();
    collect_runs(el, styles, paragraph_fmt(el, styles), &mut runs);
    normalize_runs(runs)
}

/// `_clean_odf_text_lines`: stripped, non-blank lines.
fn clean_lines_vec(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// `_odf_image_href` on a `<draw:image>`.
fn image_href<'a>(img: XmlNode<'a, '_>) -> Option<&'a str> {
    attr(img, "href")
}

/// `_strip_odf_image_reference_text`: LibreOffice writes `(Pictures/x.png)`
/// placeholders into a paragraph's text for its anchored images.
fn strip_image_refs(text: &str, images: &[XmlNode]) -> String {
    let mut remaining = text.to_string();
    for img in images {
        if let Some(href) = image_href(*img) {
            let href = href.trim();
            for r in [href, href.strip_prefix("./").unwrap_or(href)] {
                remaining = remaining.replace(&format!("({r})"), "");
            }
        }
    }
    remaining
}

/// A table's cell positions: the anchor cell at each grid position it
/// starts (repeats expanded), and the covered positions.
struct Grid<'a, 'i> {
    anchors: HashMap<(usize, usize), XmlNode<'a, 'i>>,
    covered: HashSet<(usize, usize)>,
}

/// Expand a table's rows/cells with their `number-*-repeated` counts —
/// odfdo's `traverse()`. Without `within`, only cells with content (and the
/// covered positions) are recorded — enough for the data bounds — and an
/// empty repeated stretch (a sheet padded to a million blank rows) only
/// advances the index; with `within` bounds every anchor inside them is
/// recorded, empty ones included, as docling records a `TableCell` for each.
/// A repetition expands to the copies `repeats` keeps — the workbook's
/// repeat budget (#1172), as the flat spreadsheet walk reads it.
///
/// `rows` is the table's [`row_index`]: a region below other rows starts at
/// its own first row (#1584) — every region of a sheet re-read the sheet
/// from its top, so a sheet of N small tables cost N² rows.
fn grid_of<'a, 'i>(
    table: XmlNode<'a, 'i>,
    within: Option<(usize, usize, usize, usize)>,
    repeats: &Repeats,
    rows: &[(usize, roxmltree::NodeId)],
) -> Grid<'a, 'i> {
    let mut anchors = HashMap::new();
    let mut covered = HashSet::new();
    let inside = |r: usize, c: usize| {
        within.is_none_or(|(r0, r1, c0, c1)| (r0..=r1).contains(&r) && (c0..=c1).contains(&c))
    };
    // The last row starting at or before the region's first: it may repeat
    // into the region.
    let from = within.map_or(0, |(r0, ..)| {
        rows.partition_point(|&(s, _)| s <= r0).saturating_sub(1)
    });
    let doc = table.document();
    for &(r, id) in &rows[from..] {
        let Some(row) = doc.get_node(id) else {
            continue;
        };
        let rrep = repeats.get(row, "number-rows-repeated");
        if let Some((_, r1, _, _)) = within {
            if r > r1 {
                break;
            }
        }
        let mut c = 0usize;
        let mut row_cells: Vec<(usize, XmlNode, bool)> = Vec::new();
        for cell in row
            .children()
            .filter(|n| n.has_tag_name("table-cell") || n.has_tag_name("covered-table-cell"))
        {
            let crep = repeats.get(cell, "number-columns-repeated");
            let is_covered = cell.has_tag_name("covered-table-cell");
            if is_covered || within.is_some() || cell_has_content(cell) {
                for k in 0..crep {
                    row_cells.push((c + k, cell, is_covered));
                }
            }
            c += crep;
        }
        if !row_cells.is_empty() {
            for k in 0..rrep {
                for (cc, cell, is_covered) in &row_cells {
                    if !inside(r + k, *cc) {
                        continue;
                    }
                    if *is_covered {
                        covered.insert((r + k, *cc));
                    } else {
                        anchors.insert((r + k, *cc), *cell);
                    }
                }
            }
        }
    }
    Grid { anchors, covered }
}

/// A table's own rows in document order (not a nested table's), each with
/// the grid row it starts at under `repeats` — what [`grid_of`] reads.
fn row_index(table: XmlNode, repeats: &Repeats) -> Vec<(usize, roxmltree::NodeId)> {
    let mut r = 0usize;
    table
        .descendants()
        .filter(|n| {
            n.has_tag_name("table-row")
                && n.ancestors().find(|a| a.has_tag_name("table")) == Some(table)
        })
        .map(|row| {
            let start = r;
            r += repeats.get(row, "number-rows-repeated");
            (start, row.id())
        })
        .collect()
}

fn span(cell: XmlNode, name: &str) -> usize {
    attr(cell, name)
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1)
}

/// `_odf_cell_has_content`: text or an image.
fn cell_has_content(cell: XmlNode) -> bool {
    !cell_text(cell).is_empty() || cell_has_image(cell)
}

/// `_odf_cell_text`: a rich cell's child lines (image placeholders
/// stripped); else the cell's child lines — the text the application
/// displays, a rounded number, a percentage, a currency or date format
/// (docling#5232, #1171) — then, for a cell storing no text, its typed
/// value as `str(cell.value)` ([`super::odf::typed_value_text`]);
/// otherwise nothing.
fn cell_text(cell: XmlNode) -> String {
    let lines: Vec<String> = cell
        .children()
        // The cell's comment is not the cell's text (in a text document
        // upstream has detached it by now, `_detach_annotations`; in a
        // spreadsheet see [`build_spreadsheet`]).
        .filter(|c| c.is_element() && !c.has_tag_name("annotation"))
        .flat_map(element_text_lines)
        .collect();
    let child_text = lines.join("\n");
    if rich_content(cell) {
        let images: Vec<XmlNode> = cell
            .descendants()
            .filter(|n| n.has_tag_name("image"))
            .collect();
        return strip_image_refs(&child_text, &images);
    }
    if !child_text.is_empty() {
        return child_text;
    }
    if let Some(value) = super::odf::typed_value_text(cell) {
        return value;
    }
    if cell.children().any(|c| c.is_element()) {
        return String::new();
    }
    clean_lines_vec(&para_plain_text(cell)).join("\n")
}

/// `_odf_cell_has_rich_content` without the style table: the structural
/// signals (image, list, header, nested table, several paragraphs, or any
/// paragraph in an untyped cell).
fn rich_content(cell: XmlNode) -> bool {
    if cell_has_image(cell) || super::odf::cell_has_text_box(cell) {
        return true;
    }
    let mut paragraphs = 0;
    for child in cell.children().filter(XmlNode::is_element) {
        match child.tag_name().name() {
            n if is_list_tag(n) => {
                if !element_text_lines(child).is_empty() {
                    return true;
                }
            }
            "h" if !clean_lines_vec(&para_plain_text(child)).is_empty() => return true,
            "table" => return true,
            "p" if !clean_lines_vec(&para_plain_text(child)).is_empty() => paragraphs += 1,
            _ => {}
        }
    }
    paragraphs > 1 || (attr(cell, "value-type").is_none() && paragraphs > 0)
}

/// `_odf_element_text_lines`.
fn element_text_lines(el: XmlNode) -> Vec<String> {
    match el.tag_name().name() {
        n if is_list_tag(n) => list_items(el).flat_map(element_text_lines).collect(),
        "list-item" | "list-header" => {
            let lines: Vec<String> = el
                .children()
                .filter(XmlNode::is_element)
                .flat_map(element_text_lines)
                .collect();
            if lines.is_empty() {
                clean_lines_vec(&para_plain_text(el))
            } else {
                lines
            }
        }
        // The boxes it anchors come after it (#1515).
        "p" | "h" => {
            let mut lines = clean_lines_vec(&para_plain_text(el));
            for tb in text_boxes(el) {
                lines.extend(box_blocks(tb).flat_map(element_text_lines));
            }
            lines
        }
        _ => {
            let lines: Vec<String> = el
                .children()
                .filter(XmlNode::is_element)
                .flat_map(element_text_lines)
                .collect();
            if lines.is_empty() {
                clean_lines_vec(&para_plain_text(el))
            } else {
                lines
            }
        }
    }
}

/// `_find_true_data_bounds`: the smallest rectangle holding every cell with
/// content, every covered position and every span's extent; `(0, 0, 0, 0)`
/// for an empty table.
fn data_bounds(grid: &Grid) -> (usize, usize, usize, usize) {
    let mut bounds: Option<(usize, usize, usize, usize)> = None;
    let mut extend = |r0: usize, r1: usize, c0: usize, c1: usize| {
        bounds = Some(match bounds {
            None => (r0, r1, c0, c1),
            Some((a, b, c, d)) => (a.min(r0), b.max(r1), c.min(c0), d.max(c1)),
        });
    };
    for (&(r, c), cell) in &grid.anchors {
        extend(r, r, c, c);
        let (rs, cs) = (
            span(*cell, "number-rows-spanned"),
            span(*cell, "number-columns-spanned"),
        );
        if rs > 1 || cs > 1 {
            extend(r, r + rs - 1, c, c + cs - 1);
        }
    }
    for &(r, c) in &grid.covered {
        extend(r, r, c, c);
    }
    bounds.unwrap_or((0, 0, 0, 0))
}

/// The rows and columns a text document's table declares, its empty ones
/// included (#1553): the column of a form left to fill in is part of the
/// table, where docling cuts every table to its cells with content. (A
/// slide's is still cut: Impress pads a new table with rows nobody filled.)
/// `None` for no cells, or a grid past the repeat budget (#1172) — a sheet's
/// padding, not a form.
fn declared_bounds(table: XmlNode) -> Option<(usize, usize)> {
    let (mut height, mut width, mut total) = (0usize, 0usize, 0usize);
    for row in table.descendants().filter(|n| {
        n.has_tag_name("table-row")
            && n.ancestors().find(|a| a.has_tag_name("table")) == Some(table)
    }) {
        let copies = super::odf::repeat(row, "number-rows-repeated");
        let cells = row
            .children()
            .filter(|n| n.has_tag_name("table-cell") || n.has_tag_name("covered-table-cell"))
            .map(|c| super::odf::repeat(c, "number-columns-repeated"))
            .fold(0usize, usize::saturating_add);
        height = height.saturating_add(copies);
        width = width.max(cells);
        total = total.saturating_add(copies.saturating_mul(cells));
    }
    let area = height.saturating_mul(width).max(total);
    (area > 0 && area <= max_repeated_cells()).then_some((height, width))
}

impl<'s> Walker<'s> {
    fn new(styles: &'s Styles) -> Self {
        Walker {
            tree: ItemTree {
                // The runs keep their boundary whitespace (schema 1.11.0, #997).
                inline_whitespace: true,
                ..ItemTree::default()
            },
            styles,
            tables: 0,
            note_calls: Vec::new(),
            annotations: Vec::new(),
            threads: Vec::new(),
            repeat_budget: max_repeated_cells(),
            sheet_repeats: None,
            sheet_rows: None,
            sheet: None,
            notices: Vec::new(),
            numbers: Vec::new(),
            numbers_by_style: HashMap::new(),
            numbers_by_id: HashMap::new(),
            in_slide_frame: false,
            whole_tables: false,
        }
    }

    /// `_OdfComments.attach` (#829): the threads anchored on one of the
    /// `anchors` elements get their `comment_section` group under `holder`.
    fn attach_comments(
        &mut self,
        anchors: impl Iterator<Item = roxmltree::NodeId>,
        holder: Option<usize>,
    ) {
        let anchors: Vec<roxmltree::NodeId> = anchors.collect();
        if anchors.is_empty() {
            return;
        }
        for t in 0..self.threads.len() {
            let thread = &self.threads[t];
            if !thread.attached && thread.anchor.is_some_and(|a| anchors.contains(&a)) {
                self.attach_thread(t, holder);
            }
        }
    }

    /// `_detach_annotations` (docling#4436, #829): the comments and their
    /// threads, attached as `comment_section` groups right after the item
    /// holding each thread's first comment is created.
    fn detach_annotations(&mut self, annotations: &[Annotation]) {
        self.annotations = annotations.to_vec();
        self.threads = comment_threads(annotations)
            .into_iter()
            .map(|comments| CommentThread {
                anchor: annotations[comments[0]].anchor,
                comments,
                attached: false,
            })
            .collect();
    }

    /// `attach_rest`: a thread whose anchor made no item — an empty
    /// paragraph, a plain table cell's — goes under the root, last.
    fn attach_rest(&mut self) {
        for t in 0..self.threads.len() {
            if !self.threads[t].attached {
                self.attach_thread(t, None);
            }
        }
    }

    /// `_OdfComments._add_group`: a notes-layer `comment_section` group named
    /// `comment-{thread}` under `holder` (the root without one), one `text`
    /// per comment of the thread, and — when the holder is a document item —
    /// the group's ref in the holder's `comments`.
    ///
    /// A deliberate divergence (#1602): a paragraph with mixed formatting is
    /// an `inline` group, and upstream hangs the thread under it, where the
    /// Markdown and text writers, which read only an inline group's runs,
    /// lose it, and the HTML writer runs it into the sentence
    /// (`euros.[author: …]: Check this figure`). Here the group goes beside
    /// the inline group, under its parent, and each run refers to it — the
    /// DOCX backend's shape for a comment on a mixed paragraph.
    fn attach_thread(&mut self, t: usize, holder: Option<usize>) {
        self.threads[t].attached = true;
        let inline = holder.filter(|&h| {
            matches!(&self.tree.items[h].kind, TreeKind::Group { label, .. } if label == "inline")
        });
        let parent = match inline {
            Some(h) => self.tree.items[h].parent,
            None => holder,
        };
        let comments = self.threads[t].comments.clone();
        let group = self.add_comment_group(parent, &format!("comment-{}", t + 1), &comments);
        if let Some(h) = inline {
            let runs: Vec<usize> = (h + 1..group)
                .filter(|&i| {
                    let item = &self.tree.items[i];
                    item.parent == Some(h)
                        && !item.deleted
                        && !matches!(item.kind, TreeKind::Group { .. })
                })
                .collect();
            for r in runs {
                self.tree.items[r].comments.push(group);
            }
        } else if let Some(h) = holder {
            if !matches!(self.tree.items[h].kind, TreeKind::Group { .. }) {
                self.tree.items[h].comments.push(group);
            }
        }
    }

    /// A notes-layer `comment_section` group `name` under `parent`, one
    /// `text` per comment of a thread (`comments`, indices of
    /// [`Walker::annotations`]).
    fn add_comment_group(
        &mut self,
        parent: Option<usize>,
        name: &str,
        comments: &[usize],
    ) -> usize {
        let group = self.tree.add(
            parent,
            Some(ContentLayer::Notes),
            TreeKind::Group {
                label: "comment_section".into(),
                name: name.into(),
            },
        );
        for &c in comments {
            let text = self.annotations[c].text.clone();
            self.tree.add(
                Some(group),
                Some(ContentLayer::Notes),
                TreeKind::Text {
                    label: "text".into(),
                    text,
                    orig: None,
                    formatting: None,
                    hyperlink: None,
                    level: None,
                    list: None,
                },
            );
        }
        group
    }

    /// The item a paragraph-like block made at `parent`'s level since
    /// `first_new`: the last one, a heading over its inline group included
    /// — the comment holder.
    fn block_item(&self, first_new: usize, parent: Option<usize>) -> Option<usize> {
        (first_new..self.tree.items.len())
            .rev()
            .find(|&i| self.tree.items[i].parent == parent && !self.tree.items[i].deleted)
    }

    /// `_add_odf_text_runs`: one run is the item, several an `inline` group of
    /// items each carrying `label`.
    fn add_text_runs(
        &mut self,
        runs: &[Run],
        label: &str,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) -> Option<usize> {
        match runs {
            [] => None,
            [run] => Some(self.tree.add(parent, layer, run_kind(run, label))),
            _ => {
                let group = self.inline_group(parent, layer);
                for run in runs {
                    self.tree.add(Some(group), layer, run_kind(run, label));
                }
                Some(group)
            }
        }
    }

    fn inline_group(&mut self, parent: Option<usize>, layer: Option<ContentLayer>) -> usize {
        self.tree.add(
            parent,
            layer,
            TreeKind::Group {
                label: "inline".into(),
                name: "group".into(),
            },
        )
    }

    /// `_add_odf_rich_block`: a title/heading from runs — one run is the
    /// block itself, several an empty block over an `inline` group of `text`
    /// runs. `block` builds the kind from (text, formatting, hyperlink).
    fn add_rich_block(
        &mut self,
        runs: &[Run],
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        block: impl Fn(&str, Option<Formatting>, Option<&str>) -> TreeKind,
    ) {
        match runs {
            [] => {}
            [run] => {
                self.tree.add(
                    parent,
                    layer,
                    block(&run.text, formatting_of(run.fmt), run.href.as_deref()),
                );
            }
            _ => {
                let item = self.tree.add(parent, layer, block("", None, None));
                let group = self.inline_group(Some(item), layer);
                for run in runs {
                    self.tree.add(Some(group), layer, run_kind(run, "text"));
                }
            }
        }
    }

    /// `_add_odf_heading`.
    fn add_heading(&mut self, el: XmlNode, parent: Option<usize>, layer: Option<ContentLayer>) {
        let level = attr(el, "outline-level")
            .or_else(|| attr(el, "level"))
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(1)
            .max(1) as u8;
        let runs = runs_of(el, self.styles);
        self.add_rich_block(&runs, parent, layer, |text, f, h| TreeKind::Text {
            label: "section_header".into(),
            text: text.into(),
            orig: None,
            formatting: f,
            hyperlink: h.map(str::to_string),
            level: Some(level),
            list: None,
        });
    }

    /// `_add_odf_charts`: every `<draw:frame>` under (or being) `el` that
    /// embeds a chart object becomes a classified picture with its data.
    fn add_charts(
        &mut self,
        el: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) -> usize {
        let mut frames: Vec<XmlNode> = Vec::new();
        if el.has_tag_name("frame") {
            frames.push(el);
        }
        // A frame inside a text box is the box's own block (#831).
        frames.extend(
            el.descendants()
                .filter(|n| n.has_tag_name("frame") && *n != el && !in_text_box(*n, el)),
        );
        let mut count = 0;
        for frame in frames {
            let Some(obj) = frame.children().find(|c| c.has_tag_name("object")) else {
                continue;
            };
            let name = attr(obj, "href").unwrap_or("").trim_start_matches("./");
            let info = self
                .styles
                .charts
                .get(name)
                .cloned()
                .or_else(|| inline_chart(obj, self.styles));
            let Some(info) = info else {
                continue;
            };
            // docling#4529: the chart's title is a caption item added before
            // the picture that references it; no title, no caption.
            let caption = info.title.map(|text| {
                self.tree.add(
                    parent,
                    layer,
                    TreeKind::Text {
                        label: "caption".into(),
                        text,
                        orig: None,
                        formatting: None,
                        hyperlink: None,
                        level: None,
                        list: None,
                    },
                )
            });
            self.tree.add(
                parent,
                layer,
                TreeKind::Picture {
                    captions: caption.into_iter().collect(),
                    image: None,
                    extra_classes: Vec::new(),
                    classification: Some(info.kind),
                    description: None,
                    confidence: None,
                    chart: Some(Box::new(info.table)),
                    dpi: None,
                },
            );
            count += 1;
        }
        count
    }

    /// `_add_odf_images`: a picture per `<draw:image>` PIL can open — an
    /// embedded bitmap part — skipping a chart's `ObjectReplacements/`
    /// preview once the chart itself was emitted. Returns how many were added.
    fn add_images(
        &mut self,
        images: &[XmlNode],
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        skip_object_replacements: bool,
    ) -> usize {
        let mut count = 0;
        for img in images {
            let href = image_href(*img).unwrap_or("");
            if skip_object_replacements
                && href
                    .trim_start_matches("./")
                    .starts_with("ObjectReplacements/")
            {
                continue;
            }
            let image = match self.image_payload(*img, href) {
                Some(image) => Some(image),
                // A metafile that did not render (no `metafile` feature, a
                // record the renderer lacks) keeps its place (#1601), as the
                // flat walk's picture does.
                None if super::odf::is_metafile_href(href)
                    && image_can_be_bitmap(*img, href)
                    && self.styles.has_part(href) =>
                {
                    None
                }
                None => continue,
            };
            // The frame's alt text and displayed size (#834).
            self.tree.add(
                parent,
                layer,
                TreeKind::Picture {
                    captions: Vec::new(),
                    image: super::odf::with_frame_display(image, *img).map(Box::new),
                    extra_classes: Vec::new(),
                    classification: None,
                    description: super::odf::frame_alt(*img).map(PictureDescription::alt_text),
                    confidence: None,
                    chart: None,
                    dpi: None,
                },
            );
            count += 1;
        }
        count
    }

    /// The charts and pictures a heading or a list item's paragraph anchors
    /// (#1544): docling reads a plain paragraph's alone and drops these
    /// (docling#6214); placed as its open fix does (docling#6219), in the
    /// item, and after the heading.
    fn add_block_pictures(
        &mut self,
        el: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) {
        if self.in_slide_frame {
            return;
        }
        let charts = self.add_charts(el, parent, layer);
        let images: Vec<XmlNode> = el
            .descendants()
            .filter(|n| n.has_tag_name("image") && !in_text_box(*n, el))
            .collect();
        self.add_images(&images, parent, layer, charts > 0);
    }

    /// `_image_ref_from_odf_image`: the decoded embedded part, when the
    /// reference can be a bitmap and the package holds it.
    fn image_payload(&self, img: XmlNode, href: &str) -> Option<PictureImage> {
        if !image_can_be_bitmap(img, href) {
            return None;
        }
        self.styles
            .images
            .get(super::odf::image_part_name(href))
            .cloned()
    }

    /// `_add_odf_paragraph`.
    fn add_paragraph(&mut self, el: XmlNode, parent: Option<usize>, layer: Option<ContentLayer>) {
        let chart_count = self.add_charts(el, parent, layer);
        let images: Vec<XmlNode> = el
            .descendants()
            .filter(|n| n.has_tag_name("image") && !in_text_box(*n, el))
            .collect();
        let image_count = self.add_images(&images, parent, layer, chart_count > 0);
        // #1382: the paragraph's drawings, after its pictures.
        self.add_drawings(|| OdfDrawings::find(el, true), parent, layer);
        let mut runs = runs_of(el, self.styles);
        let mut text = text_from_runs(&runs);
        if !images.is_empty() {
            let stripped = strip_image_refs(&text, &images).trim().to_string();
            if stripped != text {
                runs = if stripped.is_empty() {
                    Vec::new()
                } else {
                    vec![Run {
                        text: stripped.clone(),
                        fmt: Fmt::default(),
                        href: None,
                        formula: false,
                    }]
                };
                text = stripped;
            }
        }
        if image_count > 0 && strip_image_refs(&text, &images).trim().is_empty() {
            return;
        }
        if chart_count > 0 && (text.contains("ObjectReplacements") || text.is_empty()) {
            return;
        }
        // A paragraph of formulas alone is one `formula` item each (#1386),
        // as a DOCX paragraph holding only `oMath`.
        if let Some(formulas) = super::odf::standalone_formulas(&runs) {
            for latex in formulas {
                self.tree
                    .add(parent, layer, text_kind("formula", &latex, None, None));
            }
            return;
        }
        let names = paragraph_style_names(self.styles, attr(el, "style-name"));
        if names.iter().any(|n| n == "Title") {
            self.add_rich_block(&runs, parent, layer, |t, f, h| text_kind("title", t, f, h));
        } else if names.iter().any(|n| n == "Subtitle") {
            self.add_rich_block(&runs, parent, layer, |t, f, h| TreeKind::Text {
                label: "section_header".into(),
                text: t.into(),
                orig: None,
                formatting: f,
                hyperlink: h.map(str::to_string),
                level: Some(1),
                list: None,
            });
        } else {
            self.add_text_runs(&runs, "text", parent, layer);
        }
    }

    /// `_add_odf_children`: sibling blocks, a list continuing the previous
    /// sibling list's numbering when it opens with an empty nested item.
    fn add_children<'a, 'i: 'a>(
        &mut self,
        els: impl Iterator<Item = XmlNode<'a, 'i>>,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) {
        let mut prev: Option<ListState> = None;
        let mut style_run: Option<StyleListGroup> = None;
        for el in els {
            if is_list_tag(el.tag_name().name()) {
                style_run = None;
                prev = self.add_list(el, parent, layer, false, 1, prev, None);
            } else if let Some((style, level)) = el
                .has_tag_name("p")
                .then(|| paragraph_list_style(self.styles, attr(el, "style-name")))
                .flatten()
            {
                prev = None;
                self.add_style_list_paragraph(el, style, level, parent, layer, &mut style_run);
            } else {
                prev = None;
                style_run = None;
                self.add_child(el, parent, layer);
            }
        }
    }

    /// A `<text:p>` numbered through its paragraph style (#826): an item of
    /// the `list` group the run of such paragraphs shares — a new group when
    /// the list style changes — with the marker `add_list` would give it.
    fn add_style_list_paragraph(
        &mut self,
        el: XmlNode,
        style: String,
        level: i64,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        run: &mut Option<StyleListGroup>,
    ) {
        let runs = runs_of(el, self.styles);
        let text = text_from_runs(&runs);
        if text.is_empty() {
            self.add_block_pictures(el, parent, layer);
            self.add_text_boxes(el, parent, layer);
            return;
        }
        if run.as_ref().is_none_or(|r| r.style != style) {
            let lv = super::odf::list_level(self.styles, Some(&style), level);
            let group = self.tree.add(
                parent,
                layer,
                TreeKind::Group {
                    label: "list".into(),
                    name: "list".into(),
                },
            );
            *run = Some(StyleListGroup {
                style,
                group,
                enumerated: lv.is_some_and(|l| l.numbered),
                counter: lv.map_or(0, |l| l.start - 1),
                level: lv.cloned(),
            });
        }
        let Some(r) = run.as_mut() else {
            return;
        };
        r.counter += 1;
        let marker = if r.enumerated {
            odf_marker(r.counter, r.level.as_ref())
        } else {
            String::new()
        };
        let meta = ListMeta {
            enumerated: r.enumerated,
            marker,
        };
        let group = r.group;
        let first_new = self.tree.items.len();
        let item = self.add_list_item(group, layer, &runs, &text, meta);
        self.anchor_notes(el, first_new);
        self.attach_comments(std::iter::once(el.id()), Some(item));
        self.add_block_pictures(el, Some(item), layer);
        self.add_text_boxes(el, parent, layer);
    }

    /// The text boxes `el` anchors (#831), each a `textbox` section group of
    /// its blocks after the anchoring item — the DOCX backend's
    /// `_handle_textbox_content` shape.
    fn add_text_boxes(&mut self, el: XmlNode, parent: Option<usize>, layer: Option<ContentLayer>) {
        for tb in text_boxes(el) {
            let group = self.tree.add(
                parent,
                layer,
                TreeKind::Group {
                    label: "section".into(),
                    name: "textbox".into(),
                },
            );
            self.add_children(box_blocks(tb), Some(group), layer);
        }
    }

    /// The text boxes a list item's own paragraphs anchor.
    fn add_item_boxes(
        &mut self,
        item: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) {
        for p in item.children().filter(|c| c.has_tag_name("p")) {
            self.add_text_boxes(p, parent, layer);
        }
    }

    /// The `<text:note>` calls in `el` (a paragraph, heading or list item
    /// whose items were created from `first_new` on), placed in those items
    /// ([`ItemTree::place_note_calls`], #538).
    fn anchor_notes(&mut self, el: XmlNode, first_new: usize) {
        if !el.descendants().any(|n| n.has_tag_name("note")) {
            return;
        }
        let (text, calls) = super::odf::note_calls(el);
        let offsets: Vec<usize> = calls.iter().map(|c| c.0).collect();
        let placed = self.tree.place_note_calls(first_new, &text, &offsets);
        for ((_, note), place) in calls.into_iter().zip(placed) {
            if let Some((item, offset)) = place {
                self.note_calls.push((item, offset, note));
            }
        }
    }

    /// `_add_odf_child`.
    fn add_child(&mut self, el: XmlNode, parent: Option<usize>, layer: Option<ContentLayer>) {
        let first_new = self.tree.items.len();
        // docling#5497: a hidden paragraph or heading goes to the invisible
        // layer (hidden spans and the hidden paragraphs of list items, cells
        // and notes were cut from the part before the walk).
        let layer = if super::odf::hides_text(self.styles, el) {
            Some(ContentLayer::Invisible)
        } else {
            layer
        };
        match el.tag_name().name() {
            "h" => {
                self.add_heading(el, parent, layer);
                self.anchor_notes(el, first_new);
                let holder = self.block_item(first_new, parent);
                self.attach_comments(std::iter::once(el.id()), holder);
                self.add_block_pictures(el, parent, layer);
                self.add_text_boxes(el, parent, layer);
            }
            "p" => {
                self.add_paragraph(el, parent, layer);
                self.anchor_notes(el, first_new);
                // A comment on a paragraph that made no item (an empty one)
                // waits for `attach_rest`, as upstream's does.
                if let Some(holder) = self.block_item(first_new, parent) {
                    self.attach_comments(std::iter::once(el.id()), Some(holder));
                }
                self.add_text_boxes(el, parent, layer);
            }
            n if is_list_tag(n) => {
                self.add_list(el, parent, layer, false, 1, None, None);
            }
            "table" => {
                self.add_table(el, parent, layer, None, None);
            }
            n if is_transparent_container(n) => {
                // A section or an index (#823, docling#4750) is transparent;
                // a hidden one's content goes to the invisible layer (#753,
                // docling#4860).
                let layer = if section_is_hidden(el) {
                    Some(ContentLayer::Invisible)
                } else {
                    layer
                };
                self.add_children(el.children().filter(XmlNode::is_element), parent, layer)
            }
            "frame" => {
                let charts = self.add_charts(el, parent, layer);
                let images: Vec<XmlNode> = el
                    .descendants()
                    .filter(|n| n.has_tag_name("image") && !in_text_box(*n, el))
                    .collect();
                self.add_images(&images, parent, layer, charts > 0);
                self.add_text_boxes(el, parent, layer);
            }
            _ => {
                // #1382: a drawing anchored to the page, among the blocks.
                self.add_drawings(
                    || OdfDrawings::starting_at(el).into_iter().collect(),
                    parent,
                    layer,
                );
                // Any other element with images (a `draw:custom-shape`, …).
                let images: Vec<XmlNode> = el
                    .descendants()
                    .filter(|n| n.has_tag_name("image"))
                    .filter(|n| !is_text_box(el) && !in_text_box(*n, el))
                    .collect();
                self.add_images(&images, parent, layer, false);
                // …and with text (#1515).
                if super::odf_drawing::is_drawing(el) {
                    self.add_text_boxes(el, parent, layer);
                }
            }
        }
    }

    /// #1382 (`render_drawings`): each drawing `find` finds, its SVG
    /// picture then the flowchart its connectors describe as a code item,
    /// as the flat walk's `emit_drawings`. Nothing (and no search) without
    /// the option.
    fn add_drawings<'a, 'i: 'a>(
        &mut self,
        find: impl FnOnce() -> Vec<Vec<XmlNode<'a, 'i>>>,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
    ) {
        let Some(context) = &self.styles.drawings else {
            return;
        };
        for drawn in find().iter().filter_map(|d| context.draw(d)) {
            self.tree.add(
                parent,
                layer,
                TreeKind::Picture {
                    captions: Vec::new(),
                    image: Some(Box::new(drawn.image)),
                    extra_classes: Vec::new(),
                    classification: None,
                    description: None,
                    confidence: None,
                    chart: None,
                    dpi: None,
                },
            );
            if let Some((language, text)) = drawn.diagram {
                self.tree.add(
                    parent,
                    layer,
                    TreeKind::Code {
                        text,
                        orig: None,
                        language: Some(language),
                        formatting: None,
                        hyperlink: None,
                        captions: Vec::new(),
                    },
                );
            }
        }
    }

    /// `_odf_list_item_text_runs` (`flatten_nested_text=False`): the item's
    /// direct paragraphs' runs; without any, and without a nested list, the
    /// item's whole text as one run.
    fn item_runs(&self, item: XmlNode) -> Vec<Run> {
        let mut runs = Vec::new();
        let mut has_nested = false;
        for child in item.children().filter(XmlNode::is_element) {
            match child.tag_name().name() {
                n if is_list_tag(n) => has_nested = true,
                "p" => collect_runs(
                    child,
                    self.styles,
                    paragraph_fmt(child, self.styles),
                    &mut runs,
                ),
                _ => {}
            }
        }
        let mut runs = normalize_runs(runs);
        if runs.is_empty() && !has_nested && item_headings(item).next().is_none() {
            let text = text_from_runs(&runs_of(item, self.styles));
            if !text.is_empty() {
                runs.push(Run {
                    text,
                    fmt: Fmt::default(),
                    href: None,
                    formula: false,
                });
            }
        }
        runs
    }

    /// One `list_item` of `group`: a single run is the item itself, several
    /// an empty item over an `inline` group of `text` runs — and of
    /// `formula` items, a lone formula included (#1386); `text` is the
    /// fallback for an item without runs.
    fn add_list_item(
        &mut self,
        group: usize,
        layer: Option<ContentLayer>,
        runs: &[Run],
        text: &str,
        meta: ListMeta,
    ) -> usize {
        if runs.len() <= 1 && !runs.iter().any(|r| r.formula) {
            let (t, f, h) = match runs.first() {
                Some(r) => (r.text.clone(), formatting_of(r.fmt), r.href.clone()),
                None => (text.to_string(), None, None),
            };
            self.tree.add(
                Some(group),
                layer,
                TreeKind::Text {
                    label: "list_item".into(),
                    text: t,
                    orig: None,
                    formatting: f,
                    hyperlink: h,
                    level: None,
                    list: Some(meta),
                },
            )
        } else {
            let id = self.tree.add(
                Some(group),
                layer,
                TreeKind::Text {
                    label: "list_item".into(),
                    text: String::new(),
                    orig: None,
                    formatting: None,
                    hyperlink: None,
                    level: None,
                    list: Some(meta),
                },
            );
            let inline = self.inline_group(Some(id), layer);
            for run in runs {
                self.tree.add(Some(inline), layer, run_kind(run, "text"));
            }
            id
        }
    }

    /// A list item's `<text:h>` children (#827) as headings under `parent`.
    /// With the list's `group` among `parent`'s children already, a heading
    /// met before the list's first item stands before the group, where the
    /// document has it — appended, it read after the items that follow it.
    fn add_item_headings(
        &mut self,
        item: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        group: Option<usize>,
    ) {
        for h in item_headings(item) {
            let first_new = self.tree.items.len();
            let before = match parent {
                Some(p) => self.tree.items[p].children.len(),
                None => self.tree.body.len(),
            };
            self.add_heading(h, parent, layer);
            self.anchor_notes(h, first_new);
            self.add_block_pictures(h, parent, layer);
            let Some(group) = group.filter(|&g| self.tree.items[g].children.is_empty()) else {
                continue;
            };
            let list = match parent {
                Some(p) => &mut self.tree.items[p].children,
                None => &mut self.tree.body,
            };
            if let Some(at) = list[..before.min(list.len())]
                .iter()
                .rposition(|&c| c == group)
            {
                let moved: Vec<usize> = list.drain(before..).collect();
                list.splice(at..at, moved);
            }
        }
    }

    /// The numbers a top-level list counts in — an index into
    /// [`Self::numbers`] — and whether it goes on with an earlier list's
    /// (#1553): the one `text:continue-list` names, else, under
    /// `text:continue-numbering`, the last of its style. The standard lets it
    /// continue the list just before it alone; Word marks every paragraph's
    /// list so and counts per style, whatever stands in between. docling
    /// ignores both attributes. `adjacent`: the numbers of the list
    /// before it, when [`list_starts_with_empty_nested`] joins the two.
    fn list_numbers(&mut self, list: XmlNode, adjacent: Option<usize>) -> (usize, bool) {
        let style = attr(list, "style-name").unwrap_or("");
        let continued = attr(list, "continue-list")
            .and_then(|id| self.numbers_by_id.get(id))
            .or_else(|| {
                (attr(list, "continue-numbering") == Some("true"))
                    .then(|| self.numbers_by_style.get(style))
                    .flatten()
            })
            .copied();
        let ix = continued.or(adjacent).unwrap_or_else(|| {
            self.numbers.push(Vec::new());
            self.numbers.len() - 1
        });
        self.numbers_by_style.insert(style.to_string(), ix);
        if let Some(id) = attr(list, "id") {
            self.numbers_by_id.insert(id.to_string(), ix);
        }
        (ix, continued.is_some())
    }

    /// `_add_odf_list`. `numbers`: a nested list's, from the list around it
    /// ([`Self::list_numbers`]).
    #[allow(clippy::too_many_arguments)]
    fn add_list(
        &mut self,
        list: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        enumerated: bool,
        level: i64,
        continued: Option<ListState>,
        numbers: Option<(usize, bool)>,
    ) -> Option<ListState> {
        let styles = self.styles;
        if !list_has_renderable(list, styles) {
            // No item, but maybe boxes (#1515).
            self.add_text_boxes(list, parent, layer);
            return None;
        }
        let style_enum = level_is_enumerated(styles, list, level, enumerated);
        let should_continue = continued.is_some_and(|c| c.last_item.is_some())
            && list_starts_with_empty_nested(list, styles);
        let numbers = numbers.unwrap_or_else(|| {
            let adjacent = continued.filter(|_| should_continue).map(|c| c.numbers);
            self.list_numbers(list, adjacent)
        });
        let (ix, resumes) = numbers;
        let depth = usize::try_from(level).unwrap_or(1).max(1);
        if !should_continue && !list_has_direct_text(list, styles) {
            for item in list_items(list) {
                let (_, nested) = odf_item_content(item, styles);
                self.add_item_headings(item, parent, layer, None);
                self.add_item_boxes(item, parent, layer);
                for n in nested {
                    self.add_list(n, parent, layer, style_enum, level + 1, None, Some(numbers));
                }
            }
            return None;
        }
        let (group, current_enum, mut counter, mut previous) = match (should_continue, continued) {
            (true, Some(c)) => (c.group, c.enumerated, c.counter, c.last_item),
            _ => (
                self.tree.add(
                    parent,
                    layer,
                    TreeKind::Group {
                        label: "list".into(),
                        name: "list".into(),
                    },
                ),
                style_enum,
                // An item cuts the numbers of the levels below it, so a
                // nested list resumes only where no item came in between.
                self.numbers[ix]
                    .get(depth - 1)
                    .copied()
                    .filter(|&n| resumes && n > 0)
                    .unwrap_or_else(|| level_start(styles, list, level) - 1),
                None,
            ),
        };
        if !resumes && !should_continue {
            self.numbers[ix].truncate(depth - 1);
        }
        for item in list_items(list) {
            let (text, nested) = odf_item_content(item, styles);
            let has_content = item_has_content(item, styles);
            let (nested, bare): (Vec<XmlNode>, Vec<XmlNode>) = nested
                .into_iter()
                .partition(|n| list_has_renderable(*n, styles));
            // The item's headings (#827) are `section_header`s of the list's
            // parent, created before the item.
            self.add_item_headings(item, parent, layer, Some(group));
            if !has_content {
                // Boxes are blocks of the item before, or of the list's
                // parent: the list has no item for them.
                let holder = previous.or(parent);
                self.add_item_boxes(item, holder, layer);
                for n in bare {
                    self.add_text_boxes(n, holder, layer);
                }
                let nested_parent = previous.or(Some(group));
                for n in nested {
                    self.add_list(
                        n,
                        nested_parent,
                        layer,
                        style_enum,
                        level + 1,
                        None,
                        Some(numbers),
                    );
                }
                continue;
            }
            // An item can set its own number — how LibreOffice restarts a
            // list it otherwise marks as continued.
            if let Some(n) = attr(item, "start-value").and_then(|v| v.parse::<u32>().ok()) {
                counter = i64::from(n) - 1;
            }
            counter += 1;
            self.numbers[ix].resize(depth, 0);
            self.numbers[ix][depth - 1] = counter;
            // `_odf_list_marker` with the level's number format and affixes
            // (#835): `a)`, `iii.`, `(3)`.
            let marker = if current_enum {
                odf_marker(counter, list_level(styles, attr(list, "style-name"), level))
            } else {
                String::new()
            };
            let first_new = self.tree.items.len();
            let runs = self.item_runs(item);
            let meta = ListMeta {
                enumerated: current_enum,
                marker,
            };
            let item_id = self.add_list_item(group, layer, &runs, &text, meta);
            self.anchor_notes(item, first_new);
            self.attach_comments(
                item.children()
                    .filter(|c| c.has_tag_name("p"))
                    .map(|c| c.id()),
                Some(item_id),
            );
            for p in item.children().filter(|c| c.has_tag_name("p")) {
                self.add_block_pictures(p, Some(item_id), layer);
            }
            self.add_item_boxes(item, Some(item_id), layer);
            for n in bare {
                self.add_text_boxes(n, Some(item_id), layer);
            }
            previous = Some(item_id);
            for n in nested {
                self.add_list(
                    n,
                    Some(item_id),
                    layer,
                    style_enum,
                    level + 1,
                    None,
                    Some(numbers),
                );
            }
        }
        Some(ListState {
            group,
            last_item: previous,
            enumerated: current_enum,
            counter,
            numbers: ix,
        })
    }

    /// `_add_table_from_odf`: the table over `bounds` (when `None`, the true
    /// data bounds, or a text document's [`declared_bounds`]), created before its cells; a rich cell's content walks
    /// into a `rich_cell_group_{table}_{col}_{row}` group under it.
    fn add_table(
        &mut self,
        table: XmlNode,
        parent: Option<usize>,
        layer: Option<ContentLayer>,
        bounds: Option<(usize, usize, usize, usize)>,
        prov: Option<TreeProv>,
    ) -> Option<usize> {
        // A sheet region reads through its sheet's repetitions; any other
        // table (a text document's, a slide's) through its own (#1172).
        let own;
        let own_rows;
        let mut declared = None;
        let (repeats, rows) = match (&self.sheet_repeats, &self.sheet_rows) {
            (Some(r), Some(rows)) => (r, rows.as_slice()),
            _ => {
                declared = declared_bounds(table).filter(|_| self.whole_tables);
                own = match declared {
                    Some(_) => Repeats::default(),
                    None => fit_repeats(table, &mut max_repeated_cells()).0,
                };
                own_rows = row_index(table, &own);
                (&own, own_rows.as_slice())
            }
        };
        let bounds = bounds.unwrap_or_else(|| {
            let data = data_bounds(&grid_of(table, None, repeats, rows));
            match declared {
                Some((rows, cols)) => (0, data.1.max(rows - 1), 0, data.3.max(cols - 1)),
                None => data,
            }
        });
        let (min_r, max_r, min_c, mut max_c) = bounds;
        // The table's grid is dense; it stays within docling-core's cell cap.
        let height = max_r - min_r + 1;
        let (fit, cut) = dense_table_width(max_c - min_c + 1, height);
        max_c = min_c + fit - 1;
        let grid = grid_of(table, Some((min_r, max_r, min_c, max_c)), repeats, rows);
        if let Some(cut) = cut {
            // A sheet's result says so (#1603): it was only a line on
            // standard error, and the conversion a success.
            match &self.sheet {
                Some((page_no, name)) => self.notices.push(docling_core::Notice::page_incomplete(
                    *page_no,
                    format!("sheet {name:?}: {cut}; the rest was converted"),
                )),
                None => eprintln!("docling: {cut}"),
            }
        }
        let width = max_c - min_c + 1;
        if width == 0 || height == 0 {
            return None;
        }
        self.tables += 1;
        let kind = TreeKind::Table {
            footnotes: Vec::new(),
            table: Box::new(Table {
                rows: vec![vec![String::new(); width]; height],
                cells: Some(Vec::new()),
                ..Table::default()
            }),
            rich_cells: Vec::new(),
            captions: Vec::new(),
        };
        let table_id = match prov {
            Some(p) => self.tree.add_with_prov(parent, layer, kind, p),
            None => self.tree.add(parent, layer, kind),
        };
        let mut cells: Vec<TableCell> = Vec::new();
        let mut rich: Vec<(usize, usize, usize)> = Vec::new();
        let mut positions: Vec<(&(usize, usize), &XmlNode)> = grid
            .anchors
            .iter()
            .filter(|((r, c), _)| (min_r..=max_r).contains(r) && (min_c..=max_c).contains(c))
            .collect();
        positions.sort_by_key(|(pos, _)| **pos);
        for (&(r, c), cell) in positions {
            let (rs, cs) = (
                span(*cell, "number-rows-spanned"),
                span(*cell, "number-columns-spanned"),
            );
            let (ar, ac) = (r - min_r, c - min_c);
            let text = cell_text(*cell);
            if is_rich_cell(*cell, self.styles) {
                // `len(doc.tables) - 1` at this moment: a nested table walked
                // for an earlier rich cell of this table counts.
                let table_ix = self.tables - 1;
                let group = self.tree.add(
                    Some(table_id),
                    layer,
                    TreeKind::Group {
                        label: "unspecified".into(),
                        name: format!("rich_cell_group_{table_ix}_{ac}_{ar}"),
                    },
                );
                for child in cell.children().filter(XmlNode::is_element) {
                    self.add_child(child, Some(group), layer);
                }
                rich.push((ar, ac, group));
            } else {
                // A comment in a plain cell: its group under the table, no
                // back-reference (the cell is no item).
                let anchors: Vec<roxmltree::NodeId> = cell
                    .descendants()
                    .filter(|n| n.has_tag_name("p") || n.has_tag_name("h"))
                    .map(|n| n.id())
                    .collect();
                for t in 0..self.threads.len() {
                    let thread = &self.threads[t];
                    if !thread.attached && thread.anchor.is_some_and(|a| anchors.contains(&a)) {
                        self.threads[t].attached = true;
                        let comments = self.threads[t].comments.clone();
                        self.add_comment_group(
                            Some(table_id),
                            &format!("comment-{}", t + 1),
                            &comments,
                        );
                    }
                }
            }
            cells.push(TableCell {
                text,
                bbox: None,
                start_row: ar,
                start_col: ac,
                row_span: rs,
                col_span: cs,
                column_header: ar == 0,
                row_header: false,
                row_section: false,
            });
        }
        if let TreeKind::Table {
            table, rich_cells, ..
        } = &mut self.tree.items[table_id].kind
        {
            for cell in &cells {
                if let Some(slot) = table
                    .rows
                    .get_mut(cell.start_row)
                    .and_then(|r| r.get_mut(cell.start_col))
                {
                    *slot = cell.text.clone();
                }
            }
            table.cells = Some(cells);
            *rich_cells = rich;
        }
        Some(table_id)
    }

    // ------------------------------------------------------------ presentation

    /// #1616, #1627: what a slide shows that is not written on it, on its
    /// furniture layer after its content, as the DOCX backend has a page's
    /// header and footer — first the text of its master page's shapes
    /// (a text box placed there, or a footer frame's own words), then the
    /// footer and the date the slide names from the presentation's
    /// declarations (Impress's "Header and Footer": `presentation:footer-decl`
    /// / `date-time-decl`, written once in `content.xml`, which a master's
    /// footer frame shows through its `<presentation:footer/>` field). A
    /// deliberate divergence: docling reads a slide's own elements only, so
    /// it has none of them; on the furniture layer the default exports stay
    /// docling's. A master's placeholders (the outline's "Click to add
    /// Text") and its slide number stay out; a date that is the current one
    /// says when the file is opened, not what the slide shows. The slide's
    /// `drawing-page` style can hide each part ([`PageDisplay`]).
    fn add_slide_furniture(
        &mut self,
        page: XmlNode,
        slide: usize,
        masters: &HashMap<String, XmlNode>,
        decls: &SlideDecls,
    ) {
        let display = super::odf::page_display(page, self.styles);
        let master = attr(page, "master-page-name").and_then(|name| masters.get(name));
        if let (Some(master), false) = (master, display.no_backdrop) {
            for el in master.children().filter(XmlNode::is_element) {
                let shown = match attr(el, "class") {
                    None => true,
                    Some("footer") => !display.no_footer,
                    Some("date-time") => !display.no_date_time,
                    Some(_) => false,
                };
                if shown && attr(el, "placeholder") != Some("true") && element_has_text(el) {
                    self.walk_backdrop_element(el, slide);
                }
            }
        }
        let named = [
            ("use-footer-name", &decls.footers, display.no_footer),
            ("use-date-time-name", &decls.dates, display.no_date_time),
        ];
        for (use_attr, decls, hidden) in named {
            // Impress shows them through the master's footer and date
            // frames, which "Hide background objects" hides too.
            if hidden || display.no_backdrop {
                continue;
            }
            let Some(text) = attr(page, use_attr).and_then(|name| decls.get(name)) else {
                continue;
            };
            self.tree.add(
                Some(slide),
                Some(ContentLayer::Furniture),
                text_kind("page_footer", text, None, None),
            );
        }
    }

    /// A shape of a master page with text (#1627), as the slide's own are
    /// walked, on the furniture layer.
    fn walk_backdrop_element(&mut self, el: XmlNode, slide: usize) {
        let layer = Some(ContentLayer::Furniture);
        match el.tag_name().name() {
            "g" => {
                for child in el.children().filter(XmlNode::is_element) {
                    if element_has_text(child) {
                        self.walk_backdrop_element(child, slide);
                    }
                }
            }
            "frame" => {
                let boxes: Vec<XmlNode> = el
                    .descendants()
                    .filter(|n| n.has_tag_name("text-box"))
                    .collect();
                for tb in boxes {
                    self.walk_textbox_children(
                        tb.children().filter(XmlNode::is_element),
                        slide,
                        false,
                        layer,
                    );
                }
            }
            "notes" => {}
            _ => self.walk_textbox_children(
                el.children().filter(XmlNode::is_element),
                slide,
                false,
                layer,
            ),
        }
    }

    /// `_walk_slide`.
    fn walk_slide(&mut self, page: XmlNode, slide: usize) {
        let mut seen_text = false;
        for el in page.children().filter(XmlNode::is_element) {
            let tag = el.tag_name().name();
            if tag == "notes" {
                self.walk_slide_notes(el, slide);
                continue;
            }
            // A comment on the slide (#1598): its thread goes to the notes
            // layer after the slide ([`Walker::add_slide_comments`]).
            if tag == "par" || tag == "annotation" {
                continue;
            }
            let has_text = element_has_text(el);
            let is_title = is_slide_title_element(el, !seen_text);
            if has_text {
                seen_text = true;
            }
            // #1382: a drawing's picture before its shapes' texts.
            self.add_drawings(
                || OdfDrawings::starting_at(el).into_iter().collect(),
                Some(slide),
                None,
            );
            self.walk_slide_element(el, slide, is_title);
        }
    }

    /// A slide's comments (#1598), a deliberate divergence: docling's ODP
    /// reader walks an `<officeooo:annotation>` child of the page as a
    /// shape, so the remark reads as text of the slide (docling#4648) and
    /// its author and date are lost. Here, as the PPTX backend has a slide's
    /// review comments, each thread is a notes-layer `comment_section`
    /// group under the body after the slide, named
    /// `comment-slide{page}-{n}` (`n` from 0 on the slide), holding one
    /// `[author: …, time: …]: text` per comment of the thread.
    fn add_slide_comments(&mut self, page: XmlNode, slide_ix: usize) {
        let comments = super::odf::slide_annotations(page);
        if comments.is_empty() {
            return;
        }
        let threads = comment_threads(&comments);
        self.annotations = comments;
        for (n, thread) in threads.iter().enumerate() {
            self.add_comment_group(None, &format!("comment-slide{}-{n}", slide_ix + 1), thread);
        }
        self.annotations.clear();
    }

    /// `_walk_slide_element` (docling#4747, #1170): a `draw:g` group's
    /// shapes, frames and nested groups are walked like the slide's own
    /// children, never as a title.
    fn walk_slide_element(&mut self, el: XmlNode, slide: usize, is_title: bool) {
        match el.tag_name().name() {
            "g" => {
                for child in el.children().filter(XmlNode::is_element) {
                    self.walk_slide_element(child, slide, false);
                }
            }
            "frame" => self.walk_slide_frame(el, slide, is_title),
            _ => self.walk_textbox_children(
                el.children().filter(XmlNode::is_element),
                slide,
                is_title,
                None,
            ),
        }
    }

    /// `_walk_slide_notes` (#862, docling#4869, 2.141): a slide's speaker
    /// notes go to the notes layer under the slide's group, as in the
    /// PowerPoint backend. A notes page also shows the slide's thumbnail and
    /// can show its number, date, header and footer, which are not notes.
    fn walk_slide_notes(&mut self, notes: XmlNode, slide: usize) {
        for el in notes.children().filter(XmlNode::is_element) {
            if attr(el, "class").is_some_and(|c| NOTES_PAGE_FIELD_CLASSES.contains(&c)) {
                continue;
            }
            if el.has_tag_name("frame") {
                let boxes: Vec<XmlNode> = el
                    .descendants()
                    .filter(|n| n.has_tag_name("text-box"))
                    .collect();
                for tb in boxes {
                    self.walk_textbox_children(
                        tb.children().filter(XmlNode::is_element),
                        slide,
                        false,
                        Some(ContentLayer::Notes),
                    );
                }
            } else {
                self.walk_textbox_children(
                    el.children().filter(XmlNode::is_element),
                    slide,
                    false,
                    Some(ContentLayer::Notes),
                );
            }
        }
    }

    /// `_walk_slide_frame`: charts, then tables, then images, then text boxes.
    fn walk_slide_frame(&mut self, frame: XmlNode, slide: usize, is_title: bool) {
        let charts = self.add_charts(frame, Some(slide), None);
        // A LibreOffice Math object placed on the slide (#1386).
        if charts == 0 {
            if let Some(latex) = frame
                .children()
                .find(|c| c.has_tag_name("object"))
                .and_then(|obj| super::odf::object_formula(obj, self.styles))
            {
                self.tree
                    .add(Some(slide), None, text_kind("formula", &latex, None, None));
            }
        }
        let tables: Vec<XmlNode> = frame
            .descendants()
            .filter(|n| n.has_tag_name("table") && !n.ancestors().any(|a| a.has_tag_name("object")))
            .collect();
        for tbl in tables {
            self.add_table(tbl, Some(slide), None, None, None);
        }
        // A table cell's pictures came with the cell.
        let images: Vec<XmlNode> = frame
            .descendants()
            .filter(|n| n.has_tag_name("image"))
            .filter(|n| !n.ancestors().any(|a| a.has_tag_name("table-cell")))
            .collect();
        let first_picture = self.tree.items.len();
        self.add_images(&images, Some(slide), None, charts > 0);
        self.add_media_track(frame, Some(slide), first_picture);
        let boxes: Vec<XmlNode> = frame
            .descendants()
            .filter(|n| n.has_tag_name("text-box"))
            .collect();
        self.in_slide_frame = true;
        for tb in boxes {
            self.walk_textbox_children(
                tb.children().filter(XmlNode::is_element),
                slide,
                is_title,
                None,
            );
        }
        self.in_slide_frame = false;
    }

    /// docling#4752's `_add_odf_media_track`: the video or audio a frame's
    /// `draw:plugin` plays is a track. The first picture the frame added
    /// (its `draw:image` preview) becomes the track, its image the cover —
    /// docling inserts the track in its place and deletes it; a frame
    /// without a preview gets a track without a cover. The kind comes from
    /// `draw:mime-type`, else (LibreOffice's generic
    /// `application/vnd.sun.star.media`) the file extension — docling asks
    /// the manifest first, which agrees for any extension it knows.
    fn add_media_track(&mut self, frame: XmlNode, parent: Option<usize>, first_item: usize) {
        let Some(plugin) = frame.children().find(|c| c.has_tag_name("plugin")) else {
            return;
        };
        let location = super::odf::attr(plugin, "href")
            .unwrap_or("")
            .trim_start_matches("./");
        if location.is_empty() {
            return;
        }
        let Some(kind) =
            crate::backend::media::media_kind(super::odf::attr(plugin, "mime-type"), location)
        else {
            return;
        };
        let Some(media) = crate::backend::media::media_ref(kind, location) else {
            return;
        };
        let (audio, video) = match kind {
            crate::backend::media::MediaKind::Audio => (Some(media), None),
            crate::backend::media::MediaKind::Video => (None, Some(media)),
        };
        let preview = (first_item..self.tree.items.len()).find(|&i| {
            let it = &self.tree.items[i];
            !it.deleted && it.parent == parent && matches!(it.kind, TreeKind::Picture { .. })
        });
        match preview {
            Some(i) => {
                let TreeKind::Picture { image, dpi, .. } = &self.tree.items[i].kind else {
                    return;
                };
                self.tree.items[i].kind = TreeKind::Track {
                    captions: Vec::new(),
                    image: image.clone(),
                    dpi: *dpi,
                    audio,
                    video,
                };
            }
            None => {
                self.tree.add(
                    parent,
                    None,
                    TreeKind::Track {
                        captions: Vec::new(),
                        image: None,
                        dpi: None,
                        audio,
                        video,
                    },
                );
            }
        }
    }

    /// `_walk_textbox_children`: headings, paragraphs as `title` (a title
    /// element) or `text`, lists continuing across siblings — on `layer`
    /// (the speaker notes' notes layer, else the body).
    fn walk_textbox_children<'a, 'i: 'a>(
        &mut self,
        els: impl Iterator<Item = XmlNode<'a, 'i>>,
        slide: usize,
        is_title: bool,
        layer: Option<ContentLayer>,
    ) {
        let mut prev: Option<ListState> = None;
        for el in els {
            match el.tag_name().name() {
                "h" => {
                    prev = None;
                    self.add_heading(el, Some(slide), layer);
                }
                "p" => {
                    prev = None;
                    let runs = if is_title {
                        let mut runs = Vec::new();
                        collect_runs(el, self.styles, Fmt::default(), &mut runs);
                        normalize_runs(runs)
                    } else {
                        runs_of(el, self.styles)
                    };
                    self.add_text_runs(
                        &runs,
                        if is_title { "title" } else { "text" },
                        Some(slide),
                        layer,
                    );
                    // A shape in the paragraph (#1515); the slide's frame
                    // walks the text boxes at any depth itself.
                    for shape in text_boxes(el) {
                        if !shape.has_tag_name("text-box") {
                            self.walk_textbox_children(box_blocks(shape), slide, false, layer);
                        }
                    }
                }
                n if is_list_tag(n) => {
                    prev = self.add_list(el, Some(slide), layer, false, 1, prev, None);
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------ spreadsheet

    /// `_convert_sheet_table` + `_find_images_in_sheet`: the sheet's
    /// disconnected data regions (4-neighbour flood fill, no gap) as tables
    /// with their cell-range provenance, then its images.
    fn convert_sheet(
        &mut self,
        table: XmlNode,
        group: usize,
        page_no: usize,
        layer: Option<ContentLayer>,
    ) {
        // The workbook's repeat budget, spent in sheet order (#1172); what it
        // cut is a notice of the sheet (#1603), as docling logs it.
        let (repeats, removed) = fit_repeats(table, &mut self.repeat_budget);
        if removed > 0 {
            let name = attr(table, "name").unwrap_or("");
            self.notices.push(docling_core::Notice::page_incomplete(
                page_no,
                format!(
                    "sheet {name:?} repeats more cells than DOCLING_RS_ODS_MAX_REPEATED_CELLS \
                     ({}) allows; {removed} repeated cells were not converted, the rest was",
                    max_repeated_cells()
                ),
            ));
        }
        let rows = row_index(table, &repeats);
        let grid = grid_of(table, None, &repeats, &rows);
        self.sheet_repeats = Some(repeats);
        self.sheet_rows = Some(rows);
        self.sheet = Some((page_no, attr(table, "name").unwrap_or("").to_string()));
        let (min_r, max_r, min_c, max_c) = data_bounds(&grid);
        let has_any = !grid.anchors.is_empty() || !grid.covered.is_empty();
        if has_any {
            let has_content = |r: usize, c: usize| -> bool {
                (min_r..=max_r).contains(&r)
                    && (min_c..=max_c).contains(&c)
                    && (grid.anchors.contains_key(&(r, c)) || grid.covered.contains(&(r, c)))
            };
            let mut order: Vec<(usize, usize)> = grid
                .anchors
                .keys()
                .chain(grid.covered.iter())
                .copied()
                .collect();
            order.sort_unstable();
            let mut visited: HashSet<(usize, usize)> = HashSet::new();
            for (ri, ci) in order {
                if visited.contains(&(ri, ci)) || !has_content(ri, ci) {
                    continue;
                }
                let mut region: HashSet<(usize, usize)> = HashSet::new();
                let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
                queue.push_back((ri, ci));
                region.insert((ri, ci));
                let (mut r0, mut r1, mut c0, mut c1) = (ri, ri, ci, ci);
                while let Some((r, c)) = queue.pop_front() {
                    r0 = r0.min(r);
                    r1 = r1.max(r);
                    c0 = c0.min(c);
                    c1 = c1.max(c);
                    for (dr, dc) in [(0i64, 1i64), (0, -1), (1, 0), (-1, 0)] {
                        let (nr, nc) = (r as i64 + dr, c as i64 + dc);
                        if nr < 0 || nc < 0 {
                            continue;
                        }
                        let key = (nr as usize, nc as usize);
                        if !region.contains(&key) && has_content(key.0, key.1) {
                            region.insert(key);
                            queue.push_back(key);
                        }
                    }
                }
                visited.extend(region.iter().copied());
                // A deliberate divergence: upstream counts every covered
                // cell as content, so a merged range nobody wrote in is a
                // table of empty cells of its own. A region without a cell
                // that holds anything is no table — as upstream's XLSX
                // backend has it (an empty merge seeds nothing).
                if !region.iter().any(|key| {
                    grid.anchors
                        .get(key)
                        .is_some_and(|&cell| cell_has_content(cell))
                }) {
                    continue;
                }
                self.add_table(
                    table,
                    Some(group),
                    layer,
                    Some((r0, r1, c0, c1)),
                    Some(TreeProv {
                        page_no,
                        bbox: [c0 as f64, r0 as f64, (c1 + 1) as f64, (r1 + 1) as f64],
                        bottom_left: false,
                        charspan: [0, 0],
                    }),
                );
            }
        } else if !cell_has_content_at_a1(table) {
            // No data at all: no tables.
        }
        // `_find_images_in_sheet`: every picture anchored to the sheet itself
        // (in `<table:shapes>`) with a default (0, 0, 1, 1) box. A picture
        // anchored to a cell is added with its rich cell, once (#758,
        // docling#4678).
        let images: Vec<XmlNode> = table
            .children()
            .filter(|n| n.has_tag_name("shapes"))
            .flat_map(|shapes| shapes.descendants())
            .filter(|n| n.has_tag_name("image"))
            .collect();
        for img in images {
            let href = image_href(img).unwrap_or("");
            let Some(image) = self.image_payload(img, href) else {
                continue;
            };
            self.tree.add_with_prov(
                Some(group),
                layer,
                TreeKind::Picture {
                    captions: Vec::new(),
                    image: Some(Box::new(image)),
                    extra_classes: Vec::new(),
                    classification: None,
                    description: None,
                    confidence: None,
                    chart: None,
                    dpi: None,
                },
                TreeProv {
                    page_no,
                    bbox: [0.0, 0.0, 1.0, 1.0],
                    bottom_left: false,
                    charspan: [0, 0],
                },
            );
        }
    }
}

fn cell_has_content_at_a1(table: XmlNode) -> bool {
    table
        .descendants()
        .find(|n| n.has_tag_name("table-cell"))
        .is_some_and(cell_has_content)
}

// `ods_cell_text` keeps the spreadsheet cell reading the flat walk uses; the
// tree's `cell_text` follows docling's `_odf_cell_text`, which agrees on the
// corpus. Kept referenced so the two stay side by side.
#[allow(dead_code)]
fn _ods_cell_text_alias(cell: XmlNode) -> String {
    ods_cell_text(cell)
}

#[cfg(test)]
mod tests {
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};
    use docling_core::tree::{ItemTree, TreeItem, TreeKind};
    use docling_core::{DoclingDocument, Node};

    const NS: &str = r#"xmlns:office="o" xmlns:text="x" xmlns:table="t" xmlns:style="s" xmlns:fo="f" xmlns:draw="d" xmlns:presentation="p""#;

    fn convert(xml: &str, fmt: InputFormat) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t.fodt", fmt, xml.as_bytes().to_vec());
        super::super::odf::OdfBackend.convert(&src).unwrap()
    }

    fn label(it: &TreeItem) -> String {
        match &it.kind {
            TreeKind::Text { label, .. } => label.clone(),
            TreeKind::Code { .. } => "code".into(),
            TreeKind::Group { label, name } => format!("{label}:{name}"),
            TreeKind::Table { .. } => "table".into(),
            TreeKind::Picture { .. } => "picture".into(),
            TreeKind::FieldRegion { .. } => "field_region".into(),
            TreeKind::KeyValueGraph { .. } => "key_value_region".into(),
            TreeKind::Track { .. } => "track".into(),
        }
    }

    fn text(it: &TreeItem) -> &str {
        match &it.kind {
            TreeKind::Text { text, .. } => text,
            _ => "",
        }
    }

    /// An ODT body: a heading of mixed runs is an empty `section_header` over
    /// an inline group, a bold span splits a paragraph into an inline group,
    /// a numbered list carries `1.` markers, and a two-paragraph cell is a
    /// `RichTableCell` whose paragraphs live in a `rich_cell_group_0_1_0`
    /// group under the table (a typed one-paragraph cell stays plain).
    #[test]
    fn text_document_tree_has_upstreams_shape() {
        let xml = format!(
            r#"<office:document {NS}>
            <office:automatic-styles>
              <style:style style:name="B" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
              <text:list-style style:name="L1"><text:list-level-style-number text:level="1" style:num-suffix=")" style:num-format="1"/></text:list-style>
            </office:automatic-styles>
            <office:body><office:text>
              <text:h text:outline-level="2">Deep <text:span text:style-name="B">bold</text:span></text:h>
              <text:p>Plain para.</text:p>
              <text:p>Mixed <text:span text:style-name="B">bold</text:span> tail</text:p>
              <text:list text:style-name="L1"><text:list-item><text:p>one</text:p></text:list-item><text:list-item><text:p>two</text:p></text:list-item></text:list>
              <table:table><table:table-row>
                <table:table-cell office:value-type="string"><text:p>plain</text:p></table:table-cell>
                <table:table-cell><text:p>a</text:p><text:p>b</text:p></table:table-cell>
              </table:table-row></table:table>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "section_header",
                "inline:group",
                "text",
                "text", // heading + runs
                "text", // plain para
                "inline:group",
                "text",
                "text",
                "text", // mixed para
                "list:list",
                "list_item",
                "list_item",
                "table",
                "unspecified:rich_cell_group_0_1_0",
                "text",
                "text",
            ]
        );
        assert_eq!(text(&t.items[0]), "");
        assert!(matches!(
            &t.items[0].kind,
            TreeKind::Text { level: Some(2), .. }
        ));
        assert!(matches!(&t.items[3].kind, TreeKind::Text { formatting: Some(f), .. } if f.bold));
        assert!(
            matches!(&t.items[10].kind, TreeKind::Text { list: Some(l), .. } if l.enumerated && l.marker == "1)")
        );
        assert!(
            matches!(&t.items[11].kind, TreeKind::Text { list: Some(l), .. } if l.marker == "2)")
        );
        let TreeKind::Table {
            table, rich_cells, ..
        } = &t.items[12].kind
        else {
            panic!()
        };
        assert_eq!(rich_cells, &[(0, 1, 13)]);
        let cells = table.cells.as_ref().unwrap();
        assert_eq!(
            cells.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            ["plain", "a\nb"]
        );
        assert_eq!(t.items[13].parent, Some(12));
        assert_eq!(t.items[14].parent, Some(13));
    }

    /// #823: an index body's title, entries and the blocks inside it are
    /// items in document order, between the surrounding paragraphs, with
    /// no group of their own — docling#4750's shape.
    #[test]
    fn index_body_items_are_body_items() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:text>
              <text:p>Intro.</text:p>
              <text:table-of-content text:name="TOC">
                <text:table-of-content-source><text:index-title-template>T</text:index-title-template></text:table-of-content-source>
                <text:index-body>
                  <text:index-title><text:p>Contents</text:p></text:index-title>
                  <text:p>Chapter One</text:p>
                  <text:h text:outline-level="1">Chapter One</text:h>
                  <table:table><table:table-row><table:table-cell office:value-type="string"><text:p>Cell</text:p></table:table-cell></table:table-row></table:table>
                </text:index-body>
              </text:table-of-content>
              <text:p>Outro.</text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, String)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string()))
            .collect();
        assert_eq!(
            items,
            [
                ("text".to_string(), "Intro.".to_string()),
                ("text".to_string(), "Contents".to_string()),
                ("text".to_string(), "Chapter One".to_string()),
                ("section_header".to_string(), "Chapter One".to_string()),
                ("table".to_string(), String::new()),
                ("text".to_string(), "Outro.".to_string()),
            ]
        );
        assert!(t.items.iter().all(|it| it.parent.is_none()));
    }

    /// #826: style-numbered paragraphs are `list` groups of `list_item`s —
    /// one group per run of the same list style, markers along the run — the
    /// DOCX backend's shape for the same document.
    /// `(marker, text)` of every list item of a text document's body.
    fn list_items_of(body: &str) -> Vec<(String, String)> {
        let doc = convert(
            &format!(
                r#"<office:document {NS}><office:automatic-styles>
                <text:list-style style:name="L"><text:list-level-style-number text:level="1" style:num-format="1" style:num-suffix="."/><text:list-level-style-number text:level="2" style:num-format="a" style:num-suffix=")"/></text:list-style>
                <text:list-style style:name="M"><text:list-level-style-number text:level="1" style:num-format="1" style:num-suffix="." text:start-value="5"/></text:list-style>
                </office:automatic-styles><office:body><office:text>{body}</office:text></office:body></office:document>"#
            ),
            InputFormat::Odt,
        );
        let tree = doc.tree.as_ref().unwrap();
        tree.items
            .iter()
            .filter_map(|it| match &it.kind {
                TreeKind::Text {
                    text,
                    list: Some(meta),
                    ..
                } => Some((meta.marker.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    /// #1553: `text:continue-numbering`, `text:continue-list` and an item's
    /// `text:start-value`.
    #[test]
    fn a_continued_list_goes_on_counting() {
        let li = |t: &str| format!("<text:list-item><text:p>{t}</text:p></text:list-item>");
        let list = |style: &str, attrs: &str, items: &str| {
            format!(r#"<text:list text:style-name="{style}" {attrs}>{items}</text:list>"#)
        };
        let next = r#"text:continue-numbering="true""#;
        let p = "<text:p>Between.</text:p>";
        let markers = |body: String| -> Vec<String> {
            list_items_of(&body).into_iter().map(|(m, _)| m).collect()
        };
        let two = li("a") + &li("b");
        assert_eq!(
            markers(list("L", "", &two) + p + &list("L", next, &two)),
            ["1.", "2.", "3.", "4."]
        );
        // Unmarked, or with nothing of its style before it: a new list.
        assert_eq!(
            markers(list("L", "", &two) + p + &list("L", "", &two)),
            ["1.", "2.", "1.", "2."]
        );
        assert_eq!(
            markers(list("L", "", &two) + p + &list("M", next, &two)),
            ["1.", "2.", "5.", "6."]
        );
        // Another list in between: by style, or by the list's id.
        assert_eq!(
            markers(
                list("L", r#"xml:id="x""#, &two)
                    + &list("M", "", &li("c"))
                    + &list("L", next, &li("d"))
                    + &list("L", "", &li("e"))
                    + &list("L", r#"text:continue-list="x""#, &li("f"))
            ),
            ["1.", "2.", "5.", "3.", "1.", "4."]
        );
        // An item's own number, how LibreOffice restarts a continued list.
        let restart = r#"<text:list-item text:start-value="1"><text:p>r</text:p></text:list-item>"#;
        assert_eq!(
            markers(list("L", "", &two) + p + &list("L", next, &(restart.to_string() + &li("s")))),
            ["1.", "2.", "1.", "2."]
        );
        // A nested list resumes under the item it was in, not under a new one.
        let sub = |t: &str| format!("<text:list>{}</text:list>", li(t));
        let inside = |t: &str| format!("<text:list-item>{}</text:list-item>", sub(t));
        let with_sub = format!(
            "<text:list-item><text:p>a</text:p>{}</text:list-item>",
            sub("a1")
        );
        let items: Vec<(String, String)> = list_items_of(
            &(list("L", "", &with_sub) + p + &list("L", next, &(inside("a2") + &with_sub))),
        );
        let level_two: Vec<&str> = items
            .iter()
            .filter(|(_, t)| t.len() == 2)
            .map(|(m, _)| m.trim_matches(|c: char| !c.is_alphanumeric()))
            .collect();
        assert_eq!(level_two, ["1", "2", "1"]);
    }

    /// #1553: the empty rows and columns of a text document's table, and an
    /// empty table in a cell; padding past the repeat budget is still cut.
    #[test]
    fn a_text_documents_table_keeps_its_empty_cells() {
        let sizes = |rows: &str| -> Vec<(usize, usize)> {
            let doc = convert(
                &format!(
                    "<office:document {NS}><office:body><office:text><table:table>{rows}</table:table></office:text></office:body></office:document>"
                ),
                InputFormat::Odt,
            );
            let tree = doc.tree.as_ref().unwrap();
            tree.items
                .iter()
                .filter_map(|it| match &it.kind {
                    TreeKind::Table { table, .. } => {
                        Some((table.rows.len(), table.rows.first().map_or(0, Vec::len)))
                    }
                    _ => None,
                })
                .collect()
        };
        let row = |cells: &str| format!("<table:table-row>{cells}</table:table-row>");
        let text = "<table:table-cell><text:p>Name:</text:p></table:table-cell>";
        let empty = "<table:table-cell/>";
        assert_eq!(
            sizes(&(row(&(text.to_string() + empty)) + &row(&(empty.to_string() + empty)))),
            [(2, 2)]
        );
        assert_eq!(
            sizes(&row(&format!(
                r#"{text}<table:table-cell table:number-columns-repeated="3"/>"#
            ))),
            [(1, 4)]
        );
        assert_eq!(
            sizes(&row(&format!(
                r#"{text}<table:table-cell table:number-columns-repeated="1000000000"/>"#
            ))),
            [(1, 1)]
        );
        assert_eq!(
            sizes(&row(&format!(
                "<table:table-cell><table:table>{}</table:table></table:table-cell>",
                row(&empty.repeat(2)).repeat(2)
            ))),
            [(1, 1), (2, 2)]
        );
    }

    #[test]
    fn style_list_name_paragraphs_form_list_groups() {
        let xml = format!(
            r#"<office:document {NS}>
            <office:styles>
              <text:list-style style:name="LB"><text:list-level-style-bullet text:level="1" text:bullet-char="•"/></text:list-style>
              <text:list-style style:name="LN"><text:list-level-style-number text:level="1" style:num-format="1"/></text:list-style>
              <style:style style:name="Bul" style:family="paragraph" style:list-style-name="LB"/>
              <style:style style:name="Num" style:family="paragraph" style:list-style-name="LN"/>
            </office:styles>
            <office:body><office:text>
              <text:p>Intro:</text:p>
              <text:p text:style-name="Bul">one</text:p>
              <text:p text:style-name="Bul">two</text:p>
              <text:p text:style-name="Num">three</text:p>
              <text:p text:style-name="Num">four</text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "text",
                "list:list",
                "list_item",
                "list_item",
                "list:list",
                "list_item",
                "list_item"
            ]
        );
        assert_eq!(t.items[2].parent, Some(1));
        assert_eq!(t.items[5].parent, Some(4));
        assert!(
            matches!(&t.items[2].kind, TreeKind::Text { list: Some(l), .. } if !l.enumerated && l.marker.is_empty())
        );
        assert!(
            matches!(&t.items[5].kind, TreeKind::Text { list: Some(l), .. } if l.enumerated && l.marker == "1.")
        );
        assert!(
            matches!(&t.items[6].kind, TreeKind::Text { list: Some(l), .. } if l.marker == "2.")
        );
    }

    /// #827: headings inside list items are `section_header`s with their
    /// outline level, body-level siblings like every ODT heading; a list of
    /// headings alone opens no `list` group.
    #[test]
    fn headings_inside_list_items_are_section_headers() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:text>
              <text:list><text:list-item>
                <text:h text:outline-level="1">Context</text:h>
                <text:list><text:list-item><text:h text:outline-level="2">Background</text:h></text:list-item></text:list>
              </text:list-item></text:list>
              <text:p>Body.</text:p>
              <text:list><text:list-item><text:list><text:list-item><text:h text:outline-level="2">Target</text:h></text:list-item></text:list></text:list-item></text:list>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, String, Option<u8>)> = t
            .items
            .iter()
            .map(|it| {
                let level = match &it.kind {
                    TreeKind::Text { level, .. } => *level,
                    _ => None,
                };
                (label(it), text(it).to_string(), level)
            })
            .collect();
        assert_eq!(
            items,
            [
                ("section_header".to_string(), "Context".to_string(), Some(1)),
                (
                    "section_header".to_string(),
                    "Background".to_string(),
                    Some(2)
                ),
                ("text".to_string(), "Body.".to_string(), None),
                ("section_header".to_string(), "Target".to_string(), Some(2)),
            ]
        );
        assert!(t.items.iter().all(|it| it.parent.is_none()));
    }

    /// #829: each comment thread is a notes-layer `comment_section` group
    /// right after the item holding its first comment, that item's
    /// `comments` pointing at it; a reply's text joins the thread; a
    /// comment in a plain cell hangs on the table, one on an empty
    /// paragraph on the root at the end — docling#4436's shape.
    #[test]
    fn annotations_become_comment_sections() {
        let xml = format!(
            r#"<office:document {NS} xmlns:dc="dc" xmlns:loext="lo"><office:body><office:text>
              <text:h text:outline-level="1">Budget<office:annotation office:name="c1"><dc:creator>Alpha</dc:creator><text:p>Rename</text:p></office:annotation></text:h>
              <text:p>Total <office:annotation loext:parent-name="c1"><dc:creator>Bravo</dc:creator><text:p>Agreed</text:p></office:annotation>500.</text:p>
              <text:list><text:list-item><text:p>Item<office:annotation><text:p>Scope</text:p></office:annotation></text:p></text:list-item></text:list>
              <table:table><table:table-row><table:table-cell office:value-type="string"><text:p>Cell<office:annotation><text:p>In cell</text:p></office:annotation></text:p></table:table-cell></table:table-row></table:table>
              <text:p><office:annotation><text:p>Orphan</text:p></office:annotation></text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, String, Option<usize>)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string(), it.parent))
            .collect();
        assert_eq!(
            items,
            [
                ("section_header".to_string(), "Budget".to_string(), None),
                (
                    "comment_section:comment-1".to_string(),
                    String::new(),
                    Some(0)
                ),
                (
                    "text".to_string(),
                    "[author: Alpha]: Rename".to_string(),
                    Some(1)
                ),
                (
                    "text".to_string(),
                    "[author: Bravo]: Agreed".to_string(),
                    Some(1)
                ),
                ("text".to_string(), "Total 500.".to_string(), None),
                ("list:list".to_string(), String::new(), None),
                ("list_item".to_string(), "Item".to_string(), Some(5)),
                (
                    "comment_section:comment-2".to_string(),
                    String::new(),
                    Some(6)
                ),
                ("text".to_string(), "Scope".to_string(), Some(7)),
                ("table".to_string(), String::new(), None),
                (
                    "comment_section:comment-3".to_string(),
                    String::new(),
                    Some(9)
                ),
                ("text".to_string(), "In cell".to_string(), Some(10)),
                ("comment_section:comment-4".to_string(), String::new(), None),
                ("text".to_string(), "Orphan".to_string(), Some(12)),
            ]
        );
        assert_eq!(t.items[0].comments, [1]);
        assert_eq!(t.items[6].comments, [7]);
        assert!(t.items[9].comments.is_empty());
        assert_eq!(t.items[1].layer, Some(docling_core::ContentLayer::Notes));
        assert_eq!(t.items[2].layer, Some(docling_core::ContentLayer::Notes));
        assert_eq!(
            doc.export_to_markdown(),
            "## Budget\n\nTotal 500.\n\n- Item\n\n| Cell   |\n|--------|\n"
        );
        let json = doc.export_to_json();
        assert!(json.contains("\"comment_section\""), "{json}");
    }

    /// The Markdown with every layer, and the plain text likewise.
    fn all_layers(doc: &docling_core::DoclingDocument) -> (String, String) {
        let opts = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::ALL,
            ..Default::default()
        };
        let text = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::ALL,
            ..docling_core::MarkdownExportOptions::plain_text()
        };
        (
            doc.export_to_markdown_with_options(&opts).0,
            doc.export_to_markdown_with_options(&text).0,
        )
    }

    /// #1602: a comment on a paragraph with mixed formatting — an `inline`
    /// group — goes beside the group, under its parent, each run referring
    /// to it, so the Markdown and text writers print it after the paragraph
    /// and the HTML writer does not run it into the sentence; a comment on
    /// a plain paragraph keeps its place under the item.
    #[test]
    fn a_comment_on_a_mixed_paragraph_goes_beside_its_inline_group() {
        let xml = format!(
            r#"<office:document {NS} xmlns:dc="dc"><office:automatic-styles>
              <style:style style:name="T1" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
            </office:automatic-styles><office:body><office:text>
              <text:p>The total is <text:span text:style-name="T1">500</text:span> euros.<office:annotation><dc:creator>Reviewer</dc:creator><dc:date>2026-01-02T03:04:05</dc:date><text:p>Check this figure</text:p></office:annotation></text:p>
              <text:p>Next.</text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, Option<usize>)> =
            t.items.iter().map(|it| (label(it), it.parent)).collect();
        assert_eq!(
            items,
            [
                ("inline:group".to_string(), None),
                ("text".to_string(), Some(0)),
                ("text".to_string(), Some(0)),
                ("text".to_string(), Some(0)),
                ("comment_section:comment-1".to_string(), None),
                ("text".to_string(), Some(4)),
                ("text".to_string(), None),
            ]
        );
        for (ix, run) in t.items[1..=3].iter().enumerate() {
            assert_eq!(run.comments, [4], "run {ix}");
        }
        assert!(t.items[0].comments.is_empty());
        let note = "[author: Reviewer, time: 2026-01-02T03:04:05]: Check this figure";
        let (md, text) = all_layers(&doc);
        assert_eq!(
            md,
            format!("The total is **500** euros.\n\n{note}\n\nNext.\n")
        );
        assert!(text.contains(note), "{text}");
        let html = doc.export_to_html_with_layers(docling_core::ContentLayers::ALL);
        assert!(!html.contains(&format!("euros.{note}")), "{html}");
        assert!(html.contains(note), "{html}");
        // The default Markdown leaves the comment out.
        assert_eq!(
            doc.export_to_markdown(),
            "The total is **500** euros.\n\nNext.\n"
        );
    }

    /// #1598: a comment on a slide (`<officeooo:annotation>`, a child of the
    /// `<draw:page>`) is no text of the slide: a notes-layer
    /// `comment_section` after the slide, with its author and date, as the
    /// PPTX backend has a slide's comments; nor does it stand in for the
    /// slide's title.
    #[test]
    fn a_slide_comment_is_a_notes_comment_section() {
        let xml = format!(
            r#"<office:document {NS} xmlns:dc="dc" xmlns:officeooo="ooo"><office:body><office:presentation>
              <draw:page draw:name="page1"><draw:frame presentation:class="title"><draw:text-box><text:p>First title</text:p></draw:text-box></draw:frame>
                <draw:frame presentation:class="outline"><draw:text-box><text:p>First text</text:p></draw:text-box></draw:frame>
                <officeooo:annotation><dc:creator>Reviewer</dc:creator><dc:date>2026-01-02T03:04:05</dc:date><text:p>Check this figure</text:p></officeooo:annotation></draw:page>
              <draw:page draw:name="Second"><officeooo:annotation><text:p>Opening remark</text:p></officeooo:annotation>
                <draw:frame><draw:text-box><text:p>Body</text:p></draw:text-box></draw:frame></draw:page>
            </office:presentation></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odp);
        let t = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, String, Option<usize>)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string(), it.parent))
            .collect();
        let s = |v: &str| v.to_string();
        assert_eq!(
            items,
            [
                (s("chapter:slide-0"), s(""), None),
                (s("title"), s("First title"), Some(0)),
                (s("text"), s("First text"), Some(0)),
                (s("comment_section:comment-slide1-0"), s(""), None),
                (
                    s("text"),
                    s("[author: Reviewer, time: 2026-01-02T03:04:05]: Check this figure"),
                    Some(3)
                ),
                (s("chapter:slide-1"), s(""), None),
                (s("title"), s("Second"), Some(5)),
                (s("text"), s("Body"), Some(5)),
                (s("comment_section:comment-slide2-0"), s(""), None),
                (s("text"), s("Opening remark"), Some(8)),
            ]
        );
        assert_eq!(t.items[3].layer, Some(docling_core::ContentLayer::Notes));
        assert_eq!(t.items[4].layer, Some(docling_core::ContentLayer::Notes));
        assert_eq!(
            doc.export_to_markdown(),
            "# First title\n\nFirst text\n\n# Second\n\nBody\n"
        );
        let (md, _) = all_layers(&doc);
        assert!(md.contains("Check this figure"), "{md}");
        assert!(md.contains("Opening remark"), "{md}");
    }

    /// #1600: a note's body is read as the body's paragraphs are — a link
    /// keeps its address (an inline group of `footnote` runs, the DOCX
    /// shape), `<text:s>` and `<text:line-break>` their space and break,
    /// and two paragraphs a line each; a plain note stays one `footnote`.
    #[test]
    fn a_footnote_keeps_its_links_spaces_and_paragraphs() {
        let xml = format!(
            r#"<office:document {NS} xmlns:xlink="xl"><office:body><office:text>
              <text:p>Cited.<text:note text:note-class="footnote"><text:note-citation>1</text:note-citation><text:note-body><text:p>See also <text:a xlink:href="https://example.org/annex">the annex</text:a> of the manual.</text:p></text:note-body></text:note></text:p>
              <text:p>Again.<text:note text:note-class="footnote"><text:note-citation>2</text:note-citation><text:note-body><text:p>First paragraph.</text:p><text:p>Second paragraph,<text:line-break/>second<text:s/>line.</text:p></text:note-body></text:note></text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let notes: Vec<(String, String, Option<usize>)> = t
            .items
            .iter()
            .filter(|it| it.layer == Some(docling_core::ContentLayer::Furniture))
            .map(|it| (label(it), text(it).to_string(), it.parent))
            .collect();
        let s = |v: &str| v.to_string();
        assert_eq!(
            notes,
            [
                (s("inline:group"), s(""), None),
                (s("footnote"), s("See also "), Some(2)),
                (s("footnote"), s("the annex"), Some(2)),
                (s("footnote"), s(" of the manual."), Some(2)),
                (
                    s("footnote"),
                    s("First paragraph.\nSecond paragraph,\nsecond line."),
                    None
                ),
            ]
        );
        assert!(matches!(
            &t.items[4].kind,
            TreeKind::Text { hyperlink: Some(h), .. } if h == "https://example.org/annex"
        ));
        let opts = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::BODY.with(docling_core::ContentLayer::Furniture),
            ..Default::default()
        };
        let (md, _) = doc.export_to_markdown_with_options(&opts);
        assert!(
            md.contains("See also [the annex](https://example.org/annex) of the manual."),
            "{md}"
        );
        assert!(
            md.contains("First paragraph.  \nSecond paragraph,  \nsecond line."),
            "{md}"
        );
    }

    /// #830: a furniture-layer `page header` / `page footer` section per
    /// master page part after the body, its paragraphs and tables inside —
    /// the DOCX backend's tree shape.
    #[test]
    fn master_page_parts_are_furniture_sections() {
        let xml = format!(
            r#"<office:document {NS}>
            <office:master-styles><style:master-page style:name="Standard">
              <style:header><text:p>Head</text:p><table:table><table:table-row><table:table-cell office:value-type="string"><text:p>V</text:p></table:table-cell></table:table-row></table:table></style:header>
              <style:footer><text:p>Foot</text:p></style:footer>
            </style:master-page></office:master-styles>
            <office:body><office:text><text:p>Body.</text:p></office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(
            String,
            String,
            Option<usize>,
            Option<docling_core::ContentLayer>,
        )> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string(), it.parent, it.layer))
            .collect();
        let f = Some(docling_core::ContentLayer::Furniture);
        assert_eq!(
            items,
            [
                ("text".to_string(), "Body.".to_string(), None, None),
                ("section:page header".to_string(), String::new(), None, f),
                ("text".to_string(), "Head".to_string(), Some(1), f),
                ("table".to_string(), String::new(), Some(1), f),
                ("section:page footer".to_string(), String::new(), None, f),
                ("text".to_string(), "Foot".to_string(), Some(4), f),
            ]
        );
        assert_eq!(doc.export_to_markdown(), "Body.\n");
    }

    /// #831: a text box is a `textbox` section group after the anchoring
    /// paragraph's item, its paragraphs, list and table inside — the DOCX
    /// backend's shape; the anchoring paragraph keeps its own text only.
    #[test]
    fn text_boxes_are_textbox_sections() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:text>
              <text:p>Anchor.<draw:frame><draw:text-box><text:p>First.</text:p><text:list><text:list-item><text:p>item</text:p></text:list-item></text:list><table:table><table:table-row><table:table-cell office:value-type="string"><text:p>Cell</text:p></table:table-cell></table:table-row></table:table></draw:text-box></draw:frame></text:p>
              <text:p>After.</text:p>
            </office:text></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t: &ItemTree = doc.tree.as_ref().expect("tree");
        let items: Vec<(String, String, Option<usize>)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string(), it.parent))
            .collect();
        assert_eq!(
            items,
            [
                ("text".to_string(), "Anchor.".to_string(), None),
                ("section:textbox".to_string(), String::new(), None),
                ("text".to_string(), "First.".to_string(), Some(1)),
                ("list:list".to_string(), String::new(), Some(1)),
                ("list_item".to_string(), "item".to_string(), Some(3)),
                ("table".to_string(), String::new(), Some(1)),
                ("text".to_string(), "After.".to_string(), None),
            ]
        );
    }

    /// #1515: the text of a box or shape in a table cell is in the cell, and
    /// a drawing shape's text is a block after the paragraph anchoring it, as
    /// a text box's is — wherever the shape stands.
    #[test]
    fn a_shapes_text_is_a_block_of_its_own() {
        let shape = |tag: &str, t: &str| format!("<draw:{tag}><text:p>{t}</text:p></draw:{tag}>");
        let boxed = |t: &str| {
            format!("<draw:frame><draw:text-box><text:p>{t}</text:p></draw:text-box></draw:frame>")
        };
        let cell = |t: &str| {
            format!(
                r#"<table:table-cell office:value-type="string"><text:p>{t}</text:p></table:table-cell>"#
            )
        };
        let table = |cells: &str| {
            format!("<table:table><table:table-row>{cells}</table:table-row></table:table>")
        };
        let cases = [
            (
                format!(
                    "<text:p>Anchor{}{}.</text:p>",
                    shape("custom-shape", "One"),
                    shape("rect", "Two")
                ),
                "Anchor.\n\nOne\n\nTwo",
            ),
            // The empty paragraph Writer gives every shape is no box; a
            // group's shapes are each their own, one in a span too.
            (
                format!(
                    "<text:p>A<draw:custom-shape><text:p/></draw:custom-shape>\
                     <text:span><draw:g>{}{}</draw:g></text:span> b</text:p>",
                    shape("ellipse", "One"),
                    boxed("Two")
                ),
                "A b\n\nOne\n\nTwo",
            ),
            // Anchored to the page: among the blocks.
            (
                format!(
                    "{}<draw:g>{}</draw:g><text:p>End.</text:p>",
                    shape("custom-shape", "One"),
                    shape("circle", "Two")
                ),
                "One\n\nTwo\n\nEnd.",
            ),
            (
                table(&(cell("Label") + &cell(&format!("Cell.{}", boxed("Box."))))),
                "| Label   | Cell.  Box.   |\n|---------|---------------|",
            ),
            (
                table(&(cell("Label") + &cell(&shape("rect", "Only")))),
                "| Label   | Only   |\n|---------|--------|",
            ),
            // A list item with nothing but a shape.
            (
                format!(
                    "<text:list><text:list-item><text:p>{}</text:p></text:list-item></text:list>",
                    shape("rect", "Listed")
                ),
                "Listed",
            ),
            (
                format!(
                    "<text:list><text:list-item><text:p>x</text:p></text:list-item>\
                     <text:list-item><text:p>{}</text:p></text:list-item></text:list>",
                    shape("rect", "Listed")
                ),
                "- x\n\nListed",
            ),
        ];
        // A shape is one by its namespace.
        let ns = NS.replace(
            r#"draw="d""#,
            r#"draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0""#,
        );
        for (body, want) in cases {
            let xml = format!(
                "<office:document {ns}><office:body><office:text>{body}</office:text></office:body></office:document>"
            );
            let doc = convert(&xml, InputFormat::Odt);
            assert_eq!(doc.export_to_markdown().trim_end(), want, "{body}");
        }
    }

    /// #1616, #1627: a slide's master-page text box, its master's footer
    /// frame words, and the footer and date it names from the presentation's
    /// declarations are furniture under the slide, after its content; the
    /// master's placeholders, slide number and a current date stay out, and
    /// the slide's `drawing-page` style hides each part.
    #[test]
    fn slide_master_text_and_declared_footer_are_furniture() {
        let xml = format!(
            r#"<office:document {NS}>
            <office:automatic-styles>
              <style:style style:name="dp1" style:family="drawing-page"><style:drawing-page-properties presentation:display-footer="true" presentation:display-date-time="true"/></style:style>
              <style:style style:name="dp2" style:family="drawing-page"><style:drawing-page-properties presentation:display-footer="false" presentation:background-objects-visible="false"/></style:style>
            </office:automatic-styles>
            <office:master-styles><style:master-page style:name="Default">
              <draw:frame presentation:class="title" presentation:placeholder="true"><draw:text-box/></draw:frame>
              <draw:frame presentation:class="outline"><draw:text-box><text:p>Click to add Text</text:p></draw:text-box></draw:frame>
              <draw:frame><draw:text-box><text:p>Project Falcon</text:p></draw:text-box></draw:frame>
              <draw:frame presentation:class="footer"><draw:text-box><text:p><presentation:footer/></text:p></draw:text-box></draw:frame>
              <draw:frame presentation:class="page-number"><draw:text-box><text:p><text:page-number>1</text:page-number></text:p></draw:text-box></draw:frame>
            </style:master-page></office:master-styles>
            <office:body><office:presentation>
              <presentation:footer-decl presentation:name="ftr1">Internal use only</presentation:footer-decl>
              <presentation:date-time-decl presentation:name="dtd1" presentation:source="fixed">12 May</presentation:date-time-decl>
              <presentation:date-time-decl presentation:name="dtd2" presentation:source="current">30/12/2026</presentation:date-time-decl>
              <draw:page draw:name="p1" draw:style-name="dp1" draw:master-page-name="Default" presentation:use-footer-name="ftr1" presentation:use-date-time-name="dtd1">
                <draw:frame presentation:class="title"><draw:text-box><text:p>First title</text:p></draw:text-box></draw:frame></draw:page>
              <draw:page draw:name="p2" draw:style-name="dp2" draw:master-page-name="Default" presentation:use-footer-name="ftr1" presentation:use-date-time-name="dtd2">
                <draw:frame presentation:class="title"><draw:text-box><text:p>Second title</text:p></draw:text-box></draw:frame></draw:page>
            </office:presentation></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odp);
        let t = doc.tree.as_ref().expect("tree");
        let f = Some(docling_core::ContentLayer::Furniture);
        let items: Vec<(
            String,
            String,
            Option<usize>,
            Option<docling_core::ContentLayer>,
        )> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string(), it.parent, it.layer))
            .collect();
        let item =
            |l: &str, x: &str, p: Option<usize>, layer| (l.to_string(), x.to_string(), p, layer);
        assert_eq!(
            items,
            [
                item("chapter:slide-0", "", None, None),
                item("title", "First title", Some(0), None),
                item("text", "Project Falcon", Some(0), f),
                item("page_footer", "Internal use only", Some(0), f),
                item("page_footer", "12 May", Some(0), f),
                item("chapter:slide-1", "", None, None),
                item("title", "Second title", Some(5), None),
            ]
        );
        assert_eq!(
            doc.export_to_markdown(),
            "# First title\n\n# Second title\n"
        );
    }

    /// A field on the master page holds a stand-in (`<number>`), not what a
    /// slide shows, and is no text; the words beside it and a fixed date
    /// are, and so is a slide's own field.
    #[test]
    fn a_master_page_field_is_no_slide_text() {
        let frame = |p: &str| {
            format!("<draw:frame><draw:text-box><text:p>{p}</text:p></draw:text-box></draw:frame>")
        };
        let master = [
            "<text:page-number>&lt;number&gt;</text:page-number>",
            "Page <text:span><text:page-number>&lt;number&gt;</text:page-number></text:span>",
            "<text:date>&lt;date&gt;</text:date>",
            "<presentation:footer>&lt;footer&gt;</presentation:footer>",
            r#"<text:date text:fixed="true">12 May</text:date>"#,
        ]
        .map(frame)
        .concat();
        let own = frame("<text:page-number>1</text:page-number>");
        let xml = format!(
            r#"<office:document {NS}><office:master-styles><style:master-page style:name="M">{master}</style:master-page></office:master-styles>
            <office:body><office:presentation><draw:page draw:name="p1" draw:master-page-name="M">{own}</draw:page></office:presentation></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odp);
        let t = doc.tree.as_ref().expect("tree");
        let items: Vec<(&str, Option<docling_core::ContentLayer>)> =
            t.items.iter().map(|it| (text(it), it.layer)).collect();
        let f = Some(docling_core::ContentLayer::Furniture);
        assert_eq!(
            items,
            [
                ("", None),
                ("p1", None),
                ("1", None),
                ("Page", f),
                ("12 May", f)
            ]
        );
    }

    /// A presentation: a `chapter` group per slide named `slide-{0-based}`,
    /// the title element's paragraph a `title`, a slide without a visible
    /// title getting its name as one.
    #[test]
    fn presentation_tree_groups_slides() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:presentation>
              <draw:page draw:name="First"><draw:frame presentation:class="title"><draw:text-box><text:p>Hello</text:p></draw:text-box></draw:frame>
                <draw:frame><draw:text-box><text:p>Body</text:p></draw:text-box></draw:frame></draw:page>
              <draw:page draw:name="Second"><draw:frame><draw:text-box><text:p>Only body</text:p></draw:text-box></draw:frame></draw:page>
            </office:presentation></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Odp);
        let t = doc.tree.as_ref().expect("tree");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "chapter:slide-0",
                "title",
                "text",
                "chapter:slide-1",
                "title",
                "text"
            ]
        );
        assert_eq!(text(&t.items[1]), "Hello");
        assert_eq!(
            text(&t.items[4]),
            "Second",
            "the slide name stands in for a title"
        );
        assert_eq!(t.body, vec![0, 3]);
    }

    /// docling#4747 (#1170, `test_odp_grouped_shapes_keep_their_text`): a
    /// `draw:g` group's shapes, frames and nested groups keep their text, in
    /// document order, in both walks.
    #[test]
    fn odp_grouped_shapes_keep_their_text() {
        let shape = |t: &str| {
            format!(
                r#"<draw:custom-shape><text:p>{t}</text:p><draw:enhanced-geometry draw:type="rectangle"/></draw:custom-shape>"#
            )
        };
        let frame = |t: &str| {
            format!(
                r#"<draw:frame><draw:text-box><text:p>{t}</text:p></draw:text-box></draw:frame>"#
            )
        };
        let xml = format!(
            r#"<office:document {NS}><office:body><office:presentation>
              <draw:page draw:name="Slide One">{}<draw:g>{}{}<draw:g>{}</draw:g></draw:g>{}</draw:page>
            </office:presentation></office:body></office:document>"#,
            frame("Before"),
            shape("Grouped shape"),
            frame("Grouped frame"),
            shape("Nested group"),
            shape("After"),
        );
        let doc = convert(&xml, InputFormat::Odp);
        let t = doc.tree.as_ref().expect("tree");
        let texts: Vec<&str> = t
            .items
            .iter()
            .filter(|it| label(it) == "text")
            .map(text)
            .collect();
        assert_eq!(
            texts,
            [
                "Before",
                "Grouped shape",
                "Grouped frame",
                "Nested group",
                "After"
            ]
        );
        let md = doc.export_to_markdown();
        let blocks: Vec<&str> = md.split("\n\n").map(str::trim).collect();
        assert_eq!(
            blocks,
            [
                "# Slide One",
                "Before",
                "Grouped shape",
                "Grouped frame",
                "Nested group",
                "After"
            ]
        );
    }

    /// docling#5232 (#1171, `test_ods_typed_cells_keep_their_displayed_text`):
    /// a typed cell shows its `text:p`, the typed value only as the fallback
    /// of a cell that stores no text — spelled as odfdo's `str(cell.value)`.
    #[test]
    fn ods_typed_cells_keep_their_displayed_text() {
        let typed = |ty: &str, value: &str, text: Option<&str>| {
            let body = text.map_or(String::new(), |t| format!("<text:p>{t}</text:p>"));
            format!(
                r#"<table:table-cell office:value-type="{ty}" {value}>{body}</table:table-cell>"#
            )
        };
        let shown = [
            typed(
                "float",
                r#"office:value="0.3333333333333333""#,
                Some("0.33"),
            ),
            typed("percentage", r#"office:value="0.125""#, Some("12.50%")),
            typed(
                "currency",
                r#"office:value="1234.5" office:currency="USD""#,
                Some("$1,234.50"),
            ),
            typed("boolean", r#"office:boolean-value="true""#, Some("TRUE")),
            typed(
                "date",
                r#"office:date-value="2024-03-05T00:00:00""#,
                Some("03/05/24"),
            ),
        ]
        .concat();
        let bare = [
            typed("float", r#"office:value="7.25""#, None),
            typed("float", r#"office:value="1e3""#, None),
            typed("date", r#"office:date-value="2024-03-05""#, None),
            typed("date", r#"office:date-value="2024-03-05T10:30:00""#, None),
            typed("time", r#"office:time-value="PT10H30M00S""#, None),
        ]
        .concat();
        let xml = format!(
            r#"<office:document {NS}><office:body><office:spreadsheet>
              <table:table table:name="S"><table:table-row>{shown}</table:table-row><table:table-row>{bare}</table:table-row></table:table>
            </office:spreadsheet></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Ods);
        let v: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let cells: Vec<&str> = v["tables"][0]["data"]["table_cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap())
            .collect();
        let want = [
            "0.33",
            "12.50%",
            "$1,234.50",
            "TRUE",
            "03/05/24",
            "7.25",
            "1000",
            "2024-03-05",
            "2024-03-05 10:30:00",
            "10:30:00",
        ];
        assert_eq!(cells, want);
        let md = doc.export_to_markdown();
        for text in want {
            assert!(md.contains(text), "{text} missing from {md}");
        }
    }

    /// docling#5300 (#1173, `test_ods_offset_table_keeps_unclamped_page_size`,
    /// visible and hidden): an offset table's page reaches its right and
    /// bottom edge, so the exported box is not clamped.
    #[test]
    fn ods_offset_table_keeps_unclamped_page_size() {
        for hidden in [false, true] {
            let display = if hidden {
                r#" table:display="false""#
            } else {
                ""
            };
            let cell = |t: &str| {
                format!(
                    r#"<table:table-cell office:value-type="string"><text:p>{t}</text:p></table:table-cell>"#
                )
            };
            let xml = format!(
                r#"<office:document {NS}><office:body><office:spreadsheet>
                  <table:table table:name="Sheet"{display}>
                    <table:table-row><table:table-cell table:number-columns-repeated="3"/></table:table-row>
                    <table:table-row><table:table-cell/>{}{}</table:table-row>
                    <table:table-row><table:table-cell/>{}{}</table:table-row>
                  </table:table>
                </office:spreadsheet></office:body></office:document>"#,
                cell("a"),
                cell("b"),
                cell("1"),
                cell("2"),
            );
            let doc = convert(&xml, InputFormat::Ods);
            let v: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
            let size = &v["pages"]["1"]["size"];
            assert_eq!(
                (size["width"].as_f64(), size["height"].as_f64()),
                (Some(3.0), Some(3.0)),
                "hidden={hidden}"
            );
            let tables = v["tables"].as_array().unwrap();
            assert_eq!(tables.len(), 1, "hidden={hidden}");
            let bbox = &tables[0]["prov"][0]["bbox"];
            let edges: Vec<f64> = ["l", "t", "r", "b"]
                .iter()
                .map(|k| bbox[k].as_f64().unwrap())
                .collect();
            assert_eq!(edges, [1.0, 1.0, 3.0, 3.0], "hidden={hidden}");
        }
    }

    fn ods_cell(t: &str) -> String {
        format!(
            r#"<table:table-cell office:value-type="string"><text:p>{t}</text:p></table:table-cell>"#
        )
    }

    /// #1599: a sheet hidden by its table style (`table:display` in
    /// `style:table-properties`, where LibreOffice writes it) and the hidden
    /// copy of another workbook's values are on the invisible layer.
    #[test]
    fn ods_sheet_hidden_by_its_style_is_invisible() {
        let xml = format!(
            r#"<office:document {NS}><office:automatic-styles>
                <style:style style:name="ta1" style:family="table"><style:table-properties table:display="true"/></style:style>
                <style:style style:name="ta2" style:family="table"><style:table-properties table:display="false"/></style:style>
                <style:style style:name="ta_extref" style:family="table"><style:table-properties table:display="false"/></style:style>
              </office:automatic-styles><office:body><office:spreadsheet>
                <table:table table:name="Fruit" table:style-name="ta1">
                  <table:table-row>{}{}</table:table-row>
                  <table:table-row>{}{}</table:table-row>
                </table:table>
                <table:table table:name="Codes" table:style-name="ta2">
                  <table:table-row>{}{}</table:table-row>
                </table:table>
                <table:table table:name="'file:///other.ods'#$Sheet1" table:style-name="ta_extref">
                  <table:table-source xlink:href="file:///other.ods" table:table-name="Sheet1" xmlns:xlink="l"/>
                  <table:table-row>{}</table:table-row>
                </table:table>
              </office:spreadsheet></office:body></office:document>"#,
            ods_cell("Fruit"),
            ods_cell("Price"),
            ods_cell("Apple"),
            ods_cell("12"),
            ods_cell("K7"),
            ods_cell("Kiwi"),
            ods_cell("Stored copy"),
        );
        let doc = convert(&xml, InputFormat::Ods);
        let md = doc.export_to_markdown();
        assert!(md.contains("Apple"), "{md}");
        for gone in ["K7", "Kiwi", "Stored copy"] {
            assert!(!md.contains(gone), "{gone} in {md}");
        }
        let v: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let layers: Vec<&str> = v["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["content_layer"].as_str().unwrap())
            .collect();
        assert_eq!(layers, ["body", "invisible", "invisible"]);
    }

    /// #1603: what a sheet loses to the repeat budget or to the table cell
    /// cap is a notice of the result, not only a line on standard error.
    #[test]
    fn ods_cut_repeats_and_columns_are_notices() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:spreadsheet>
                <table:table table:name="Prices">
                  <table:table-row table:number-rows-repeated="60000">{}{}</table:table-row>
                  <table:table-row table:number-rows-repeated="5">{}{}</table:table-row>
                </table:table>
              </office:spreadsheet></office:body></office:document>"#,
            ods_cell("open"),
            ods_cell("north"),
            ods_cell("closed"),
            ods_cell("south"),
        );
        let doc = convert(&xml, InputFormat::Ods);
        assert_eq!(doc.notices.len(), 1, "{:?}", doc.notices);
        let n = &doc.notices[0];
        assert!(
            matches!(
                n.kind,
                docling_core::NoticeKind::PageIncomplete { page_no: 1 }
            ),
            "{n:?}"
        );
        assert!(n.message.contains("\"Prices\""), "{}", n.message);
        assert!(
            n.message.contains("DOCLING_RS_ODS_MAX_REPEATED_CELLS"),
            "{}",
            n.message
        );
        // 59 999 copies requested, 50 000 kept (2 cells each), and 4 of the
        // second row's copies over the spent budget.
        assert!(n.message.contains(" 20006 repeated cells"), "{}", n.message);

        // A 60 000 × 18 region: a cell spanning every row, the rows below
        // covered — columns past 16 are cut, and the sheet says so.
        let mut head = String::from(
            r#"<table:table-cell table:number-rows-spanned="60000" office:value-type="string"><text:p>Item</text:p></table:table-cell>"#,
        );
        for c in 2..=18 {
            head.push_str(&ods_cell(&format!("Column {c}")));
        }
        let xml = format!(
            r#"<office:document {NS}><office:body><office:spreadsheet>
                <table:table table:name="Wide">
                  <table:table-row>{head}</table:table-row>
                  <table:table-row table:number-rows-repeated="59999"><table:covered-table-cell/></table:table-row>
                </table:table>
              </office:spreadsheet></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Ods);
        assert_eq!(doc.notices.len(), 1, "{:?}", doc.notices);
        let n = &doc.notices[0];
        assert!(
            matches!(
                n.kind,
                docling_core::NoticeKind::PageIncomplete { page_no: 1 }
            ),
            "{n:?}"
        );
        assert!(n.message.contains("\"Wide\""), "{}", n.message);
        assert!(
            n.message.contains("columns past 16 dropped"),
            "{}",
            n.message
        );
    }

    /// #1584: each region of a sheet reads its own rows — a region starting
    /// inside a repeated row, and many regions separated by empty rows, keep
    /// their cells.
    #[test]
    fn ods_regions_read_their_own_rows() {
        let mut rows = String::new();
        rows.push_str(&format!(
            r#"<table:table-row table:number-rows-repeated="3">{}</table:table-row><table:table-row><table:table-cell/></table:table-row>"#,
            ods_cell("rep")
        ));
        for i in 0..300 {
            rows.push_str(&format!(
                r#"<table:table-row>{}{}</table:table-row><table:table-row table:number-rows-repeated="2"><table:table-cell table:number-columns-repeated="2"/></table:table-row>"#,
                ods_cell(&format!("k{i}")),
                ods_cell(&format!("v{i}")),
            ));
        }
        let xml = format!(
            r#"<office:document {NS}><office:body><office:spreadsheet>
                <table:table table:name="S">{rows}</table:table>
              </office:spreadsheet></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Ods);
        let v: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let tables = v["tables"].as_array().unwrap();
        assert_eq!(tables.len(), 301);
        let cells = |t: &serde_json::Value| -> Vec<String> {
            t["data"]["table_cells"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["text"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(cells(&tables[0]), ["rep", "rep", "rep"]);
        for (i, t) in tables[1..].iter().enumerate() {
            assert_eq!(cells(t), [format!("k{i}"), format!("v{i}")]);
            let top = t["prov"][0]["bbox"]["t"].as_f64().unwrap();
            assert_eq!(top, (4 + 3 * i) as f64);
        }
    }

    #[test]
    fn typed_values_are_spelled_as_odfdo_does() {
        let durations = [
            ("PT10H30M00S", "10:30:00"),
            ("PT0S", "0:00:00"),
            ("PT25H", "1 day, 1:00:00"),
            ("P2DT1H", "2 days, 1:00:00"),
            ("PT1.5S", "0:00:01.500000"),
        ];
        for (iso, want) in durations {
            assert_eq!(
                super::super::odf::iso_duration_as_timedelta(iso).as_deref(),
                Some(want),
                "{iso}"
            );
        }
    }

    /// A spreadsheet: a `section` group `sheet: {name}` per sheet, each
    /// disconnected data region a table with its cell-range provenance
    /// (top-left origin, `charspan [0, 0]`), typed numbers as their
    /// `office:value`, and the sheet sized by its items' extent as a page.
    #[test]
    fn spreadsheet_tree_has_regions_with_provenance() {
        let xml = format!(
            r#"<office:document {NS}><office:body><office:spreadsheet>
              <table:table table:name="Data">
                <table:table-row><table:table-cell/><table:table-cell office:value-type="string"><text:p>Title</text:p></table:table-cell></table:table-row>
                <table:table-row><table:table-cell table:number-columns-repeated="2"/></table:table-row>
                <table:table-row><table:table-cell/><table:table-cell office:value-type="string"><text:p>Year</text:p></table:table-cell><table:table-cell office:value-type="float" office:value="120"><text:p>120</text:p></table:table-cell></table:table-row>
              </table:table>
            </office:spreadsheet></office:body></office:document>"#
        );
        let doc = convert(&xml, InputFormat::Ods);
        let t = doc.tree.as_ref().expect("tree");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(labels, ["section:sheet: Data", "table", "table"]);
        let prov = |i: usize| {
            t.items[i]
                .prov
                .as_ref()
                .map(|p| (p.bbox, p.bottom_left, p.charspan))
        };
        assert_eq!(prov(1), Some(([1.0, 0.0, 2.0, 1.0], false, [0, 0])));
        assert_eq!(prov(2), Some(([1.0, 2.0, 3.0, 3.0], false, [0, 0])));
        let TreeKind::Table { table, .. } = &t.items[2].kind else {
            panic!()
        };
        assert_eq!(
            table
                .cells
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            ["Year", "120"]
        );
        let page = doc.nodes().iter().find_map(|n| match n {
            Node::PageInfo {
                page_no,
                width,
                height,
            } => Some((*page_no, *width, *height)),
            _ => None,
        });
        assert_eq!(
            page,
            Some((1, 3.0, 3.0)),
            "the largest right and bottom edge"
        );
    }

    /// The tree items of the rich cell group `g`: its runs, flattening an
    /// inline group.
    fn group_runs(t: &ItemTree, g: usize) -> Vec<&TreeItem> {
        let kids: Vec<usize> = (0..t.items.len())
            .filter(|&i| t.items[i].parent == Some(g))
            .collect();
        assert_eq!(kids.len(), 1, "one child under the cell group");
        let k = kids[0];
        if matches!(&t.items[k].kind, TreeKind::Group { label, .. } if label == "inline") {
            (0..t.items.len())
                .filter(|&i| t.items[i].parent == Some(k))
                .map(|i| &t.items[i])
                .collect()
        } else {
            vec![&t.items[k]]
        }
    }

    fn styled_cells(body_tag: &str, cells: &str) -> String {
        format!(
            r#"<office:document {NS} xmlns:xlink="l">
            <office:automatic-styles>
              <style:style style:name="Sub" style:family="text"><style:text-properties style:text-position="sub 58%"/></style:style>
              <style:style style:name="I" style:family="text"><style:text-properties fo:font-style="italic"/></style:style>
              <style:style style:name="B" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
            </office:automatic-styles>
            <office:body><office:{body_tag}><table:table table:name="Sheet1"><table:table-row>{cells}</table:table-row></table:table>
            </office:{body_tag}></office:body></office:document>"#
        )
    }

    /// docling's `test_odt_table_cell_is_rich_only_when_more_than_plain_text`
    /// (docling#4809): a typed one-paragraph cell with a script, italic or
    /// linked run is a rich cell over its runs; a span whose style does not
    /// exist (no formatting) stays a plain cell.
    #[test]
    fn odt_table_cell_is_rich_only_when_more_than_plain_text() {
        let xml = styled_cells(
            "text",
            r#"<table:table-cell office:value-type="string"><text:p>H<text:span text:style-name="Sub">2</text:span>O</text:p></table:table-cell>
               <table:table-cell office:value-type="string"><text:p><text:span text:style-name="I">word</text:span></text:p></table:table-cell>
               <table:table-cell office:value-type="string"><text:p><text:a xlink:href="https://example.com/">site</text:a></text:p></table:table-cell>
               <table:table-cell office:value-type="string"><text:p><text:span text:style-name="none">word</text:span></text:p></table:table-cell>"#,
        );
        let doc = convert(&xml, InputFormat::Odt);
        let t = doc.tree.as_ref().expect("tree");
        let (ti, rich) = t
            .items
            .iter()
            .enumerate()
            .find_map(|(i, it)| match &it.kind {
                TreeKind::Table { rich_cells, .. } => Some((i, rich_cells.clone())),
                _ => None,
            })
            .unwrap();
        let cols: Vec<usize> = rich.iter().map(|&(_, c, _)| c).collect();
        assert_eq!(cols, [0, 1, 2], "the plain span cell stays plain");
        for &(_, _, g) in &rich {
            assert_eq!(t.items[g].parent, Some(ti));
        }
        let script = group_runs(t, rich[0].2);
        assert_eq!(
            script.iter().map(|i| text(i)).collect::<Vec<_>>(),
            ["H", "2", "O"]
        );
        assert!(
            matches!(&script[1].kind, TreeKind::Text { formatting: Some(f), .. }
            if f.script == docling_core::Script::Sub)
        );
        assert!(matches!(&group_runs(t, rich[1].2)[0].kind,
            TreeKind::Text { formatting: Some(f), .. } if f.italic));
        assert!(matches!(&group_runs(t, rich[2].2)[0].kind,
            TreeKind::Text { hyperlink: Some(h), text, .. } if h == "https://example.com/" && text == "site"));
        let html = doc.export_to_html();
        assert!(html.contains("H<sub>2</sub>O"), "got:\n{html}");
    }

    /// docling's `test_ods_singleton_with_formatting_or_link_stays_a_table`,
    /// minus the `treat_singleton_as_text` option we do not have: a sheet
    /// cell with a bold or linked run is a rich cell, its Markdown keeps the
    /// markers; an unstyled span stays plain.
    #[test]
    fn ods_cell_with_formatting_or_link_is_rich() {
        let xml = styled_cells(
            "spreadsheet",
            r#"<table:table-cell office:value-type="string"><text:p><text:span text:style-name="B">bold</text:span></text:p></table:table-cell>
               <table:table-cell office:value-type="string"><text:p><text:a xlink:href="https://example.com/">site</text:a></text:p></table:table-cell>
               <table:table-cell office:value-type="string"><text:p><text:span text:style-name="none">span</text:span></text:p></table:table-cell>"#,
        );
        let doc = convert(&xml, InputFormat::Ods);
        let t = doc.tree.as_ref().expect("tree");
        let rich: Vec<(usize, usize, usize)> = t
            .items
            .iter()
            .find_map(|it| match &it.kind {
                TreeKind::Table { rich_cells, .. } => Some(rich_cells.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(rich.iter().map(|&(_, c, _)| c).collect::<Vec<_>>(), [0, 1]);
        assert!(matches!(&group_runs(t, rich[0].2)[0].kind,
            TreeKind::Text { formatting: Some(f), .. } if f.bold));
        let md = doc.export_to_markdown();
        assert!(
            md.contains("**bold**") && md.contains("[site](https://example.com/)"),
            "got:\n{md}"
        );
        assert!(md.contains("| span"), "got:\n{md}");
    }
}
