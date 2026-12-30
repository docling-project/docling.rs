//! DOCX (Word) backend.
//!
//! A port of docling's `MsWordDocumentBackend`. The walk of
//! `word/document.xml` is in [`super::docx_tree`] — upstream's `_walk_linear`,
//! which builds docling's item tree — and the flat nodes Markdown, LaTeX,
//! Typst and the chunkers read are lowered from that tree
//! ([`super::tree_lower`], #1426). This file holds the package handling and
//! what the walk reads with: styles, numbering and list markers, run text
//! and formatting, table grids, drawings' alt text, notes and comments — the
//! readers `doc.rs`, `odf.rs` and `pptx.rs` share too. The OMML → LaTeX port
//! is in `omml.rs`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use docling_core::{DoclingDocument, PictureImage, Revision, RevisionKind, TrackChanges};
use roxmltree::{Document, Node as XmlNode};

use crate::backend::ooxml::{resolve, Package};
use crate::backend::symbol_fonts::{self, SymbolFont};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

#[derive(Debug, Clone, Copy)]
pub struct DocxBackend {
    /// How tracked changes are read (#851); `None` = docling's reading
    /// (insertions shown, deletions left out, every table row kept).
    pub track_changes: Option<TrackChanges>,
    /// Structured diagrams from the DrawingML drawings (#858): a code item
    /// in that format after a drawing's picture when its connectors name
    /// their end shapes; Mermaid by default.
    pub extract_diagrams: crate::DiagramFormat,
    /// A `w:outlineLvl` — the paragraph's own, else its style's — alone
    /// makes it a heading (docling#4480's `use_outline_level_for_headings`;
    /// on by default).
    pub use_outline_level_for_headings: bool,
}

impl Default for DocxBackend {
    fn default() -> Self {
        DocxBackend {
            track_changes: None,
            extract_diagrams: crate::DiagramFormat::default(),
            use_outline_level_for_headings: true,
        }
    }
}

impl DeclarativeBackend for DocxBackend {
    /// One walk (#1426): docling's item tree ([`super::docx_tree`]) is the
    /// document, and the flat nodes are lowered from it.
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let mut pkg = Package::open(&source.bytes)
            .ok_or_else(|| ConversionError::Parse("docx: bad zip".into()))?;
        pkg.check_limits(&super::ooxml::PackageLimits::from_env())
            .map_err(|e| ConversionError::with_source("docx", e))?;
        // The main part by the package's `officeDocument` relationship
        // (#1236): `word/document2.xml` is read as `word/document.xml`, and
        // the styles, numbering, settings, comments and theme its own
        // relationships name in place of the conventional parts.
        pkg.follow_main_part(
            "word/document.xml",
            &[
                ("/styles", "word/styles.xml"),
                ("/numbering", "word/numbering.xml"),
                ("/settings", "word/settings.xml"),
                ("/comments", "word/comments.xml"),
                ("/theme", "word/theme/theme1.xml"),
            ],
        );
        let document = pkg
            .read("word/document.xml")
            .ok_or_else(|| ConversionError::Parse("docx: no document.xml".into()))?;
        // XML comments and processing instructions are stripped from every
        // part before it is parsed (docling#4584, #1157), the main part's
        // comments kept as notes-layer text after the reviewer comments.
        let mut xml_notes = Vec::new();
        let document = super::ooxml::strip_comments_and_pis_owned(document, Some(&mut xml_notes));
        pkg.strip_comments_and_pis();
        let styles = pkg.read("word/styles.xml").unwrap_or_default();
        let numbering = pkg.read("word/numbering.xml").unwrap_or_default();
        let even_and_odd_headers = even_and_odd_headers(&mut pkg);
        // Hyperlink relationship ids → target URLs.
        let rels = part_rels(&mut pkg, "word/document.xml");

        // Embedded images, by relationship id (for image export).
        let images = pkg.image_rels("word/document.xml", "word");
        let charts = chart_rels(&mut pkg, "word/document.xml");
        // The drawings Office cached for the SmartArt graphics (#1382).
        let smart_art = super::docx_drawingml::smart_art_drawings(&mut pkg, "word/document.xml");
        // The theme's colours and line widths, for the DrawingML shapes
        // (#858) whose fills and outlines reference them.
        let theme = pkg
            .read("word/theme/theme1.xml")
            .map(|xml| super::docx_drawingml::Theme::parse(&xml))
            .unwrap_or_default()
            .with_styles(&styles);

        let sm = parse_styles(&styles);
        let num_levels = parse_numbering(&numbering, &sm.nums);

        // Settle every `mc:AlternateContent` on the chosen branch first
        // (#572), so the walks below see one document without alternatives.
        let document = super::mc::resolve_alternate_content(&document);
        // Hidden text (`w:vanish`, docling#4958) settled the same way: a
        // fully hidden paragraph marked for the `invisible` layer, a hidden
        // run of a shown one cut out.
        let hidden = super::docx_hidden::HiddenStyles::parse(&styles, MAX_STYLE_INHERITANCE_DEPTH);
        let document = super::docx_hidden::resolve_hidden(&document, &hidden, false);
        let dom =
            Document::parse(&document).map_err(|e| ConversionError::with_source("docx", e))?;
        let chunks = alt_chunks(&mut pkg, "word/document.xml", dom.root_element())
            .map_err(|e| ConversionError::with_source("docx", e))?;
        let ctx = Ctx {
            style_names: &sm.names,
            style_nums: &sm.nums,
            style_based: &sm.based,
            style_fonts: &sm.fonts,
            style_outline: &sm.outlines,
            style_bold: &sm.bolds,
            not_paragraph_styles: &sm.not_paragraph,
            num_levels: &num_levels,
            style_left_ind: &sm.left_inds,
            hidden: &hidden,
            rels: &rels,
            images: &images,
            charts: &charts,
            smart_art: &smart_art,
            chunks: &chunks,
            theme: &theme,
            even_and_odd_headers,
            table_depth: std::cell::Cell::new(0),
            bookmarks: &HashMap::new(),
            track_changes: self.track_changes,
            extract_diagrams: self.extract_diagrams,
            outline_headings: self.use_outline_level_for_headings,
        };

        let mut doc = DoclingDocument::new(&source.name);
        let Some(body) = dom.descendants().find(|n| n.has_tag_name("body")) else {
            return Ok(doc);
        };
        // The bookmarks' destinations (#849), for both walks' internal links.
        let bookmarks = bookmark_targets(body, &ctx);
        let ctx = ctx.with_bookmarks(&bookmarks);
        // Reviewer comments, by docx `w:id` in `word/comments.xml` order — the
        // order they become `comment_section` groups below, which is the order
        // `Node::Commented` indices refer to.
        let comments = parse_comments(&mut pkg);
        // One walk (#1426): docling's item tree — a port of upstream's own
        // walk, `_walk_linear` ([`super::docx_tree`]) — is the document:
        // the JSON, HTML, Pandoc and DocLang exports serialize it, and the
        // flat nodes Markdown / LaTeX / Typst / the chunkers read are
        // lowered from it ([`super::tree_lower`]), so the two descriptions
        // cannot drift apart. There is no second walk.
        let tree = super::docx_tree::build_tree(&mut pkg, body, &ctx, &comments, &xml_notes);
        doc.tree = Some(tree);
        super::lower::lower_tree(&mut doc, docling_core::tree::TreeFlavor::Office);
        Ok(doc)
    }
}

/// The header/footer parts a document uses, in docling's emission order —
/// `(kind, part name)` with `kind` = `"page header"` / `"page footer"`, each
/// part once (see [`add_header_footer`]).
pub(super) fn header_footer_parts(body: XmlNode, ctx: &Ctx) -> Vec<(&'static str, String)> {
    let doc_rels = ctx.rels;
    let sect_prs: Vec<XmlNode> = body
        .descendants()
        .filter(|n| n.has_tag_name("sectPr"))
        .collect();
    let mut effective: HashMap<(&str, String), String> = HashMap::new();
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for sect in sect_prs.iter() {
        for r in sect.children().filter(XmlNode::is_element) {
            let kind = match r.tag_name().name() {
                "headerReference" => "hdr",
                "footerReference" => "ftr",
                _ => continue,
            };
            let ty = attr(r, "type").unwrap_or("default").to_string();
            if let Some(id) = attr(r, "id") {
                effective.insert((kind, ty), id.to_string());
            }
        }
        let title_pg = sect.children().any(|n| {
            n.has_tag_name("titlePg")
                && attr(n, "val") != Some("false")
                && attr(n, "val") != Some("0")
        });
        for kind in ["hdr", "ftr"] {
            // A part Word actually shows: the first page's with `titlePg`,
            // the regular (odd) one, and the even pages' when the document
            // distinguishes them — without `evenAndOddHeaders` an `even`
            // reference is a leftover Word ignores, so it is skipped here too.
            let types: &[&str] = match (title_pg, ctx.even_and_odd_headers) {
                (true, true) => &["first", "default", "even"],
                (true, false) => &["first", "default"],
                (false, true) => &["default", "even"],
                (false, false) => &["default"],
            };
            for ty in types {
                let Some(rid) = effective.get(&(kind, ty.to_string())) else {
                    continue;
                };
                let Some(part) = doc_rels.get(rid) else {
                    continue;
                };
                if !emitted.insert(part.clone()) {
                    continue;
                }
                let name = if kind == "hdr" {
                    "page header"
                } else {
                    "page footer"
                };
                out.push((name, part.clone()));
            }
        }
    }
    out
}

/// `word/settings.xml`'s `<w:evenAndOddHeaders/>` (#590): whether the
/// document shows different headers/footers on even pages — only then do the
/// sections' `w:type="even"` references mean anything to Word.
fn even_and_odd_headers(pkg: &mut Package) -> bool {
    let Some(xml) = pkg.read("word/settings.xml") else {
        return false;
    };
    let Ok(dom) = Document::parse(&xml) else {
        return false;
    };
    dom.descendants()
        .find(|n| n.has_tag_name("evenAndOddHeaders"))
        .is_some_and(|n| on_off(attr(n, "val")))
}

/// One footnote / endnote body ([`visit_notes`]).
pub(super) struct DocxNote<'a, 'i> {
    /// `footnote` or `endnote` — which reference element calls it.
    pub(super) kind: &'static str,
    /// The note's `w:id`.
    pub(super) id: String,
    /// Its non-blank paragraphs' plain texts, joined with one space.
    pub(super) text: String,
    /// Those paragraphs, for a reading with formatting and links.
    pub(super) paragraphs: Vec<XmlNode<'a, 'i>>,
}

impl DocxNote<'_, '_> {
    /// Whether a paragraph of the note holds a hyperlink with a target —
    /// docling#5322's test for reading the note as an inline group.
    pub(super) fn has_link(&self, ctx: &Ctx) -> bool {
        self.paragraphs.iter().any(|p| {
            p.descendants()
                .any(|n| n.has_tag_name("hyperlink") && hyperlink_target(n, ctx).is_some())
        })
    }
}

/// Every footnote and endnote body, in part order (footnotes, then
/// endnotes) and document order — docling's `_add_footnotes_and_endnotes`
/// (docling#4374): the parts are reached through the document's FOOTNOTES /
/// ENDNOTES relationships, the `separator` / `continuationSeparator` /
/// `continuationNotice` placeholders Word writes into every document are
/// skipped, and a note's non-blank paragraphs — at any depth, so a table in
/// the note counts, read through the inline wrappers (a tracked insertion,
/// a content control) like a body paragraph, docling#4735 — make its body.
/// The note's kind (`footnote` / `endnote`) and `w:id` come along: a body
/// `w:footnoteReference` / `w:endnoteReference` names it by those (#538).
/// `visit` gets each note with a [`Ctx`] for its part (docling#5322,
/// #1160): the part's own relationships, so a link in a note resolves
/// against `footnotes.xml.rels`, not the document's.
pub(super) fn visit_notes(pkg: &mut Package, ctx: &Ctx, mut visit: impl FnMut(DocxNote, &Ctx)) {
    const SKIP_TYPES: [&str; 3] = ["separator", "continuationSeparator", "continuationNotice"];
    for (rel_suffix, tag) in [("/footnotes", "footnote"), ("/endnotes", "endnote")] {
        let Some(part) = pkg
            .rels_for("word/document.xml")
            .into_iter()
            .find(|r| r.rel_type.ends_with(rel_suffix))
            .map(|r| super::ooxml::resolve("word", &r.target))
        else {
            continue;
        };
        let Some(xml) = pkg.read(&part) else {
            continue;
        };
        let xml = super::mc::resolve_alternate_content(&xml);
        let xml = super::docx_hidden::resolve_hidden(&xml, ctx.hidden, true);
        let Ok(dom) = Document::parse(&xml) else {
            eprintln!("docling: failed to parse {tag}s part");
            continue;
        };
        let rels = part_rels(pkg, &part);
        let images = pkg.image_rels(&part, "word");
        let charts = chart_rels(pkg, &part);
        let smart_art = super::docx_drawingml::smart_art_drawings(pkg, &part);
        // A note is read by its paragraphs; a chunk has no place in one.
        let no_chunks = HashMap::new();
        let note_ctx = ctx.for_part(&rels, &images, &charts, &smart_art, &no_chunks);
        for note in dom
            .root_element()
            .children()
            .filter(|n| n.has_tag_name(tag))
        {
            if attr(note, "type").is_some_and(|t| SKIP_TYPES.contains(&t)) {
                continue;
            }
            let (paragraphs, texts): (Vec<_>, Vec<_>) = note
                .descendants()
                .filter(|n| n.has_tag_name("p"))
                .map(|p| (p, plain_paragraph_text(p).trim().to_string()))
                .filter(|(_, t)| !t.is_empty())
                .unzip();
            if !texts.is_empty() {
                visit(
                    DocxNote {
                        kind: tag,
                        id: attr(note, "id").unwrap_or_default().to_string(),
                        text: texts.join(" "),
                        paragraphs,
                    },
                    &note_ctx,
                );
            }
        }
    }
}

/// A part's relationship id → target map: hyperlink targets verbatim, every
/// other target resolved against `word/`. A fragment-only target
/// (`Target="#_Procédures_spéciales"`, an internal bookmark reference some
/// generators write as a relationship) is dropped, as docling 2.128 strips
/// those `Relationship` elements before python-docx opens the package
/// (docling#4243 — resolved as a part name they made it fail to load): the
/// hyperlink keeps its text and carries no target.
pub(super) fn part_rels(pkg: &mut Package, part: &str) -> HashMap<String, String> {
    pkg.rels_for(part)
        .iter()
        .filter(|r| !r.target.starts_with('#'))
        .map(|r| {
            let t = if r.rel_type.ends_with("/hyperlink") {
                r.target.clone()
            } else {
                resolve("word", &r.target)
            };
            (r.id.clone(), t)
        })
        .collect()
}

/// What a `w:altChunk` brings in (#1520): a part in another format, which
/// Word converts into the document when it opens it.
pub(super) enum AltChunk {
    /// An HTML page, the root page of an MHTML archive included.
    Html(String),
    /// Plain text, a paragraph a line.
    Text(String),
    /// Not read, and why.
    Skipped(String),
}

/// The chunks the `w:altChunk` elements under `root` name, by relationship
/// id. Each is converted once per element naming it, so their sizes count
/// once per reference against the package's limit, as a repeated slide's do
/// (docling#5602). A part outside the package is never fetched.
pub(super) fn alt_chunks(
    pkg: &mut Package,
    part: &str,
    root: XmlNode,
) -> Result<HashMap<String, AltChunk>, docling_core::LimitExceeded> {
    let ids: Vec<&str> = root
        .descendants()
        .filter(|n| n.has_tag_name("altChunk"))
        .filter_map(|n| attr(n, "id"))
        .collect();
    let mut chunks = HashMap::new();
    if ids.is_empty() {
        return Ok(chunks);
    }
    let base = part.rsplit_once('/').map_or("", |(dir, _)| dir);
    let rels: HashMap<String, (String, bool)> = pkg
        .rels_for(part)
        .into_iter()
        .map(|r| (r.id, (resolve(base, &r.target), r.external)))
        .collect();
    let parts: Vec<String> = ids
        .iter()
        .filter_map(|id| rels.get(*id).map(|(part, _)| part.clone()))
        .collect();
    pkg.check_reference_total(&parts, &super::ooxml::PackageLimits::from_env())?;
    let types = pkg.read("[Content_Types].xml").unwrap_or_default();
    for id in ids {
        if chunks.contains_key(id) {
            continue;
        }
        let chunk = match rels.get(id) {
            None => AltChunk::Skipped("its relationship is missing".into()),
            Some((_, true)) => AltChunk::Skipped("it is outside the document".into()),
            Some((part, false)) => read_alt_chunk(pkg, part, &types),
        };
        chunks.insert(id.to_string(), chunk);
    }
    Ok(chunks)
}

fn read_alt_chunk(pkg: &mut Package, part: &str, types: &str) -> AltChunk {
    let Some(bytes) = pkg.read_bytes(part) else {
        return AltChunk::Skipped(format!("{part} cannot be read"));
    };
    // The type without its parameters (`text/html; charset=utf-8`); a part
    // of no stated or a generic type goes by its extension.
    let declared = super::ooxml::content_type(types, part).unwrap_or_default();
    let media = declared.split(';').next().unwrap_or("").trim();
    let media = media.to_ascii_lowercase();
    let ext = part.rsplit_once('.').map_or("", |(_, ext)| ext);
    let ext = ext.to_ascii_lowercase();
    let kind = match (media.as_str(), ext.as_str()) {
        ("text/html" | "application/xhtml+xml", _) => "html",
        ("message/rfc822" | "multipart/related" | "application/x-mimearchive", _) => "mht",
        ("text/plain", _) => "txt",
        ("" | "application/octet-stream" | "application/xml", "html" | "htm" | "xhtml") => "html",
        ("" | "application/octet-stream", "mht" | "mhtml") => "mht",
        ("" | "application/octet-stream", "txt") => "txt",
        _ => "",
    };
    match kind {
        "html" => AltChunk::Html(super::html::decode_html_bytes(&bytes).into_owned()),
        "mht" => match super::mhtml::root_html(&bytes) {
            Some(html) => AltChunk::Html(html),
            None => AltChunk::Skipped(format!("{part} has no HTML page")),
        },
        "txt" => AltChunk::Text(super::html::decode_html_bytes(&bytes).into_owned()),
        _ if declared.is_empty() => AltChunk::Skipped(format!("{part} is of an unknown type")),
        _ => AltChunk::Skipped(format!("{part} is {declared}, which is not read here")),
    }
}

/// Parse `word/comments.xml` into `(w:id, note)` pairs, the note being
/// docling's `[author: {author} ({initials}), time: {iso}]: {text}` (the
/// author/initials parts drop out when absent). Empty when the part is missing.
pub(super) fn parse_comments(pkg: &mut Package) -> Vec<(String, String)> {
    let Some(xml) = pkg.read("word/comments.xml") else {
        return Vec::new();
    };
    let xml = super::mc::resolve_alternate_content(&xml);
    let Ok(dom) = Document::parse(&xml) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for c in dom.descendants().filter(|n| n.has_tag_name("comment")) {
        let author = attr(c, "author").unwrap_or("").trim();
        let initials = attr(c, "initials").unwrap_or("").trim();
        let date = attr(c, "date").map(format_comment_date).unwrap_or_default();
        let text: String = c.descendants().filter_map(flat_text).collect();
        let head = if author.is_empty() {
            format!("[time: {date}]")
        } else if initials.is_empty() {
            format!("[author: {author}, time: {date}]")
        } else {
            format!("[author: {author} ({initials}), time: {date}]")
        };
        let id = attr(c, "id").unwrap_or("").to_string();
        out.push((id, format!("{head}: {text}")));
    }
    out
}

/// OOXML comment dates use e.g. `2026-01-04T05:48:07Z`; docling normalizes them
/// to `2026-01-04T05:48:07.000+00:00` (millisecond precision, explicit offset).
fn format_comment_date(raw: &str) -> String {
    let base = raw.strip_suffix('Z').unwrap_or(raw);
    let with_ms = if base.contains('.') {
        base.to_string()
    } else {
        format!("{base}.000")
    };
    if raw.ends_with('Z') {
        format!("{with_ms}+00:00")
    } else {
        with_ms
    }
}

pub(super) struct Ctx<'a> {
    pub(super) style_names: &'a HashMap<String, String>,
    /// styleId -> the style's *own* `numPr` parts (`numId`, `ilvl`), each
    /// optional — resolved through `basedOn` by [`style_numbering`].
    pub(super) style_nums: &'a HashMap<String, (Option<String>, Option<i64>)>,
    pub(super) style_based: &'a HashMap<String, String>, // styleId -> basedOn styleId
    pub(super) style_fonts: &'a HashMap<String, String>, // styleId -> lowercased ascii font
    pub(super) style_outline: &'a HashMap<String, u8>,   // styleId -> 1-indexed outlineLvl
    /// styleId → the style's *own* `w:rPr/w:b` as python-docx's `font.bold`
    /// reads it (`true`/`false`; absent = not set) — the item tree's
    /// `_get_format_from_run` climbs the paragraph style chain for bold.
    pub(super) style_bold: &'a HashMap<String, bool>,
    /// The style ids a `w:pStyle` cannot name (#865): see
    /// [`paragraph_style_id`].
    pub(super) not_paragraph_styles: &'a HashSet<String>,
    pub(super) num_levels: &'a HashMap<(String, i64), NumLevel>, // (numId, ilvl) -> level props
    /// styleId → the first `w:pPr/w:ind` left indentation on the style's
    /// `basedOn` chain (twips; `None` = none sets one), and `""` → the
    /// default paragraph style's — see [`list_left_indent`].
    pub(super) style_left_ind: &'a HashMap<String, Option<i64>>,
    /// The styles' hidden-text settings (docling#4958) a header, footer or
    /// notes part is resolved with — see `docx_hidden`.
    pub(super) hidden: &'a super::docx_hidden::HiddenStyles,
    pub(super) rels: &'a HashMap<String, String>,
    pub(super) images: &'a HashMap<String, PictureImage>, // image relationship id -> extracted image
    /// Native charts by relationship id: `(classified kind, title, data grid)`
    /// parsed from the `word/charts/*.xml` parts (docling PR #3809).
    pub(super) charts: &'a HashMap<String, (String, Option<String>, docling_core::Table)>,
    /// `word/theme/theme1.xml` (#858): the scheme colours and line widths
    /// a DrawingML shape's style references resolve through.
    pub(super) theme: &'a super::docx_drawingml::Theme,
    /// The part's SmartArt graphics with the drawings Office cached for
    /// them (#1382), by the `r:dm` relationship id of their data.
    pub(super) smart_art: &'a super::docx_drawingml::SmartArt,
    /// The part's `w:altChunk` contents by relationship id (#1520).
    pub(super) chunks: &'a HashMap<String, AltChunk>,
    /// `word/settings.xml` has `<w:evenAndOddHeaders/>`: the sections' even-page
    /// headers/footers are in use (#590).
    pub(super) even_and_odd_headers: bool,
    /// Nesting depth of the table being parsed (a table inside a cell inside a
    /// table …), bounded by [`MAX_TABLE_DEPTH`]: `parse_table_with` recurses
    /// per level, and a 35 KB file with 2 000 tables nested one inside the next
    /// overflowed the stack — an abort, not an error.
    pub(super) table_depth: std::cell::Cell<u32>,
    /// Bookmark name → the link destination's identifier (#849), from
    /// [`bookmark_targets`]: what a `w:hyperlink w:anchor` resolves to.
    pub(super) bookmarks: &'a HashMap<String, String>,
    /// The tracked-changes policy (#851); `None` = docling's reading.
    pub(super) track_changes: Option<TrackChanges>,
    /// The diagram extraction (#858); `DiagramFormat::None` = pictures alone.
    pub(super) extract_diagrams: crate::DiagramFormat,
    /// `use_outline_level_for_headings` (docling#4480): an outline level
    /// alone promotes a style that is not named a heading.
    pub(super) outline_headings: bool,
}

impl<'a> Ctx<'a> {
    /// The context for a header/footer part: the document's style and
    /// numbering maps with the part's own relationships, images and charts.
    pub(super) fn for_part(
        &self,
        rels: &'a HashMap<String, String>,
        images: &'a HashMap<String, PictureImage>,
        charts: &'a HashMap<String, (String, Option<String>, docling_core::Table)>,
        smart_art: &'a super::docx_drawingml::SmartArt,
        chunks: &'a HashMap<String, AltChunk>,
    ) -> Ctx<'a> {
        Ctx {
            style_names: self.style_names,
            style_nums: self.style_nums,
            style_based: self.style_based,
            style_fonts: self.style_fonts,
            style_outline: self.style_outline,
            style_bold: self.style_bold,
            not_paragraph_styles: self.not_paragraph_styles,
            num_levels: self.num_levels,
            style_left_ind: self.style_left_ind,
            hidden: self.hidden,
            rels,
            images,
            charts,
            smart_art,
            chunks,
            theme: self.theme,
            even_and_odd_headers: self.even_and_odd_headers,
            table_depth: std::cell::Cell::new(0),
            bookmarks: self.bookmarks,
            track_changes: self.track_changes,
            extract_diagrams: self.extract_diagrams,
            outline_headings: self.outline_headings,
        }
    }

    /// The view the runs are read in (#851): `accept` unless asked
    /// otherwise — docling's reading.
    pub(super) fn policy(&self) -> TrackChanges {
        self.track_changes.unwrap_or_default()
    }

    /// This context with the document's bookmarks resolved (#849) — they
    /// need the style maps to tell a heading's bookmark from a body one, so
    /// the map is built from a context without them first.
    pub(super) fn with_bookmarks(&self, bookmarks: &'a HashMap<String, String>) -> Ctx<'a> {
        Ctx {
            bookmarks,
            ..self.for_part(
                self.rels,
                self.images,
                self.charts,
                self.smart_art,
                self.chunks,
            )
        }
    }
}

/// Whether a table row stays under the tracked-changes policy (#851): a
/// row Word marks inserted (`w:trPr/w:ins`) goes under `reject`, one marked
/// deleted (`w:trPr/w:del`) under an explicit `accept`; without a policy
/// every row stays, as docling reads it.
pub(super) fn row_kept(tr: XmlNode, ctx: &Ctx) -> bool {
    let Some(policy) = ctx.track_changes else {
        return true;
    };
    let marked = |tag: &str| {
        tr.children()
            .find(|n| n.has_tag_name("trPr"))
            .is_some_and(|pr| pr.children().any(|n| n.has_tag_name(tag)))
    };
    match policy {
        TrackChanges::Accept => !marked("del"),
        TrackChanges::Reject => !marked("ins"),
        TrackChanges::All => true,
    }
}

/// The revision a `w:ins` / `w:del` / `w:moveTo` / `w:moveFrom` wrapper
/// marks its runs with (#851): the kind, the reviewer and the date.
pub(super) fn revision_of(wrapper: XmlNode, kind: RevisionKind) -> Revision {
    Revision {
        kind,
        author: attr(wrapper, "author").map(str::to_string),
        date: attr(wrapper, "date").map(str::to_string),
    }
}

/// Word's bookmark at the cursor (`_GoBack`): never a link target.
const DUMMY_BOOKMARKS: [&str; 1] = ["_GoBack"];

/// Is `p` a heading or title paragraph — the style checks both walks make,
/// without the numbering / text they add.
pub(super) fn is_heading_paragraph(p: XmlNode, ctx: &Ctx) -> bool {
    let style_id = paragraph_style_id(p, ctx);
    let style_name = ctx
        .style_names
        .get(style_id)
        .map(String::as_str)
        .unwrap_or(style_id);
    named_heading_level(style_id, style_name, ctx).is_some()
        || (ctx.outline_headings
            && outline_level(p, style_id, ctx).is_some_and(|l| (1..=9).contains(&l)))
        || is_title_style(style_id, style_name, ctx)
}

/// The paragraph a bookmark start belongs to (#849): the one it sits in,
/// else — Word writes a bookmark around a whole table or paragraph at the
/// body level — the next paragraph in document order.
fn bookmark_paragraph<'a, 'i>(start: XmlNode<'a, 'i>) -> Option<XmlNode<'a, 'i>> {
    if let Some(p) = start.ancestors().find(|n| n.has_tag_name("p")) {
        return Some(p);
    }
    start
        .next_siblings()
        .skip(1)
        .filter(XmlNode::is_element)
        .find_map(|n| {
            if n.has_tag_name("p") {
                Some(n)
            } else {
                n.descendants().find(|d| d.has_tag_name("p"))
            }
        })
}

/// Every bookmark of the document, name → the identifier its destination
/// is written with (#849). A bookmark in a heading takes the heading's
/// Pandoc auto-identifier (`Target section` → `target-section`), so
/// `pandoc -f json` and `pandoc -f docx` agree on the link; one in body
/// text or a table cell keeps its own name (Pandoc's choice, too), its
/// characters outside letters, digits, `_`, `-`, `.` replaced by `-`. Two
/// bookmarks on one heading share its identifier; an identifier a second
/// destination would repeat gets `-1`, `-2`, … (Pandoc's rule), so every
/// identifier names exactly one destination. `_GoBack` is skipped.
pub(super) fn bookmark_targets(body: XmlNode, ctx: &Ctx) -> HashMap<String, String> {
    let mut by_name = HashMap::new();
    let mut taken: HashSet<String> = HashSet::new();
    let mut heading_ids: HashMap<roxmltree::NodeId, String> = HashMap::new();
    for start in body
        .descendants()
        .filter(|n| n.has_tag_name("bookmarkStart"))
    {
        let Some(name) = attr(start, "name").filter(|n| !n.is_empty()) else {
            continue;
        };
        if DUMMY_BOOKMARKS.contains(&name) || by_name.contains_key(name) {
            continue;
        }
        let Some(p) = bookmark_paragraph(start) else {
            continue;
        };
        if is_heading_paragraph(p, ctx) {
            if let Some(id) = heading_ids.get(&p.id()) {
                by_name.insert(name.to_string(), id.clone());
                continue;
            }
        }
        let base = if is_heading_paragraph(p, ctx) {
            docling_core::pandoc::auto_identifier(&plain_paragraph_text(p))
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
        if is_heading_paragraph(p, ctx) {
            heading_ids.insert(p.id(), id.clone());
        }
        by_name.insert(name.to_string(), id);
    }
    by_name
}

/// The identifiers of the bookmarks that start in `p` — inside it, or just
/// before it at the body / cell level (see [`bookmark_paragraph`]) — in
/// document order, each once (#849).
pub(super) fn paragraph_anchors(p: XmlNode, ctx: &Ctx) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |start: XmlNode| {
        if let Some(id) = attr(start, "name").and_then(|n| ctx.bookmarks.get(n)) {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
    };
    // Body-level bookmarks between the previous paragraph and this one.
    let before: Vec<XmlNode> = p
        .prev_siblings()
        .filter(XmlNode::is_element)
        .take_while(|n| {
            matches!(
                n.tag_name().name(),
                "bookmarkStart" | "bookmarkEnd" | "proofErr" | "permStart" | "permEnd"
            )
        })
        .filter(|n| n.has_tag_name("bookmarkStart"))
        .collect();
    for start in before.into_iter().rev() {
        push(start);
    }
    for start in p.descendants().filter(|n| n.has_tag_name("bookmarkStart")) {
        push(start);
    }
    out
}

/// A `w:hyperlink`'s target (#849): the relationship `r:id` names when it
/// resolves; else the bookmark `w:anchor` names, as `#id`. A relationship
/// the part lacks and a bookmark the document lacks are diagnosed under
/// `DOCLING_RS_DEBUG` and leave the text unlinked — never a failed
/// conversion. With both present (Word writes both for a link into another
/// file's bookmark) the file is the destination and the bookmark its
/// fragment: `manual.docx#Installation`, `https://example.org/guide#top` —
/// docling's `_get_hyperlink_target` (docling#5249, #1159); the fragment
/// used to be dropped.
pub(super) fn hyperlink_target(h: XmlNode, ctx: &Ctx) -> Option<String> {
    if let Some(id) = attr(h, "id") {
        match ctx.rels.get(id).filter(|t| !t.is_empty()) {
            Some(target) => {
                return Some(match attr(h, "anchor").filter(|a| !a.is_empty()) {
                    Some(fragment) => format!("{target}#{fragment}"),
                    None => target.clone(),
                })
            }
            None => docling_core::debug_log!("docx: hyperlink relationship {id} is missing"),
        }
    }
    let anchor = attr(h, "anchor").filter(|a| !a.is_empty())?;
    match ctx.bookmarks.get(anchor) {
        Some(id) => Some(format!("#{id}")),
        None => {
            docling_core::debug_log!("docx: hyperlink anchor {anchor:?} names no bookmark");
            None
        }
    }
}

/// Deepest table nesting parsed; anything deeper is dropped. Word itself
/// renders a handful of levels — real documents stop at two or three.
pub(super) const MAX_TABLE_DEPTH: u32 = 64;

/// The alt text of the picture an `<a:blip>` or `<v:imagedata>` belongs to
/// (#676): a DrawingML picture's `wp:docPr` (the drawing's document
/// properties, where Word keeps "Alt Text"), else its `pic:cNvPr`; a VML
/// shape's `alt` attribute.
pub(super) fn drawing_alt(image_ref: XmlNode) -> Option<String> {
    fn props<'a, 'input>(n: XmlNode<'a, 'input>, name: &str) -> Option<XmlNode<'a, 'input>> {
        n.children().find(|c| c.has_tag_name(name))
    }
    for a in image_ref.ancestors() {
        if a.has_tag_name("inline") || a.has_tag_name("anchor") {
            if let Some(text) = props(a, "docPr").and_then(super::ooxml::alt_text_of) {
                return Some(text);
            }
        }
        if a.has_tag_name("pic") {
            if let Some(text) = props(a, "nvPicPr")
                .and_then(|n| props(n, "cNvPr"))
                .and_then(super::ooxml::alt_text_of)
            {
                return Some(text);
            }
        }
        if a.has_tag_name("shape") {
            return attr(a, "alt")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
        }
        if a.has_tag_name("p") {
            break;
        }
    }
    None
}

/// The size a DrawingML picture is displayed at (#834): the `wp:extent` of
/// the `wp:inline` / `wp:anchor` an `<a:blip>` sits in, EMU → inches
/// (914 400 EMU to the inch). `None` for VML and for a drawing without one.
pub(super) fn drawing_extent(image_ref: XmlNode) -> Option<[f32; 2]> {
    let holder = image_ref
        .ancestors()
        .take_while(|a| !a.has_tag_name("p"))
        .find(|a| a.has_tag_name("inline") || a.has_tag_name("anchor"))?;
    let extent = holder.children().find(|c| c.has_tag_name("extent"))?;
    let emu = |name: &str| attr(extent, name)?.parse::<f64>().ok();
    let (cx, cy) = (emu("cx")?, emu("cy")?);
    (cx > 0.0 && cy > 0.0).then(|| [(cx / 914_400.0) as f32, (cy / 914_400.0) as f32])
}

/// `image` with the display size of the drawing `image_ref` belongs to.
pub(super) fn with_extent(image: Option<PictureImage>, image_ref: XmlNode) -> Option<PictureImage> {
    image.map(|mut img| {
        img.display_size = drawing_extent(image_ref);
        img
    })
}

/// Parse every chart part related to `part`: relationship id →
/// `(classified kind, title, data grid from the embedded caches)`.
pub(super) fn chart_rels(
    pkg: &mut Package,
    part: &str,
) -> HashMap<String, (String, Option<String>, docling_core::Table)> {
    let dir = part
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or("")
        .to_string();
    let rels: Vec<(String, String)> = pkg
        .rels_for(part)
        .iter()
        .filter(|r| r.rel_type.ends_with("/chart"))
        .map(|r| (r.id.clone(), resolve(&dir, &r.target)))
        .collect();
    rels.into_iter()
        .filter_map(|(id, path)| {
            let spec = pkg
                .read(&path)
                .as_deref()
                .and_then(crate::backend::xlsx_drawings::parse_chart)?;
            let table = crate::backend::xlsx_drawings::chart_table_from_caches(&spec)?;
            Some((id, (spec.kind.to_string(), spec.title, table)))
        })
        .collect()
}

pub(super) fn in_textbox(n: XmlNode) -> bool {
    n.ancestors()
        .any(|a| a.has_tag_name("txbxContent") || a.has_tag_name("textbox"))
}

/// An attribute by *local* name, ignoring its namespace (OOXML attributes are
/// namespaced, e.g. `w:val`, which roxmltree's bare `attribute()` won't match).
pub(super) fn attr<'a>(node: XmlNode<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

/// Prepend a multilevel heading number (`1`, `1.1`, `2`, …) to a numbered
/// heading at docling level `level` (1-indexed), maintaining per-level counters.
/// Mirrors docling's `_add_heading` numbering: bump this level, zero deeper
/// consecutive levels, then walk up prefixing each ancestor's counter (filling a
/// skipped `0` ancestor with `1`, the "no empty sublevels" rule).
pub(super) fn numbered_heading_text(
    headers: &mut HashMap<u8, u64>,
    level: u8,
    text: &str,
) -> String {
    *headers.entry(level).or_insert(0) += 1;
    let mut out = format!("{} {}", headers[&level], text);

    let mut next = level + 1;
    while headers.contains_key(&next) {
        headers.insert(next, 0);
        next += 1;
    }

    let mut prev = level.wrapping_sub(1);
    while prev >= 1 && headers.contains_key(&prev) {
        let c = headers.get_mut(&prev).unwrap();
        if *c == 0 {
            *c = 1;
        }
        out = format!("{}.{}", *c, out);
        prev = prev.wrapping_sub(1);
    }
    out
}

/// A paragraph style and its `basedOn` ancestors, nearest first — bounded
/// by [`MAX_STYLE_DEPTH`], a cycle or a dangling reference ending the walk.
pub(super) fn style_chain<'a>(style_id: &'a str, ctx: &'a Ctx) -> Vec<&'a str> {
    let mut chain = Vec::new();
    let mut sid = style_id;
    while !sid.is_empty() && chain.len() < MAX_STYLE_DEPTH && !chain.contains(&sid) {
        chain.push(sid);
        match ctx.style_based.get(sid) {
            Some(parent) => sid = parent,
            None => break,
        }
    }
    chain
}

/// The labels heading detection reads for a style (#841): its id and
/// display name, then each `basedOn` ancestor's, nearest first — docling's
/// `_get_label_and_level` stops after one hop, so a corporate
/// "SubSectionTitleL2" based on "SectionTitleL2" based on Heading 2 was body
/// text for it (the `.doc` backend walks the whole chain since #824; the
/// two formats now read the same document alike).
pub(super) fn heading_labels<'a>(
    style_id: &'a str,
    style_name: &'a str,
    ctx: &'a Ctx,
) -> Vec<&'a str> {
    let mut labels = Vec::new();
    for (i, sid) in style_chain(style_id, ctx).into_iter().enumerate() {
        // An explicit body-text outline (`w:outlineLvl` 9, stored as 10)
        // ends the climb: the style itself keeps docling's name check (a
        // built-in "heading 2" opted out of the outline is still named so),
        // but a style that opts out is not a heading through what it is
        // based on, and nothing above it is read — the `.doc` backend's rule.
        let body_text = ctx.style_outline.get(sid) == Some(&10);
        if i > 0 && body_text {
            break;
        }
        labels.push(sid);
        let name = if i == 0 {
            Some(style_name)
        } else {
            ctx.style_names.get(sid).map(String::as_str)
        };
        labels.extend(name);
        if body_text {
            break;
        }
    }
    labels
}

/// The 1-indexed `w:outlineLvl` a style resolves to: its own, else the
/// nearest `basedOn` ancestor's (#841 — docling reads the style's own only;
/// the `.doc` backend inherits it since #824). An explicit level on the way
/// up, OOXML's body-text 9 included (stored as 10 here, outside the heading
/// range the callers keep), ends the walk: a style that opts out of the
/// outline is body text whatever it is based on.
pub(super) fn inherited_outline(style_id: &str, ctx: &Ctx) -> Option<u8> {
    style_chain(style_id, ctx)
        .into_iter()
        .find_map(|sid| ctx.style_outline.get(sid).copied())
}

/// The 1-indexed `w:outlineLvl` a paragraph resolves to (docling#4129,
/// #1158): its own direct `pPr/w:outlineLvl` first, else its style's
/// ([`inherited_outline`]). A paragraph-level 9 — OOXML's body text, stored
/// as 10 like the style's — masks the style's level: the callers keep only
/// 1–9, so such a paragraph is a heading by its style *name* alone.
pub(super) fn outline_level(p: XmlNode, style_id: &str, ctx: &Ctx) -> Option<u8> {
    p.children()
        .find(|n| n.has_tag_name("pPr"))
        .and_then(|ppr| ppr.children().find(|n| n.has_tag_name("outlineLvl")))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse::<u8>().ok())
        .map(|l| l.saturating_add(1))
        .or_else(|| inherited_outline(style_id, ctx))
}

/// Markdown heading level from a paragraph style, by name — the name path of
/// docling's `_get_label_and_level` (#270 tail: custom styles without
/// `w:outlineLvl`). The style *id*, its display name, and their `basedOn`
/// counterparts up the chain ([`heading_labels`]; docling stops at one hop,
/// #841) are checked in that order for a "heading" substring (docling's
/// `is_heading`), and the FIRST label containing it decides alone —
/// upstream returns straight out of `_get_heading_and_level`, so later labels
/// never rescue an unparseable one. That is what promotes a custom style whose
/// only heading marker is its ancestry ("MyStyle" based on "Heading 2") or its
/// id ("Heading1" with a localized display name and no outline level).
///
/// docling renders a heading at level `N` as `#`×(N+1) and a Title as `#`; so
/// "heading 1" → `##`, an exact "title" name → `#`.
fn named_heading_level(style_id: &str, style_name: &str, ctx: &Ctx) -> Option<u8> {
    if style_name.eq_ignore_ascii_case("title") {
        return Some(1);
    }
    for label in heading_labels(style_id, style_name, ctx) {
        if label.to_ascii_lowercase().contains("heading") {
            return heading_label_level(label);
        }
    }
    None
}

/// docling's `_get_heading_and_level` + `_split_text_and_number` on one label,
/// as a Markdown level (docling level + 1):
///
/// - `<text><digits>` (the whole label) or `<digits><text>` (rest ignored)
///   where the text part trims to "heading" case-insensitively → that level,
///   clamped to ≥1 (upstream's custom-"Heading 0" rule);
/// - no such digit split → a heading only when the label carries a capital-H
///   "Heading" (upstream re-checks `"Heading" in p_style_id` on the returned
///   label, case-sensitively — so the raw id "HeadingCustom" qualifies but a
///   display name "my heading" does not), at docling's level-less default of 1
///   (`_add_heading(curr_level=None)` adds at `add_level = 1`);
/// - a split whose text part isn't "heading" (e.g. "My Heading 2") → not a
///   heading by name (upstream's `("", 0)` branch).
fn heading_label_level(label: &str) -> Option<u8> {
    let is_digit = |c: char| c.is_ascii_digit();
    let split = match label.find(is_digit) {
        Some(0) => {
            let digits_end = label.find(|c| !is_digit(c)).unwrap_or(label.len());
            let text_end = label[digits_end..]
                .find(is_digit)
                .map_or(label.len(), |i| digits_end + i);
            (text_end > digits_end).then(|| (&label[digits_end..text_end], &label[..digits_end]))
        }
        Some(first) if label[first..].chars().all(is_digit) => {
            Some((&label[..first], &label[first..]))
        }
        Some(_) => None,
        None => None,
    };
    match split {
        Some((text, digits)) if text.trim().eq_ignore_ascii_case("heading") => {
            // OOXML headings are 1–9: a custom "Heading 0" or "Heading 111"
            // clamps into that range (docling#4319).
            let level = digits.parse::<u8>().unwrap_or(u8::MAX).clamp(1, 9);
            Some(level + 1)
        }
        Some(_) => None,
        // No digit split: level-less heading iff the label itself says
        // "Heading" with a capital H.
        None => label.contains("Heading").then_some(2),
    }
}

/// The raw `numPr` parts of a style definition: its own `numId` and `ilvl`
/// values, each optional (a stock `heading 2` carries only `ilvl`). `None`
/// when the style has no `numPr` at all.
fn num_pr_parts(style: XmlNode) -> Option<(Option<String>, Option<i64>)> {
    let num_pr = style.descendants().find(|n| n.has_tag_name("numPr"))?;
    let num_id = num_pr
        .children()
        .find(|n| n.has_tag_name("numId"))
        .and_then(|n| attr(n, "val"))
        .map(str::to_string);
    let ilvl = num_pr
        .children()
        .find(|n| n.has_tag_name("ilvl"))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse().ok());
    Some((num_id, ilvl))
}

/// A style's `(numId, ilvl)` resolved through its `basedOn` chain — docling's
/// `_style_numbering` (docling#3917). Word inherits numbering through the
/// style hierarchy, and `numId` and `ilvl` inherit *independently*: Word's
/// stock `heading 2` carries only `ilvl` and takes `numId` from `heading 1`,
/// so reading one style element left it unnumbered while its siblings at
/// other levels were numbered. The walk stops once both parts are known or
/// after ten ancestors (a malformed/cyclic chain); a `numId` of 0 found on
/// the way means "no list", like a paragraph's own `numId` 0; `ilvl`
/// defaults to 0 when only `numId` was found.
pub(super) fn style_numbering(style_id: &str, ctx: &Ctx) -> Option<(String, i64)> {
    let (mut num_id, mut ilvl): (Option<String>, Option<i64>) = (None, None);
    let mut cur = Some(style_id.to_string());
    let mut depth = 0;
    while let Some(id) = cur {
        if depth >= MAX_STYLE_INHERITANCE_DEPTH {
            break;
        }
        if let Some((n, l)) = ctx.style_nums.get(&id) {
            if num_id.is_none() {
                num_id = n.clone();
            }
            if ilvl.is_none() {
                ilvl = *l;
            }
        }
        if num_id.is_some() && ilvl.is_some() {
            break;
        }
        cur = ctx.style_based.get(&id).cloned();
        depth += 1;
    }
    let num_id = num_id?;
    if num_id == "0" {
        return None;
    }
    Some((num_id, ilvl.unwrap_or(0)))
}

/// `(numId, ilvl)` for an element carrying explicit list numbering. A `numId`
/// of 0 means "no list" in OOXML and yields `None`.
/// The paragraph's own `w:pPr/w:numPr` — the only place it is valid
/// (docling#4456): a descendant search reaches the paragraphs of a textbox
/// anchored in this one and takes their numbering as its own, which made an
/// empty list item and a stray list group after every numbered textbox.
pub(super) fn own_num_pr<'a, 'i>(p: XmlNode<'a, 'i>) -> Option<XmlNode<'a, 'i>> {
    p.children()
        .find(|n| n.has_tag_name("pPr"))?
        .children()
        .find(|n| n.has_tag_name("numPr"))
}

pub(super) fn num_pr(p: XmlNode) -> Option<(String, i64)> {
    let num_pr = own_num_pr(p)?;
    let num_id_node = num_pr.children().find(|n| n.has_tag_name("numId"))?;
    let num_id = attr(num_id_node, "val")?.to_string();
    if num_id == "0" {
        return None;
    }
    let ilvl = num_pr
        .children()
        .find(|n| n.has_tag_name("ilvl"))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Some((num_id, ilvl))
}

/// All element children of a node.
pub(super) fn child_elements<'a, 'i>(n: XmlNode<'a, 'i>) -> impl Iterator<Item = XmlNode<'a, 'i>> {
    n.children().filter(XmlNode::is_element)
}

/// Strip a leading checkbox glyph (matches docling's `_clean_checkbox_symbols`).
pub(super) fn clean_checkbox_symbols(text: &str) -> String {
    // Only the leading edge (docling#3891): the text may be the first of
    // several inline runs.
    let t = text.trim_start();
    for sym in ['☐', '☑', '☒', '□', '■', '▪', '▫'] {
        if let Some(rest) = t.strip_prefix(sym) {
            return rest.trim_start().to_string();
        }
    }
    t.to_string()
}

/// Whether a paragraph style or one of its `basedOn` ancestors sets
/// `w:rPr/w:b` on — python-docx's `style.font.bold` climbed through
/// `base_style`, as docling's `_get_format_from_run` does (bounded, as a
/// `basedOn` cycle would otherwise loop).
pub(super) fn style_chain_bold(style_id: &str, ctx: &Ctx) -> bool {
    let mut sid = style_id;
    for _ in 0..10 {
        if sid.is_empty() {
            return false;
        }
        if ctx.style_bold.get(sid) == Some(&true) {
            return true;
        }
        match ctx.style_based.get(sid) {
            Some(b) => sid = b,
            None => return false,
        }
    }
    false
}

pub(super) fn grid_span(tc: XmlNode) -> usize {
    tc.descendants()
        .find(|n| n.has_tag_name("gridSpan"))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// The symbol-encoded fonts a run's `w:rFonts` names (#588): the `w:ascii`
/// font (characters below 0x80) and the `w:hAnsi` one (the rest — the
/// 0x80–0xFF byte codes and their Private Use Area images), each `None` for
/// an ordinary font or when the attribute is absent.
fn run_symbol_fonts(r: XmlNode) -> (Option<SymbolFont>, Option<SymbolFont>) {
    let Some(fonts) = r
        .children()
        .find(|n| n.has_tag_name("rPr"))
        .and_then(|pr| pr.children().find(|n| n.has_tag_name("rFonts")))
    else {
        return (None, None);
    };
    let font = |name: &str| attr(fonts, name).and_then(SymbolFont::from_name);
    (font("ascii"), font("hAnsi"))
}

/// The text of a `w:t` as Word shows it (#588): set in a symbol font
/// (`Symbol`, `Wingdings`, …), each glyph code — a byte or its PUA image —
/// becomes the Unicode character of that glyph; in any other font the text
/// is returned as it is. The font is the run's own `w:rFonts` (the run the
/// `w:t` sits in; a hyperlink's or content control's runs carry their own):
/// a symbol font inherited from a style is not resolved here.
pub(super) fn t_text<'a>(t: XmlNode<'a, '_>) -> Cow<'a, str> {
    let text = t.text().unwrap_or("");
    let Some(run) = t.parent().filter(|p| p.has_tag_name("r")) else {
        return Cow::Borrowed(text);
    };
    let (ascii, hansi) = run_symbol_fonts(run);
    if ascii.is_none() && hansi.is_none() || !text.chars().any(symbol_fonts::is_glyph_code) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|c| {
                let font = if (c as u32) < 0x80 {
                    ascii.or(hansi)
                } else {
                    hansi.or(ascii)
                };
                font.and_then(|f| f.glyph(c as u32)).unwrap_or(c)
            })
            .collect(),
    )
}

/// A `w:sym` (Insert ▸ Symbol): the glyph `w:char` (hex, `F06C` or `6C`) of
/// the font `w:font` as Unicode (#588). A font this reader has no table for
/// yields the code point as Word stores it (the PUA image a reader with the
/// font would render), so the character is never silently dropped the way
/// python-docx's `CT_R.text` drops every `w:sym`.
pub(super) fn sym_text(n: XmlNode) -> String {
    let Some(code) = attr(n, "char").and_then(|c| u32::from_str_radix(c.trim(), 16).ok()) else {
        return String::new();
    };
    let mapped = attr(n, "font")
        .and_then(SymbolFont::from_name)
        .and_then(|f| f.glyph(code));
    mapped
        .or_else(|| char::from_u32(code).filter(|c| !c.is_control()))
        .map(String::from)
        .unwrap_or_default()
}

/// The plain text of one child of a `w:r`, python-docx's `CT_R.text` — which
/// is where docling's paragraph text comes from, so this is the parity target.
/// Anything not in its `w:br | w:cr | w:noBreakHyphen | w:ptab | w:t | w:tab`
/// set contributes nothing — except `w:sym`, which python-docx drops and this
/// reader maps to the glyph's Unicode character (#588).
pub(super) fn run_child_text(n: XmlNode) -> String {
    match n.tag_name().name() {
        "t" => t_text(n).into_owned(),
        // A deleted run's text (#851): read only when its `w:del` wrapper
        // is walked — under `reject` or `all`.
        "delText" => n.text().unwrap_or("").to_string(),
        "sym" => sym_text(n),
        // A *line* break is a newline; a page or column break has no text
        // equivalent at all.
        "br" => match attr(n, "type") {
            None | Some("textWrapping") => "\n".to_string(),
            Some(_) => String::new(),
        },
        "cr" => "\n".to_string(),
        // A hyphen Word marked as ineligible for a line wrap is still a hyphen
        // (#400): dropping it glued `In` and `Transit` into `InTransit`.
        "noBreakHyphen" => "-".to_string(),
        "tab" | "ptab" => "\t".to_string(),
        _ => String::new(),
    }
}

/// The plain text of a run inner-content element, for the places that flatten
/// a subtree with `descendants()` rather than walking a run's own children.
/// Only `w:t`, `w:sym` and `w:noBreakHyphen` are safe to pick up that way —
/// `w:tab` and `w:br` also appear in paragraph *properties*
/// (`w:pPr/w:tabs/w:tab`), which carry no text; `collect_run_tuples` handles
/// those from the run itself.
pub(super) fn flat_text<'a, 'i>(n: XmlNode<'a, 'i>) -> Option<Cow<'a, str>> {
    match n.tag_name().name() {
        "t" => Some(t_text(n)),
        "sym" => Some(Cow::Owned(sym_text(n))),
        "noBreakHyphen" => Some(Cow::Borrowed("-")),
        _ => None,
    }
}

/// A row's `w:tc` cells in document order, unwrapping any content control
/// (`w:sdt` → `w:sdtContent`) Word wrapped a cell in — its cover pages and
/// document-property fields are written that way, and the cell is then no
/// longer a direct child of the `w:tr` (docling#3946/#3951). Controls nest, so
/// the walk recurses. Without this a wrapped cell is skipped entirely: the
/// grid cursor advances only per emitted cell, so every later cell in the row
/// slides left under the wrong header, and a 1×1 layout table loses its only
/// cell — and with it all of its content.
pub(super) fn row_cells<'a, 'i>(tr: XmlNode<'a, 'i>) -> Vec<XmlNode<'a, 'i>> {
    unwrapped_children(tr, "tc")
}

/// A table's rows: its `w:tr` children, a row wrapped in `w:customXml` or a
/// content control (`w:sdt/w:sdtContent`) included — docling's
/// `_unwrapped_children(tbl, "tr")` (docling#4393, #1156). python-docx's
/// `Table.rows` sees direct `w:tr` children only, and so did we: a wrapped
/// row was dropped, its cells with it, and a vertical merge stopped there.
pub(super) fn table_rows<'a, 'i>(tbl: XmlNode<'a, 'i>) -> Vec<XmlNode<'a, 'i>> {
    unwrapped_children(tbl, "tr")
}

/// docling's `_unwrapped_children`: the `target` elements (`tr` or `tc`)
/// under `parent` in document order, looking through `w:customXml` and
/// `w:sdt/w:sdtContent` at any depth.
fn unwrapped_children<'a, 'i>(parent: XmlNode<'a, 'i>, target: &str) -> Vec<XmlNode<'a, 'i>> {
    let mut out = Vec::new();
    for child in parent.children().filter(XmlNode::is_element) {
        if child.has_tag_name(target) {
            out.push(child);
        } else if child.has_tag_name("customXml") {
            out.extend(unwrapped_children(child, target));
        } else if child.has_tag_name("sdt") {
            if let Some(content) = child.children().find(|n| n.has_tag_name("sdtContent")) {
                out.extend(unwrapped_children(content, target));
            }
        }
    }
    out
}

/// A row's skipped grid columns: `(w:gridBefore, w:gridAfter)` from its
/// `w:trPr`, 0 when absent.
pub(super) fn row_grid_offsets(tr: XmlNode) -> (usize, usize) {
    let read = |tag: &str| {
        tr.children()
            .find(|n| n.has_tag_name("trPr"))
            .and_then(|pr| pr.children().find(|n| n.has_tag_name(tag)))
            .and_then(|n| attr(n, "val"))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (read("gridBefore"), read("gridAfter"))
}

/// `<m:oMath>` elements introduced by a child (the child itself, or those inside
/// an `<m:oMathPara>` wrapper).
fn omaths_of<'a, 'i>(child: XmlNode<'a, 'i>) -> Vec<XmlNode<'a, 'i>> {
    if child.has_tag_name("oMath") {
        vec![child]
    } else if child.has_tag_name("oMathPara") {
        child
            .descendants()
            .filter(|d| d.has_tag_name("oMath"))
            .collect()
    } else {
        vec![]
    }
}

/// A paragraph's plain run text and equations (`$…$`) in document order, no
/// formatting markers — python-docx's `Paragraph.text`, which is where
/// docling's code text (`raw_paragraph_text`) and plain-cell text come from.
fn plain_paragraph_text(p: XmlNode) -> String {
    let mut out = String::new();
    for child in child_elements(p) {
        let omaths = omaths_of(child);
        if omaths.is_empty() {
            push_inline_text(child, &mut out);
        } else {
            for m in omaths {
                let eq = crate::backend::omml::to_latex(m);
                if !eq.is_empty() {
                    out.push('$');
                    out.push_str(&eq);
                    out.push('$');
                }
            }
        }
    }
    out
}

/// Append the plain text of one paragraph child the way python-docx's
/// `CT_P.text` / docling's `_iter_paragraph_content` read it: a run's inner
/// content through [`run_child_text`] (so a `<w:br/>` is a newline and a tab a
/// tab — flattening the subtree to `w:t` alone glued the lines of a code
/// paragraph together, #409), a hyperlink's runs likewise, a content control's
/// `w:t` text only (docling's `.//w:sdtContent//w:t` xpath), and the
/// transparent wrappers recursed into. Anything else contributes nothing.
fn push_inline_text(node: XmlNode, out: &mut String) {
    match node.tag_name().name() {
        "r" => out.extend(child_elements(node).map(run_child_text)),
        // A link's runs, through the same wrappers as a paragraph's
        // (docling#4576: a tracked insertion inside the link text).
        "hyperlink" => {
            for c in child_elements(node).filter(|c| !c.has_tag_name("hyperlink")) {
                push_inline_text(c, out);
            }
        }
        "sdt" => {
            for t in node.descendants().filter(|n| n.has_tag_name("t")) {
                out.push_str(&t_text(t));
            }
        }
        "smartTag" | "customXml" | "ins" | "moveTo" | "fldSimple" => {
            for c in child_elements(node) {
                push_inline_text(c, out);
            }
        }
        _ => {}
    }
}

/// Case-folded paragraph *style names* that mark a paragraph as code (docling PR
/// #3735). Matched exactly — `"Listing"` and `"Source Reference"` must not match.
const CODE_STYLE_NAMES: &[&str] = &[
    "source code",
    "code",
    "code block",
    "code listing",
    "html preformatted",
    "preformatted text",
    "preformatted",
    "verbatim",
];

/// Case-folded paragraph *style IDs* that mark a paragraph as code (the XML
/// `w:styleId`, distinct from the human-readable name).
const CODE_STYLE_IDS: &[&str] = &[
    "sourcecode",
    "code",
    "codeblock",
    "codelisting",
    "htmlpreformatted",
    "preformattedtext",
    "preformatted",
    "verbatim",
];

/// Case-folded font families treated as monospaced for the font-fallback signal.
const MONOSPACE_FONTS: &[&str] = &[
    "consolas",
    "courier",
    "courier new",
    "lucida console",
    "menlo",
    "monaco",
    "dejavu sans mono",
    "andale mono",
    "liberation mono",
    "sf mono",
];

/// ASCII punctuation that distinguishes code from monospaced prose (docling's
/// `_CODE_INDICATIVE_CHARS`). Parentheses/brackets/lone semicolons are excluded.
const CODE_INDICATIVE_CHARS: &[char] = &['{', '}', ';', '=', '<', '>'];

/// Defensive cap against a malformed/cyclic `basedOn` chain.
const MAX_STYLE_DEPTH: usize = 10;

/// Whether a style marks its paragraphs as code: the style itself or any
/// ancestor in its `basedOn` chain carries a code style name/id (docling's
/// `_is_code_style`).
pub(super) fn is_code_style(style_id: &str, ctx: &Ctx) -> bool {
    let mut sid = style_id;
    for _ in 0..MAX_STYLE_DEPTH {
        if sid.is_empty() {
            break;
        }
        let name = ctx.style_names.get(sid).map(|s| s.to_ascii_lowercase());
        let id_l = sid.to_ascii_lowercase();
        if name
            .as_deref()
            .is_some_and(|n| CODE_STYLE_NAMES.contains(&n))
            || CODE_STYLE_IDS.contains(&id_l.as_str())
        {
            return true;
        }
        match ctx.style_based.get(sid) {
            Some(parent) => sid = parent,
            None => break,
        }
    }
    false
}

/// Whether the style reads as a *title* style — the substring check docling's
/// `_is_title_style` applies to the style id, the (possibly localized) display
/// name, and their `basedOn` counterparts (docling#3961, #270). A title-ish
/// style ("Title", "Subtitle") is never promoted to a heading by its
/// `w:outlineLvl`; it keeps reaching its own branch.
pub(super) fn is_title_style(style_id: &str, style_name: &str, ctx: &Ctx) -> bool {
    let has_title = |s: &str| s.to_ascii_lowercase().contains("title");
    if has_title(style_id) || has_title(style_name) {
        return true;
    }
    ctx.style_based.get(style_id).is_some_and(|base| {
        has_title(base) || ctx.style_names.get(base).is_some_and(|n| has_title(n))
    })
}

/// The lowercased font a style resolves to, walking the `basedOn` chain (used
/// when a run inherits its typeface). Empty when none applies.
fn style_font(style_id: &str, ctx: &Ctx) -> String {
    let mut sid = style_id;
    for _ in 0..MAX_STYLE_DEPTH {
        if sid.is_empty() {
            break;
        }
        if let Some(f) = ctx.style_fonts.get(sid) {
            return f.clone();
        }
        match ctx.style_based.get(sid) {
            Some(parent) => sid = parent,
            None => break,
        }
    }
    String::new()
}

/// docling's `_CODE_CALL_PATTERN`: a call whose arguments look like code
/// (`print(sys.argv)`, an empty `set()`), not a `party(ies)` shape —
/// `[A-Za-z_]\((?:\s*\)|[^)\d,._='"]{0,200}[\d,._='"][^)]{0,200}\))`
/// since 2.142, its argument runs bounded at 200 characters (docling#4973:
/// a linear-time guard for Python's backtracking engine). The `regex` crate
/// is linear without it, but its counted repetitions made that pattern
/// some 300× slower than the unbounded one on a long paragraph, so the
/// unbounded pattern — which every bounded match also matches — screens
/// first and the bounds are checked by a scan from each call opening.
pub(super) fn is_code_call(text: &str) -> bool {
    const RUN: usize = 200;
    let codeish = |c: char| matches!(c, ',' | '.' | '_' | '=' | '\'' | '"') || c.is_numeric();
    if !cached_regex!(r#"[A-Za-z_]\((?:\s*\)|[^)]*[\d,._='"][^)]*\))"#).is_match(text) {
        return false;
    }
    let chars: Vec<char> = text.chars().collect();
    let bounded_call = |open: usize| {
        let args = &chars[open + 1..];
        // `\s*\)` — an empty call.
        if args.iter().find(|c| !c.is_whitespace()) == Some(&')') {
            return true;
        }
        // The first run stops at the first code-like character…
        let Some(first) = args
            .iter()
            .take(RUN + 1)
            .position(|&c| c == ')' || codeish(c))
        else {
            return false;
        };
        if args[first] == ')' {
            return false;
        }
        // …and the second runs to the closing parenthesis.
        args[first + 1..].iter().take(RUN + 1).any(|&c| c == ')')
    };
    (1..chars.len()).any(|i| {
        chars[i] == '('
            && (chars[i - 1].is_ascii_alphabetic() || chars[i - 1] == '_')
            && bounded_call(i)
    })
}

/// Whether a paragraph reads as code set in a monospaced font — the
/// lower-precision fallback used when the style name doesn't already mark it as
/// code (docling's `_is_code_by_font`): (nearly) every character must resolve to
/// a monospaced font and the text must carry a code signal, or be an indented
/// line continuing a code block.
pub(super) fn is_code_by_font(p: XmlNode, style_id: &str, ctx: &Ctx, prev_is_code: bool) -> bool {
    // A caption/figure/table/label style is never code.
    let style_lc = ctx
        .style_names
        .get(style_id)
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ["caption", "figure", "table", "label"]
        .iter()
        .any(|kw| style_lc.contains(kw))
    {
        return false;
    }
    let raw = plain_paragraph_text(p);
    let stripped = raw.trim();
    if stripped.is_empty() || cached_regex!(r"(?i)^(figure|table|listing)\s+\d").is_match(stripped)
    {
        return false;
    }
    // #1618: the cheap refusals before the search for a code signal — every
    // test must pass and none has a side effect, so the order does not
    // change the answer, and nearly every paragraph is refused by its font
    // before the ten regular expressions below run (a 100 000-paragraph
    // file: 469 → 375 ms).
    // Never reclassify a list item.
    if num_pr(p).is_some() {
        return false;
    }
    // A code-styled table cell is walked as rich content, not here.
    if p.ancestors().any(|n| n.has_tag_name("tc")) {
        return false;
    }
    // (Nearly) every character must be monospaced.
    let sf = style_font(style_id, ctx);
    let (mono, total) = monospaced_char_counts(p, &sf);
    if total == 0 || (mono as f32) / (total as f32) < 0.9 {
        return false;
    }
    // A code signal: an indicative char other than a lone `;`, a call/def shape,
    // or an indented continuation of a preceding code block.
    let strong: Vec<char> = stripped
        .chars()
        .filter(|c| CODE_INDICATIVE_CHARS.contains(c))
        .collect();
    let has_strong = strong.iter().any(|&c| c != ';');
    let call = is_code_call(stripped);
    let def = cached_regex!(
        r"(?m)^[ \t]*(?:async\s+)?(?:def|class|if|elif|while|for|with|except|finally|try|catch|switch|function|func|fn|sub|proc)\s+\S[^\n]*:[ \t]*$"
    )
    .is_match(stripped);
    let has_code_char = has_strong || call || def || detect_code_language(stripped).is_some();
    let is_continuation = prev_is_code && raw.chars().next().is_some_and(|c| c.is_whitespace());
    has_code_char || is_continuation
}

/// Count monospaced vs total non-space characters across a paragraph's runs
/// (including runs nested in hyperlinks/insertions), resolving an inherited
/// typeface to `style_font` (docling's `_monospaced_char_counts`).
fn monospaced_char_counts(p: XmlNode, style_font: &str) -> (usize, usize) {
    let (mut mono, mut total) = (0usize, 0usize);
    for r in p.descendants().filter(|n| n.has_tag_name("r")) {
        let text: String = r.descendants().filter_map(flat_text).collect();
        let len = text.trim().chars().count();
        if len == 0 {
            continue;
        }
        total += len;
        let font = r
            .descendants()
            .find(|n| n.has_tag_name("rFonts"))
            .and_then(|n| attr(n, "ascii"))
            .map(|f| f.to_ascii_lowercase())
            .unwrap_or_else(|| style_font.to_string());
        if MONOSPACE_FONTS.contains(&font.as_str()) {
            mono += len;
        }
    }
    (mono, total)
}

/// docling's `detect_code_language(text)` with no hint.
pub(super) fn detect_code_language(text: &str) -> Option<String> {
    super::code_language::detect_code_language(text, None)
}

/// From `styles.xml`: `styleId` → display name / list numbering `(numId, ilvl)` /
/// basedOn parent styleId / lowercased ascii font — everything the block walk and
/// the code-block detector (docling PR #3735) read about a paragraph style.
struct StyleMaps {
    names: HashMap<String, String>,
    nums: HashMap<String, (Option<String>, Option<i64>)>,
    based: HashMap<String, String>,
    fonts: HashMap<String, String>,
    /// styleId → the style's own `w:pPr/w:outlineLvl` as a 1-indexed docling
    /// heading level (OOXML stores 0–8 for levels 1–9; 9 is the "body text"
    /// sentinel and maps to 10 here — filtered at the use site). The style's
    /// *own* definition only, no `basedOn` inheritance — mirroring docling's
    /// `_get_outline_level_from_style` (docling#3961, #270).
    outlines: HashMap<String, u8>,
    /// styleId → the style's own `w:rPr/w:b` (python-docx `font.bold`:
    /// `true`/`false` when the element is present). See [`Ctx::style_bold`].
    bolds: HashMap<String, bool>,
    /// The styles a paragraph cannot take (#865): every `w:type` but
    /// `paragraph` — see [`paragraph_style_id`].
    not_paragraph: HashSet<String>,
    /// See [`Ctx::style_left_ind`].
    left_inds: HashMap<String, Option<i64>>,
}
fn parse_styles(styles_xml: &str) -> StyleMaps {
    let mut names = HashMap::new();
    let mut nums = HashMap::new();
    let mut based = HashMap::new();
    let mut fonts = HashMap::new();
    let mut outlines = HashMap::new();
    let mut bolds = HashMap::new();
    let mut not_paragraph = HashSet::new();
    let mut own_lefts: HashMap<String, Option<i64>> = HashMap::new();
    let mut default_paragraph: Option<String> = None;
    let mut numbering_styles: HashSet<String> = HashSet::new();
    let Ok(dom) = Document::parse(styles_xml) else {
        return StyleMaps {
            names,
            nums,
            based,
            fonts,
            outlines,
            bolds,
            not_paragraph,
            left_inds: HashMap::new(),
        };
    };
    for style in dom.descendants().filter(|n| n.has_tag_name("style")) {
        let Some(id) = attr(style, "styleId") else {
            continue;
        };
        // `ST_StyleType`'s absent value is `paragraph`. Some generators
        // write the invalid `list` — docling#4831 (2.141) reads it as
        // `numbering`, the type it means — which is not a paragraph type
        // either. The style's other properties are still read: a numbering
        // style's `numPr` is what a `numStyleLink` resolves through.
        if attr(style, "type").is_some_and(|t| t != "paragraph") {
            not_paragraph.insert(id.to_string());
        }
        if let Some(name) = style
            .children()
            .find(|n| n.has_tag_name("name"))
            .and_then(|n| attr(n, "val"))
        {
            names.insert(id.to_string(), name.to_string());
        }
        if let Some(parts) = num_pr_parts(style) {
            nums.insert(id.to_string(), parts);
        }
        // basedOn chain and the style's own font — used by the code-block
        // detector (docling PR #3735) to walk a style's inheritance.
        if let Some(b) = style
            .children()
            .find(|n| n.has_tag_name("basedOn"))
            .and_then(|n| attr(n, "val"))
        {
            based.insert(id.to_string(), b.to_string());
        }
        if let Some(font) = style
            .descendants()
            .find(|n| n.has_tag_name("rFonts"))
            .and_then(|n| attr(n, "ascii"))
        {
            fonts.insert(id.to_string(), font.to_ascii_lowercase());
        }
        if let Some(lvl) = style
            .descendants()
            .find(|n| n.has_tag_name("outlineLvl"))
            .and_then(|n| attr(n, "val"))
            .and_then(|v| v.parse::<u8>().ok())
        {
            outlines.insert(id.to_string(), lvl.saturating_add(1));
        }
        if let Some(b) = style
            .children()
            .find(|n| n.has_tag_name("rPr"))
            .and_then(|pr| pr.children().find(|n| n.has_tag_name("b")))
        {
            bolds.insert(id.to_string(), on_off(attr(b, "val")));
        }
        own_lefts.insert(id.to_string(), own_left_indent(style));
        if attr(style, "type") == Some("paragraph")
            && attr(style, "default").is_some_and(|v| on_off(Some(v)))
        {
            // python-docx's `default_for`: the last default in document order.
            default_paragraph = Some(id.to_string());
        }
        if attr(style, "type").is_some_and(|t| t == "numbering" || t == "list") {
            numbering_styles.insert(id.to_string());
        }
    }
    // `_get_list_left_indent`'s style step: the first `w:ind` on the style's
    // `basedOn` chain (`_iter_style_chain` — stopping at a numbering style,
    // which has no `base_style`, at a missing one, and after
    // `MAX_STYLE_INHERITANCE_DEPTH` hops).
    let chain_left = |start: &str| -> Option<i64> {
        let mut id = start;
        for _ in 0..MAX_STYLE_INHERITANCE_DEPTH {
            if numbering_styles.contains(id) {
                return None;
            }
            if let Some(left) = *own_lefts.get(id)? {
                return Some(left);
            }
            id = based.get(id)?;
        }
        None
    };
    let mut left_inds: HashMap<String, Option<i64>> = own_lefts
        .keys()
        .map(|id| (id.clone(), chain_left(id)))
        .collect();
    left_inds.insert(
        String::new(),
        default_paragraph.as_deref().and_then(chain_left),
    );
    StyleMaps {
        names,
        nums,
        based,
        fonts,
        outlines,
        bolds,
        not_paragraph,
        left_inds,
    }
}

/// An element's own `w:pPr/w:ind` left indentation in twips — docling's
/// `_get_list_left_indent._left`: `w:left`, else its direction-neutral
/// spelling `w:start`; `None` when neither is set.
fn own_left_indent(el: XmlNode) -> Option<i64> {
    let ind = el
        .children()
        .find(|n| n.has_tag_name("pPr"))?
        .children()
        .find(|n| n.has_tag_name("ind"))?;
    ["left", "start"]
        .iter()
        .find_map(|a| attr(ind, a).and_then(|v| v.trim().parse::<i64>().ok()))
}

/// A list paragraph's effective left indentation in twips — docling's
/// `_get_list_left_indent` (docling#4465): the paragraph's own `w:ind`,
/// else its numbering level's, else its style's `basedOn` chain (an
/// unstyled paragraph takes the default paragraph style's); 0 when none
/// sets one. Both walks compare it to nest Word's multi-level list styles
/// ("List Bullet 2", "List Number 2", …), which each own a `numId` at
/// `w:ilvl` 0 and differ from "List Bullet" only by their indentation.
pub(super) fn list_left_indent(p: XmlNode, num_id: &str, ilvl: i64, ctx: &Ctx) -> i64 {
    own_left_indent(p)
        .or_else(|| {
            ctx.num_levels
                .get(&(num_id.to_string(), ilvl))
                .and_then(|l| l.left)
        })
        .or_else(|| {
            let id = paragraph_style_id(p, ctx);
            ctx.style_left_ind
                .get(id)
                .or_else(|| ctx.style_left_ind.get(""))
                .copied()
                .flatten()
        })
        .unwrap_or(0)
}

/// A paragraph's style id (`w:pStyle`), empty when unstyled — and empty
/// when the id names a style that is not a paragraph style (a numbering
/// style, a `w:type="list"` one, a character or table style): python-docx's
/// `paragraph.style` resolves such a reference to the default paragraph
/// style, so docling reads the paragraph as unstyled (#865, docling#4831).
pub(super) fn paragraph_style_id<'a>(p: XmlNode<'a, '_>, ctx: &Ctx) -> &'a str {
    let id = p
        .children()
        .find(|n| n.has_tag_name("pPr"))
        .and_then(|pr| pr.children().find(|n| n.has_tag_name("pStyle")))
        .and_then(|s| attr(s, "val"))
        .unwrap_or("");
    if ctx.not_paragraph_styles.contains(id) {
        ""
    } else {
        id
    }
}

/// python-docx's `ST_OnOff`: an absent `w:val` is on; `0`/`false`/`off` is off.
pub(super) fn on_off(val: Option<&str>) -> bool {
    !matches!(val, Some("0" | "false" | "off"))
}

/// One numbering level's properties (resolved `num` → `abstractNum` → `lvl`).
#[derive(Clone, Default)]
pub(super) struct NumLevel {
    /// Whether the level's `numFmt` renders a visible marker (docling's
    /// `_VISIBLE_NUMBERING_FORMATS`, docling#3760): `decimal`, roman, letter,
    /// `decimalZero`. `none` (and the exotic formats) is invisible — a heading
    /// on such a level carries a `numPr` for outline structure only, so it
    /// gets no computed `1.2` prefix.
    pub(super) visible: bool,
    /// The level's raw `numFmt` (`decimal`, `lowerLetter`, `upperRoman`, …);
    /// `None` when the level declares none.
    num_fmt: Option<String>,
    start: i64,
    lvl_text: String,
    /// The level's own `w:pPr/w:ind` left indentation in twips (docling#4465).
    pub(super) left: Option<i64>,
}

/// OOXML `numFmt` values that produce a visible list/heading marker
/// (docling's `_VISIBLE_NUMBERING_FORMATS`).
const VISIBLE_NUMBERING_FORMATS: &[&str] = &[
    "decimal",
    "lowerRoman",
    "upperRoman",
    "lowerLetter",
    "upperLetter",
    "decimalZero",
    // East Asian formats (docling#4336): rendered by `cjk_counter`.
    "chineseCounting",
    "chineseCountingThousand",
    "chineseLegalSimplified",
    "ideographDigital",
    "ideographTraditional",
    "ideographZodiac",
    "japaneseCounting",
    "decimalFullWidth",
    "decimalEnclosedCircle",
];

// East Asian numFmt rendering (docling#4336). Character sets follow
// ECMA-376-1:2016 §17.18.59 (ST_NumberFormat); where the standard's prose and
// its examples disagree, or are silent, the rules follow the markers Microsoft
// Word 16.112 renders, as noted on each helper.
const CJK_DIGITS: [char; 9] = ['一', '二', '三', '四', '五', '六', '七', '八', '九'];
const CHINESE_LEGAL_DIGITS: [char; 9] = ['壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'];
const HEAVENLY_STEMS: [char; 10] = ['甲', '乙', '丙', '丁', '戊', '己', '庚', '辛', '壬', '癸'];
const EARTHLY_BRANCHES: [char; 12] = [
    '子', '丑', '寅', '卯', '辰', '巳', '午', '未', '申', '酉', '戌', '亥',
];
/// Word renders an empty marker from this value on ([MS-OI29500] 2.1.548 j).
const CJK_GROUPED_NUMBER_LIMIT: i64 = 1_000_000;

/// Each decimal digit of `value` written with `zero` for 0 and `digits[d-1]`
/// otherwise (`_int_to_positional_marker`).
fn positional_marker(value: i64, zero: char, digits: &[char; 9]) -> String {
    if value < 0 {
        return value.to_string();
    }
    value
        .to_string()
        .bytes()
        .map(|b| match b - b'0' {
            0 => zero,
            d => digits[usize::from(d) - 1],
        })
        .collect()
}

/// 1..=len(symbols) map to one symbol each; other values stay decimal
/// (`_int_to_sequence_marker` — ECMA-376's fallback, which Word renders too).
fn sequence_marker(value: i64, symbols: &[char]) -> String {
    match usize::try_from(value) {
        Ok(v) if (1..=symbols.len()).contains(&v) => symbols[v - 1].to_string(),
        _ => value.to_string(),
    }
}

/// 1..999,999 with Chinese unit characters (`_int_to_chinese_grouped_marker`):
/// every non-zero digit is followed by its unit, the ten-thousands group is
/// closed by `myriad`, and one `zero` is written for each run of zero digits
/// that is followed by a non-zero digit: 101 → 一百〇一, 100010 → 一十万〇一十.
/// This matches Word ([MS-OI29500] 2.1.548 e says Word omits the zero for
/// 10,000–100,000; it does not).
fn chinese_grouped_marker(
    value: i64,
    digits: &[char; 9],
    units: [&str; 4],
    myriad: &str,
    zero: char,
) -> String {
    let text = value.to_string();
    let mut parts = String::new();
    let mut pending_zero = false;
    for (power, b) in (0..text.len()).rev().zip(text.bytes()) {
        let digit = usize::from(b - b'0');
        if digit == 0 {
            pending_zero = !parts.is_empty();
        } else {
            if pending_zero {
                parts.push(zero);
                pending_zero = false;
            }
            parts.push(digits[digit - 1]);
            parts.push_str(units[power % 4]);
        }
        if power == 4 {
            parts.push_str(myriad);
        }
    }
    parts
}

/// `chineseCounting`: 十 and 二十一 up to 99, then digit by digit with U+25CB as
/// zero (ECMA-376's pattern, which Word renders too).
fn chinese_counting_marker(value: i64) -> String {
    if value < 0 {
        return value.to_string();
    }
    if value >= 100 || value == 0 {
        return positional_marker(value, '\u{25cb}', &CJK_DIGITS);
    }
    let (tens, ones) = (value / 10, value % 10);
    let mut text = String::new();
    if tens > 0 {
        if tens > 1 {
            text.push(CJK_DIGITS[tens as usize - 1]);
        }
        text.push('十');
    }
    if ones > 0 {
        text.push(CJK_DIGITS[ones as usize - 1]);
    }
    text
}

/// `chineseCountingThousand` the way Word does: 10–19 are 十…十九, every other
/// ten keeps its digit (110 → 一百一十, 100000 → 一十万), U+3007 is the zero
/// (101 → 一百〇一); from 1,000,000 the marker is empty.
fn chinese_counting_thousand_marker(value: i64) -> String {
    match value {
        v if v < 0 => v.to_string(),
        0 => "\u{3007}".to_string(),
        v if v >= CJK_GROUPED_NUMBER_LIMIT => String::new(),
        10 => "十".to_string(),
        11..=19 => format!("十{}", CJK_DIGITS[value as usize - 11]),
        v => chinese_grouped_marker(v, &CJK_DIGITS, ["", "十", "百", "千"], "万", '\u{3007}'),
    }
}

/// `chineseLegalSimplified` (壹, 贰, …, 壹拾, 壹佰零壹): ECMA-376's digits and
/// units, 10 keeps its leading 壹, ten thousand is U+842C as Word renders it;
/// from 1,000,000 the marker is empty.
fn chinese_legal_marker(value: i64) -> String {
    match value {
        v if v < 0 => v.to_string(),
        0 => "零".to_string(),
        v if v >= CJK_GROUPED_NUMBER_LIMIT => String::new(),
        v => chinese_grouped_marker(v, &CHINESE_LEGAL_DIGITS, ["", "拾", "佰", "仟"], "萬", '零'),
    }
}

/// 1..9999 with 千, 百, 十; a digit 1 is omitted before its unit (before 千
/// only when `explicit_one_thousand` is off).
fn japanese_counting_group(mut value: i64, explicit_one_thousand: bool) -> String {
    let mut parts = String::new();
    for (unit_value, unit) in [(1000, '千'), (100, '百'), (10, '十')] {
        let digit = value / unit_value;
        value %= unit_value;
        if digit == 0 {
            continue;
        }
        if digit > 1 || (unit == '千' && explicit_one_thousand) {
            parts.push(CJK_DIGITS[digit as usize - 1]);
        }
        parts.push(unit);
    }
    if value > 0 {
        parts.push(CJK_DIGITS[value as usize - 1]);
    }
    parts
}

/// `japaneseCounting` (十, 百一, 千百, 一万一千, 十万): no zero character inside
/// a number, 百 and 十 without a leading 一, 千 without 一 below 10,000 and
/// 一千 after a 万 group — Word's rendering; from 1,000,000 the marker is empty.
fn japanese_counting_marker(value: i64) -> String {
    if value < 0 {
        return value.to_string();
    }
    if value == 0 {
        return "\u{3007}".to_string();
    }
    if value >= CJK_GROUPED_NUMBER_LIMIT {
        return String::new();
    }
    let (myriads, rest) = (value / 10_000, value % 10_000);
    let mut text = String::new();
    if myriads > 0 {
        if myriads == 1 {
            text.push(CJK_DIGITS[0]);
        } else {
            text.push_str(&japanese_counting_group(myriads, false));
        }
        text.push('万');
    }
    if rest > 0 {
        text.push_str(&japanese_counting_group(rest, myriads > 0));
    }
    text
}

/// docling's `_CJK_ENUM_FORMATTERS`: the marker for an East Asian `numFmt`,
/// `None` for any other format.
fn cjk_counter(counter: i64, num_fmt: &str) -> Option<String> {
    Some(match num_fmt {
        "chineseCounting" => chinese_counting_marker(counter),
        "chineseCountingThousand" => chinese_counting_thousand_marker(counter),
        "chineseLegalSimplified" => chinese_legal_marker(counter),
        "ideographDigital" => positional_marker(counter, '\u{3007}', &CJK_DIGITS),
        "ideographTraditional" => sequence_marker(counter, &HEAVENLY_STEMS),
        // ECMA-376 lists U+620C (戌), the eleventh Earthly Branch; Word 16.112
        // renders the adjacent U+620D (戍), which breaks the 子丑寅卯 sequence,
        // so the standard is kept here on purpose (as upstream does).
        "ideographZodiac" => sequence_marker(counter, &EARTHLY_BRANCHES),
        "japaneseCounting" => japanese_counting_marker(counter),
        "decimalFullWidth" => {
            if counter < 0 {
                counter.to_string()
            } else {
                counter
                    .to_string()
                    .bytes()
                    .map(|b| char::from_u32(0xFF10 + u32::from(b - b'0')).unwrap_or('?'))
                    .collect()
            }
        }
        "decimalEnclosedCircle" => {
            let circles: Vec<char> = (0x2460..0x2474).filter_map(char::from_u32).collect();
            sequence_marker(counter, &circles)
        }
        _ => return None,
    })
}

/// Map `(numId, ilvl)` → its level properties, resolved through `numbering.xml`'s
/// `num` → `abstractNum` → level (`numFmt`, `start`, `lvlText`).
///
/// An `abstractNum` without the level that carries a `w:numStyleLink` borrows
/// it from the numbering style it names: that style's `numId` → its `num` →
/// its `abstractNum`, followed up to [`MAX_STYLE_INHERITANCE_DEPTH`] hops and
/// never through the same `abstractNum` twice (docling's `_get_level_element`,
/// docling#4727, #765). `style_nums` is the styles' own `numPr`.
fn parse_numbering(
    numbering_xml: &str,
    style_nums: &HashMap<String, (Option<String>, Option<i64>)>,
) -> HashMap<(String, i64), NumLevel> {
    let mut out = HashMap::new();
    let Ok(dom) = Document::parse(numbering_xml) else {
        return out;
    };
    // numId -> abstractNumId
    let mut num_to_abstract: HashMap<String, String> = HashMap::new();
    for num in dom.descendants().filter(|n| n.has_tag_name("num")) {
        if let (Some(id), Some(abs)) = (
            attr(num, "numId"),
            num.descendants()
                .find(|n| n.has_tag_name("abstractNumId"))
                .and_then(|n| attr(n, "val")),
        ) {
            num_to_abstract.insert(id.to_string(), abs.to_string());
        }
    }
    // (numId, ilvl) -> the instance's `w:lvlOverride` (docling#5123, #1017):
    // its `w:lvl` replaces the abstract level, its `w:startOverride` sets the
    // start — ECMA-376 Part 1, 17.9.9 / 17.9.27. docling applies an override
    // only in 0..=32767 (`_MAX_START_OVERRIDE`, also PowerPoint's largest
    // `startAt`: letter and roman markers grow with the number); anything
    // else keeps the level's own `w:start`.
    let mut overrides: HashMap<(String, i64), (Option<NumLevel>, Option<i64>)> = HashMap::new();
    for num in dom.descendants().filter(|n| n.has_tag_name("num")) {
        let Some(id) = attr(num, "numId") else {
            continue;
        };
        for ov in num.children().filter(|n| n.has_tag_name("lvlOverride")) {
            let Some(ilvl) = attr(ov, "ilvl").and_then(|v| v.parse::<i64>().ok()) else {
                continue;
            };
            let level = ov
                .children()
                .find(|n| n.has_tag_name("lvl"))
                .map(|l| parse_num_level(l).1);
            let start = ov
                .children()
                .find(|n| n.has_tag_name("startOverride"))
                .and_then(|n| attr(n, "val"))
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|v| (0..=MAX_START_OVERRIDE).contains(v));
            // The first `w:lvlOverride` for a level wins, like docling's
            // `find`.
            overrides
                .entry((id.to_string(), ilvl))
                .or_insert((level, start));
        }
    }
    // abstractNumId -> { ilvl -> NumLevel }
    let mut abstract_levels: HashMap<String, HashMap<i64, NumLevel>> = HashMap::new();
    // abstractNumId -> the numbering style its `numStyleLink` names
    let mut style_links: HashMap<String, String> = HashMap::new();
    for abs in dom.descendants().filter(|n| n.has_tag_name("abstractNum")) {
        let Some(abs_id) = attr(abs, "abstractNumId") else {
            continue;
        };
        if let Some(style) = abs
            .children()
            .find(|n| n.has_tag_name("numStyleLink"))
            .and_then(|n| attr(n, "val"))
            .filter(|v| !v.is_empty())
        {
            style_links.insert(abs_id.to_string(), style.to_string());
        }
        let mut levels = HashMap::new();
        for lvl in abs.children().filter(|n| n.has_tag_name("lvl")) {
            let (ilvl, level) = parse_num_level(lvl);
            levels.insert(ilvl, level);
        }
        abstract_levels.insert(abs_id.to_string(), levels);
    }
    let ilvls: std::collections::BTreeSet<i64> = abstract_levels
        .values()
        .flat_map(|levels| levels.keys().copied())
        .chain(overrides.keys().map(|(_, ilvl)| *ilvl))
        .collect();
    let resolve = |abs_id: &str, ilvl: i64| -> Option<&NumLevel> {
        let mut abs_id = abs_id.to_string();
        let mut visited: HashSet<String> = HashSet::new();
        for _ in 0..MAX_STYLE_INHERITANCE_DEPTH {
            if !visited.insert(abs_id.clone()) {
                return None;
            }
            if let Some(level) = abstract_levels.get(&abs_id)?.get(&ilvl) {
                return Some(level);
            }
            let style = style_links.get(&abs_id)?;
            let linked_num = style_nums.get(style)?.0.as_ref()?;
            abs_id = num_to_abstract.get(linked_num)?.clone();
        }
        None
    };
    for (num_id, abs_id) in &num_to_abstract {
        for &ilvl in &ilvls {
            let key = (num_id.clone(), ilvl);
            let (override_level, start) = match overrides.get(&key) {
                Some((level, start)) => (level.as_ref(), *start),
                None => (None, None),
            };
            if let Some(level) = override_level.or_else(|| resolve(abs_id, ilvl)) {
                let mut level = level.clone();
                if let Some(start) = start {
                    level.start = start;
                }
                out.insert(key, level);
            }
        }
    }
    out
}

/// The largest `w:startOverride` applied — docling's `_MAX_START_OVERRIDE`.
const MAX_START_OVERRIDE: i64 = 32767;

/// One `w:lvl` of an `abstractNum` (or of a `w:lvlOverride`): its `ilvl`
/// and the level.
fn parse_num_level(lvl: XmlNode) -> (i64, NumLevel) {
    let ilvl: i64 = attr(lvl, "ilvl").and_then(|v| v.parse().ok()).unwrap_or(0);
    let num_fmt = lvl
        .children()
        .find(|n| n.has_tag_name("numFmt"))
        .and_then(|n| attr(n, "val"));
    let visible = num_fmt.is_some_and(|v| VISIBLE_NUMBERING_FORMATS.contains(&v));
    let start = lvl
        .children()
        .find(|n| n.has_tag_name("start"))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let lvl_text = lvl
        .children()
        .find(|n| n.has_tag_name("lvlText"))
        .and_then(|n| attr(n, "val"))
        .unwrap_or("")
        .to_string();
    (
        ilvl,
        NumLevel {
            visible,
            num_fmt: num_fmt.map(str::to_string),
            start,
            lvl_text,
            left: own_left_indent(lvl),
        },
    )
}

/// Cap on the `basedOn` walk when resolving a style's numbering — docling's
/// `_MAX_STYLE_INHERITANCE_DEPTH`.
const MAX_STYLE_INHERITANCE_DEPTH: usize = 10;

/// Whether a `numFmt` is a visible format other than plain `decimal` — the
/// letter / roman / `decimalZero` levels whose `lvlText` suffix (`%2)` → `a)`)
/// must be kept and whose counters cannot be rendered as raw decimals
/// (docling's `_NON_DECIMAL_NUMBERING_FORMATS`, docling#4087).
fn is_non_decimal_format(num_fmt: Option<&str>) -> bool {
    num_fmt.is_some_and(|f| f != "decimal" && VISIBLE_NUMBERING_FORMATS.contains(&f))
}

/// Render a list counter with an OOXML `numFmt` — docling's
/// `_format_enum_counter`: the East Asian formats through [`cjk_counter`]
/// (docling#4336), `lowerLetter`/`upperLetter` run a…z, aa…zz (the letter
/// repeated), roman numerals, `decimalZero` pads to two digits, and
/// everything else (including no format) is the plain decimal.
pub(super) fn format_enum_counter(counter: i64, num_fmt: Option<&str>) -> String {
    if counter >= 0 {
        if let Some(cjk) = num_fmt.and_then(|f| cjk_counter(counter, f)) {
            return cjk;
        }
    }
    let letter = |v: i64| -> String {
        if v <= 0 {
            return v.to_string();
        }
        let c = (b'a' + ((v - 1) % 26) as u8) as char;
        std::iter::repeat_n(c, ((v - 1) / 26 + 1) as usize).collect()
    };
    let roman = |v: i64| -> String {
        if v <= 0 {
            return v.to_string();
        }
        const NUMERALS: [(i64, &str); 13] = [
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
        ];
        let mut rest = v;
        let mut out = String::new();
        for (amount, numeral) in NUMERALS {
            while rest >= amount {
                out.push_str(numeral);
                rest -= amount;
            }
        }
        out
    };
    match num_fmt {
        Some("lowerLetter") => letter(counter),
        Some("upperLetter") => letter(counter).to_ascii_uppercase(),
        Some("lowerRoman") => roman(counter).to_ascii_lowercase(),
        Some("upperRoman") => roman(counter),
        Some("decimalZero") => format!("{counter:02}"),
        _ => counter.to_string(),
    }
}

/// The `start` value for `(numId, ilvl)`, defaulting to 1.
pub(super) fn level_start(
    num_levels: &HashMap<(String, i64), NumLevel>,
    num_id: &str,
    ilvl: i64,
) -> i64 {
    num_levels
        .get(&(num_id.to_string(), ilvl))
        .map(|l| l.start)
        .unwrap_or(1)
}

/// Increment the counter for `(numId, ilvl)` (seeding from its `start`) and reset
/// all deeper levels — docling's `_get_list_counter`.
pub(super) fn get_list_counter(
    counters: &mut HashMap<(String, i64), i64>,
    num_levels: &HashMap<(String, i64), NumLevel>,
    num_id: &str,
    ilvl: i64,
) {
    let key = (num_id.to_string(), ilvl);
    let c = counters
        .entry(key)
        .or_insert(level_start(num_levels, num_id, ilvl) - 1);
    *c += 1;
    for (k, v) in counters.iter_mut() {
        if k.0 == num_id && k.1 > ilvl {
            *v = 0;
        }
    }
}

/// Build a list item's marker from its `lvlText` template — docling's
/// `_build_enum_marker`. A template with literal text (e.g. `Proposal %1:`) has
/// its `%N` placeholders substituted; so does one on a letter / roman /
/// `decimalZero` level even when it holds only placeholders and punctuation
/// (`%2)` → `a)`, docling#4087 — before that guard such levels fell through
/// to `1.a.`), and — beyond docling, #835 — a decimal one whose punctuation
/// is a parenthesis (`(%1)` → `(3)`, `%1)` → `3)`): docling folds those into
/// `3.` too, and the Pandoc export then cannot tell `TwoParens` from
/// `Period`. A bare numeric template (`%1.%2.`) on a decimal level falls
/// back to the hierarchical `1.2.` form joining `counter[0..=ilvl]`; every
/// counter is rendered with its own level's `numFmt`.
pub(super) fn build_enum_marker(
    counters: &HashMap<(String, i64), i64>,
    num_levels: &HashMap<(String, i64), NumLevel>,
    num_id: &str,
    ilvl: i64,
) -> String {
    let counter_at = |lvl: i64| -> i64 {
        counters
            .get(&(num_id.to_string(), lvl))
            .copied()
            .unwrap_or_else(|| level_start(num_levels, num_id, lvl))
    };
    let fmt_at = |lvl: i64| -> Option<&str> {
        num_levels
            .get(&(num_id.to_string(), lvl))
            .and_then(|l| l.num_fmt.as_deref())
    };
    let lvl_text = num_levels
        .get(&(num_id.to_string(), ilvl))
        .map(|l| l.lvl_text.as_str())
        .unwrap_or("");
    let re_placeholder = cached_regex!(r"%(\d+)");
    if re_placeholder.is_match(lvl_text) {
        let stripped: String = re_placeholder.replace_all(lvl_text, "").into_owned();
        let stripped = stripped.trim_matches(|c: char| " .:[]".contains(c));
        if !stripped.is_empty() || is_non_decimal_format(fmt_at(ilvl)) {
            return re_placeholder
                .replace_all(lvl_text, |caps: &regex::Captures| {
                    let lvl_idx: i64 = caps[1].parse::<i64>().unwrap_or(1) - 1;
                    format_enum_counter(counter_at(lvl_idx), fmt_at(lvl_idx))
                })
                .into_owned();
        }
    }
    let parts: Vec<String> = (0..=ilvl)
        .map(|lvl| format_enum_counter(counter_at(lvl), fmt_at(lvl)))
        .collect();
    parts.join(".") + "."
}

/// The numbering marker of a caption-like paragraph (`Tabell 1.2`), which
/// belongs in its text rather than making it a list item — docling's
/// `_get_caption_numbering_marker` (docling#4727, #765). It applies to a
/// paragraph outside the Title / Heading / Code / `List…` / `Normal…`
/// styles whose level template references a shallower level (`%1` in
/// `Tabell %1.%7`, typically a heading counter) and has a letter in its
/// literal part. The counter is advanced and the marker built like a list
/// item's; `None` leaves the paragraph to the list handling.
pub(super) fn caption_numbering_marker(
    counters: &mut HashMap<(String, i64), i64>,
    num_levels: &HashMap<(String, i64), NumLevel>,
    num_id: &str,
    ilvl: i64,
    style_id: &str,
) -> Option<String> {
    let lower = style_id.to_lowercase();
    if matches!(style_id, "Title" | "Heading" | "Code")
        || lower.starts_with("list")
        || lower.starts_with("normal")
    {
        return None;
    }
    let lvl_text = num_levels
        .get(&(num_id.to_string(), ilvl))
        .map(|l| l.lvl_text.as_str())
        .filter(|t| !t.is_empty())?;
    let re_placeholder = cached_regex!(r"%(\d+)");
    let refers_up = re_placeholder
        .captures_iter(lvl_text)
        .filter_map(|c| c[1].parse::<i64>().ok())
        .any(|n| n - 1 < ilvl);
    let literal = re_placeholder.replace_all(lvl_text, "");
    if !refers_up || !literal.chars().any(char::is_alphabetic) {
        return None;
    }
    get_list_counter(counters, num_levels, num_id, ilvl);
    Some(build_enum_marker(counters, num_levels, num_id, ilvl))
}

/// Hand a numbered heading's number to the list counters of its `numId`, so
/// a template on the same numbering (`Tabell %1.%7`) counts within it —
/// docling's `_add_heading` (docling#4727, #765). The heading's level
/// counter takes the heading number; a deeper counter of the same `numId`
/// whose template references this level (`%{ilvl+1}`) restarts, while
/// unrelated deeper counters keep their state.
/// A placeholder of `w:lvlText`: `%` and one digit 1–9 (`%113.1.%2` is
/// `%1`, `13.1.`, `%2`), as the 0-based level it names, with its byte span.
fn level_placeholders(lvl_text: &str) -> Vec<(usize, usize, i64)> {
    let b = lvl_text.as_bytes();
    (0..b.len().saturating_sub(1))
        .filter(|&i| b[i] == b'%' && (b'1'..=b'9').contains(&b[i + 1]))
        .map(|i| (i, i + 2, i64::from(b[i + 1] - b'1')))
        .collect()
}

/// docling#5555 (`_set_heading_counter` + `_build_heading_marker`): store a
/// numbered heading's `counter` for `(num_id, ilvl)` — forgetting the deeper
/// levels of that `numId` — and return the number the level's `w:lvlText`
/// gives it. Each `%N` is level N-1's last heading counter (its start value
/// when no heading of that level came under the current parent) in that
/// level's `numFmt`, `none`/`bullet` levels showing nothing; other template
/// text is kept (`1.1.%2` → `1.1.3`, `Chapter %1:`); no or an empty
/// `lvlText` gives an empty number, a template without `%N` (`Annex`) is
/// the number as is. `None` — the caller keeps the dotted counters of
/// [`numbered_heading_text`] — for a level outside numbering.xml or a
/// template that only joins the decimal counters of levels 0..=ilvl
/// (`%1.%2.` → `1.2`).
pub(super) fn numbered_heading_marker(
    heading_counters: &mut HashMap<(String, i64), i64>,
    num_levels: &HashMap<(String, i64), NumLevel>,
    counter: i64,
    num_id: &str,
    ilvl: i64,
) -> Option<String> {
    heading_counters.retain(|k, _| k.0 != num_id || k.1 < ilvl);
    heading_counters.insert((num_id.to_string(), ilvl), counter);
    let level = num_levels.get(&(num_id.to_string(), ilvl))?;
    let template = level.lvl_text.as_str();
    let places = level_placeholders(template);
    let fmt = |l: i64| {
        num_levels
            .get(&(num_id.to_string(), l))
            .and_then(|n| n.num_fmt.as_deref())
    };
    let mut rest = String::new();
    let mut at = 0;
    for &(s, e, _) in &places {
        rest.push_str(&template[at..s]);
        at = e;
    }
    rest.push_str(&template[at..]);
    let only_separators = rest
        .trim_matches(|c: char| " .)(:[]".contains(c))
        .is_empty();
    let in_order = places.iter().map(|p| p.2).eq(0..=ilvl);
    let all_decimal = !places.iter().any(|p| is_non_decimal_format(fmt(p.2)));
    if only_separators && in_order && all_decimal {
        return None;
    }
    let mut out = String::new();
    let mut at = 0;
    for &(s, e, l) in &places {
        out.push_str(&template[at..s]);
        at = e;
        if matches!(fmt(l), Some("none" | "bullet")) {
            continue;
        }
        let n = heading_counters
            .get(&(num_id.to_string(), l))
            .copied()
            .unwrap_or_else(|| {
                num_levels
                    .get(&(num_id.to_string(), l))
                    .map_or(1, |n| n.start)
            });
        out.push_str(&format_enum_counter(n, fmt(l)));
    }
    out.push_str(&template[at..]);
    Some(out.trim().to_string())
}

pub(super) fn sync_heading_counter(
    counters: &mut HashMap<(String, i64), i64>,
    num_levels: &HashMap<(String, i64), NumLevel>,
    heading_number: i64,
    num_id: &str,
    ilvl: i64,
) {
    counters.insert((num_id.to_string(), ilvl), heading_number);
    let placeholder = format!("%{}", ilvl + 1);
    let references_heading = |lvl_text: &str| {
        lvl_text
            .match_indices(&placeholder)
            .any(|(at, m)| !lvl_text[at + m.len()..].starts_with(|c: char| c.is_ascii_digit()))
    };
    for (key, counter) in counters.iter_mut() {
        if key.0 == num_id
            && key.1 > ilvl
            && num_levels
                .get(key)
                .is_some_and(|l| references_heading(&l.lvl_text))
        {
            *counter = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        child_elements, flat_text, format_enum_counter, heading_label_level, plain_paragraph_text,
        row_cells, run_child_text,
    };

    /// #400: `<w:noBreakHyphen/>` is a hyphen Word will not wrap at, and
    /// python-docx — where docling's paragraph text comes from — renders it as
    /// a plain `-`. Dropping it glued `In` and `Transit` into `InTransit`.
    /// A page or column break, by contrast, has *no* text equivalent there,
    /// while a line break and a carriage return are newlines.
    #[test]
    fn run_inner_content_matches_python_docx() {
        let xml = r#"<w:document xmlns:w="w"><w:body>
            <w:p><w:r><w:t>In</w:t><w:noBreakHyphen/><w:t>Transit</w:t></w:r></w:p>
            <w:p><w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:ptab/><w:t>c</w:t></w:r></w:p>
            <w:p><w:r><w:t>line</w:t><w:br/><w:t>wrap</w:t></w:r></w:p>
            <w:p><w:r><w:t>soft</w:t><w:cr/><w:t>return</w:t></w:r></w:p>
            <w:p><w:r><w:t>page</w:t><w:br w:type="page"/><w:t>break</w:t></w:r></w:p>
        </w:body></w:document>"#;
        let dom = roxmltree::Document::parse(xml).unwrap();
        let runs = |p: roxmltree::Node<'_, '_>| -> String {
            p.descendants()
                .filter(|n| n.has_tag_name("r"))
                .flat_map(child_elements)
                .map(run_child_text)
                .collect()
        };
        let texts: Vec<String> = dom
            .descendants()
            .filter(|n| n.has_tag_name("p"))
            .map(runs)
            .collect();
        assert_eq!(
            texts,
            vec![
                "In-Transit",
                "a\tb\tc",
                "line\nwrap",
                "soft\nreturn",
                "pagebreak",
            ]
        );
        // The flattening helper carries the hyphen too, and nothing else: a
        // `w:tab` under `w:pPr/w:tabs` is a tab *stop*, not text.
        let props = roxmltree::Document::parse(
            r#"<w:p xmlns:w="w"><w:pPr><w:tabs><w:tab w:val="left"/></w:tabs></w:pPr>
               <w:r><w:t>co</w:t><w:noBreakHyphen/><w:t>op</w:t></w:r></w:p>"#,
        )
        .unwrap();
        let flat: String = props
            .root_element()
            .descendants()
            .filter_map(flat_text)
            .collect();
        assert_eq!(flat, "co-op");
    }

    /// docling#3946/#3951: Word wraps a table cell in a content control for
    /// cover pages and document-property fields, so the `w:tc` is no longer a
    /// direct child of the `w:tr`. Collecting only direct children skipped it,
    /// which slid every later cell of the row one column to the left (the grid
    /// cursor advances per emitted cell) and emptied a 1×1 layout table.
    #[test]
    fn a_cell_in_a_content_control_is_still_a_cell_of_its_row() {
        let cell = |t: &str| format!("<w:tc><w:p><w:r><w:t>{t}</w:t></w:r></w:p></w:tc>");
        let wrapped = |t: &str| {
            format!(
                "<w:sdt><w:sdtPr/><w:sdtContent>{}</w:sdtContent></w:sdt>",
                cell(t)
            )
        };
        let row = |body: String| {
            format!(
                r#"<w:document xmlns:w="w"><w:body><w:tbl><w:tr>{body}</w:tr></w:tbl></w:body></w:document>"#
            )
        };
        let texts = |xml: &str| {
            let dom = roxmltree::Document::parse(xml).unwrap();
            let tr = dom.descendants().find(|n| n.has_tag_name("tr")).unwrap();
            row_cells(tr)
                .into_iter()
                .map(|tc| {
                    tc.descendants()
                        .filter(|n| n.has_tag_name("t"))
                        .filter_map(|n| n.text())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let plain = row(format!("{}{}{}", cell("a"), cell("b"), cell("c")));
        let want = vec!["a".to_string(), "b".into(), "c".into()];
        assert_eq!(texts(&plain), want);
        // Wrapped in any position, the row keeps the same cells in the same order.
        for xml in [
            row(format!("{}{}{}", wrapped("a"), cell("b"), cell("c"))),
            row(format!("{}{}{}", cell("a"), wrapped("b"), cell("c"))),
            row(format!("{}{}{}", cell("a"), cell("b"), wrapped("c"))),
            row(format!("{}{}{}", wrapped("a"), cell("b"), wrapped("c"))),
        ] {
            assert_eq!(texts(&xml), want);
        }
        // Controls nest, and a control holding nothing contributes no cell.
        let nested = row(format!(
            "<w:sdt><w:sdtContent>{}</w:sdtContent></w:sdt>{}",
            wrapped("a"),
            cell("b")
        ));
        assert_eq!(texts(&nested), vec!["a".to_string(), "b".into()]);
        assert_eq!(
            texts(&row("<w:sdt><w:sdtContent/></w:sdt>".to_string())),
            Vec::<String>::new()
        );
    }

    /// #409: a code paragraph's text is python-docx's `Paragraph.text`, so a
    /// `<w:br/>` — whether it sits in its own run or between the `w:t`s of one
    /// run — is a newline and a tab is a tab. Flattening the subtree to `w:t`
    /// alone joined `total = a + b` and `print(total)` into one line. A page
    /// break still has no text, a hyperlink's runs count, a content control
    /// contributes its `w:t` text (docling's `.//w:sdtContent//w:t` xpath).
    #[test]
    fn plain_paragraph_text_keeps_line_breaks_and_tabs() {
        let xml = r#"<w:document xmlns:w="w"><w:body>
            <w:p><w:pPr><w:pStyle w:val="Code"/></w:pPr>
                <w:r><w:t xml:space="preserve">total = a + b</w:t></w:r><w:r><w:br/></w:r>
                <w:r><w:t>print(total)</w:t></w:r><w:r><w:br/></w:r><w:r><w:t># done</w:t></w:r></w:p>
            <w:p><w:r><w:t>x = 1</w:t><w:br/><w:t>y = 2</w:t><w:br/><w:t>z = x + y</w:t></w:r></w:p>
            <w:p><w:r><w:t>if x:</w:t><w:br/><w:tab/><w:t>y</w:t><w:br w:type="page"/></w:r></w:p>
            <w:p><w:r><w:t>see </w:t></w:r><w:hyperlink r:id="rId1" xmlns:r="r"><w:r><w:t>docs</w:t><w:br/><w:t>here</w:t></w:r></w:hyperlink></w:p>
            <w:p><w:sdt><w:sdtContent><w:r><w:t>ctrl</w:t><w:br/><w:t>text</w:t></w:r></w:sdtContent></w:sdt></w:p>
        </w:body></w:document>"#;
        let dom = roxmltree::Document::parse(xml).unwrap();
        let texts: Vec<String> = dom
            .descendants()
            .filter(|n| n.has_tag_name("p"))
            .map(plain_paragraph_text)
            .collect();
        assert_eq!(
            texts,
            vec![
                "total = a + b\nprint(total)\n# done",
                "x = 1\ny = 2\nz = x + y",
                "if x:\n\ty",
                "see docs\nhere",
                "ctrltext",
            ]
        );
    }

    /// #385: a list item's `first_in_list` is Word's list identity — a new
    /// `numId`, or body text since the last item, opens a list; the items of
    /// one `numId` continue it, across nesting and across an empty spacer
    /// paragraph (docling's `_manage_list_structure` + its ListGroup cache).
    /// The serializers draw every list boundary from this flag alone.
    #[test]
    fn list_boundaries_follow_word_list_identity() {
        use crate::backend::DeclarativeBackend;
        use docling_core::Node;
        let convert = |name: &str| {
            let path = format!(
                "{}/../../tests/data/docx/sources/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let bytes = std::fs::read(&path).expect("fixture exists");
            let src = crate::source::SourceDocument::from_bytes(
                name,
                crate::format::InputFormat::Docx,
                bytes,
            );
            super::DocxBackend::default()
                .convert(&src)
                .expect("converts")
        };
        let flags = |doc: &docling_core::DoclingDocument| -> Vec<(String, bool)> {
            doc.nodes()
                .iter()
                .filter_map(|n| match n {
                    Node::ListItem {
                        text,
                        first_in_list,
                        ..
                    } => Some((text.clone(), *first_in_list)),
                    _ => None,
                })
                .collect()
        };
        let lists = flags(&convert("docx_lists.docx"));
        let flag = |t: &str| {
            lists
                .iter()
                .find(|(text, _)| text == t)
                .unwrap_or_else(|| panic!("item {t:?} in {lists:?}"))
                .1
        };
        // Test 1: one bullet list.
        assert!(flag("List item 1"));
        assert!(!flag("List item 2"));
        // Test 3: nested items share the parent's numId, and are a list
        // group of their own under their item in docling's tree, which the
        // nodes are lowered from (#1426): the group opens a list. (The flat
        // walk flagged by `numId` alone and said no; nothing printed
        // differs — a deeper level is a list of its own in every export.)
        assert!(flag("List item 1.1"));
        // Test 7: four items of numId 2, then two single-item lists, each a
        // numId of its own, separated by empty paragraphs.
        assert!(flag("First item with numId 2"));
        assert!(!flag("Fourth item with numId 2"));
        let singles: Vec<bool> = lists
            .iter()
            .filter(|(t, _)| t == "Single item of a new list")
            .map(|(_, f)| *f)
            .collect();
        assert_eq!(singles, vec![true, true]);
        // docling#3902: prose between two items of one Word list ends it, an
        // empty spacer paragraph does not — `2. Second section` continues
        // the list that `- 1.2. Sub two` reopened after the prose.
        let spacer = flags(&convert("docx_list_blank_spacer.docx"));
        assert_eq!(
            spacer,
            vec![
                ("First section".to_string(), true),
                // The sub-list is a group of its own under its item.
                ("1.1. Sub one".to_string(), true),
                ("1.2. Sub two".to_string(), true),
                ("Second section".to_string(), false),
            ]
        );
    }

    /// docling's `_format_enum_counter`: letters wrap by repetition (aa, bb),
    /// roman numerals in either case, `decimalZero` pads to two digits.
    #[test]
    fn enum_counters_follow_num_fmt() {
        assert_eq!(format_enum_counter(1, Some("lowerLetter")), "a");
        assert_eq!(format_enum_counter(26, Some("lowerLetter")), "z");
        assert_eq!(format_enum_counter(27, Some("upperLetter")), "AA");
        assert_eq!(format_enum_counter(4, Some("lowerRoman")), "iv");
        assert_eq!(format_enum_counter(1994, Some("upperRoman")), "MCMXCIV");
        assert_eq!(format_enum_counter(7, Some("decimalZero")), "07");
        assert_eq!(format_enum_counter(7, Some("decimal")), "7");
        assert_eq!(format_enum_counter(7, None), "7");
        assert_eq!(format_enum_counter(0, Some("lowerLetter")), "0");
    }

    /// The `_get_heading_and_level` + `_split_text_and_number` lattice on a
    /// single label (#270 tail); levels are Markdown levels (docling + 1).
    #[test]
    fn heading_label_parsing_matches_docling() {
        // <text><digits> over the whole label, text trimming to "heading".
        assert_eq!(heading_label_level("Heading1"), Some(2));
        assert_eq!(heading_label_level("heading 3"), Some(4));
        // <digits><text>, the rest ignored (upstream's `^(\d+)(\D+)` alt).
        assert_eq!(heading_label_level("2Heading"), Some(3));
        // Custom "Heading 0" clamps to level 1 (md ##), "Heading 111" to 9
        // (docling#4319).
        assert_eq!(heading_label_level("Heading 0"), Some(2));
        assert_eq!(heading_label_level("Heading 111"), Some(10));
        assert_eq!(heading_label_level("Heading 99999"), Some(10));
        // A longer text part is not "heading": upstream's ("", 0) branch.
        assert_eq!(heading_label_level("My Heading 2"), None);
        // No digit split: heading only with a capital-H "Heading" in the raw
        // label (matches upstream's case-sensitive `"Heading" in p_style_id`).
        assert_eq!(heading_label_level("HeadingCustom"), Some(2));
        assert_eq!(heading_label_level("Heading 1a2"), Some(2));
        assert_eq!(heading_label_level("my heading"), None);
    }
}

#[cfg(test)]
mod inherited_heading_tests {
    use std::io::Write;

    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};

    /// A DOCX of `styles` (`<w:style>` elements) and `body` (`<w:body>`
    /// children), with the numbering of a single decimal list.
    fn docx(styles: &str, body: &str) -> crate::DoclingDocument {
        const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
        let document = format!(r#"<w:document xmlns:w="{W}"><w:body>{body}</w:body></w:document>"#);
        let styles = format!(r#"<w:styles xmlns:w="{W}">{styles}</w:styles>"#);
        let numbering = format!(
            r#"<w:numbering xmlns:w="{W}"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#
        );
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in [
            ("word/document.xml", document.as_str()),
            ("word/styles.xml", styles.as_str()),
            ("word/numbering.xml", numbering.as_str()),
        ] {
            zw.start_file(name, opts).unwrap();
            zw.write_all(content.as_bytes()).unwrap();
        }
        let bytes = zw.finish().unwrap().into_inner();
        let src = SourceDocument::from_bytes("t.docx", InputFormat::Docx, bytes);
        super::DocxBackend::default().convert(&src).unwrap()
    }

    fn style(id: &str, based_on: Option<&str>, outline: Option<u8>) -> String {
        let based = based_on
            .map(|b| format!(r#"<w:basedOn w:val="{b}"/>"#))
            .unwrap_or_default();
        let ppr = outline
            .map(|o| format!(r#"<w:pPr><w:outlineLvl w:val="{o}"/></w:pPr>"#))
            .unwrap_or_default();
        format!(
            r#"<w:style w:type="paragraph" w:styleId="{id}"><w:name w:val="{id}"/>{based}{ppr}</w:style>"#
        )
    }

    fn para(style: &str, text: &str, numbered: bool) -> String {
        let num = if numbered {
            r#"<w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr>"#
        } else {
            ""
        };
        format!(
            r#"<w:p><w:pPr><w:pStyle w:val="{style}"/>{num}</w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
        )
    }

    /// #841: a style two (or more) `basedOn` hops from Heading 2 is a level-2
    /// heading, a numbered one too (not a list item); a custom style's own
    /// `w:outlineLvl` promotes it through the chain as well; an explicit
    /// body-text outline (9) on the way up is not a heading whatever it is
    /// based on; a cyclic chain terminates as body text.
    #[test]
    fn heading_styles_inherit_through_the_whole_based_on_chain() {
        let styles = [
            style("Heading2", Some("Normal"), Some(1)),
            style("SectionTitleL2", Some("Heading2"), None),
            style("SubSectionTitleL2", Some("SectionTitleL2"), None),
            style("Deep", Some("SubSectionTitleL2"), None),
            style("Outlined", Some("Normal"), Some(2)),
            style("ViaOutline", Some("Outlined"), None),
            style("BodyOptOut", Some("SectionTitleL2"), Some(9)),
            style("LoopA", Some("LoopB"), None),
            style("LoopB", Some("LoopA"), None),
        ]
        .concat();
        let body = [
            para("SubSectionTitleL2", "Two hops", false),
            para("Deep", "Three hops numbered", true),
            para("ViaOutline", "Outline two hops", false),
            para("BodyOptOut", "Opted out", false),
            para("LoopA", "Cyclic", false),
            para("Normal", "Body.", false),
        ]
        .concat();
        let doc = docx(&styles, &body);
        assert_eq!(
            doc.export_to_markdown(),
            "### Two hops\n\n### 1 Three hops numbered\n\n#### Outline two hops\n\nOpted out\n\nCyclic\n\nBody.\n"
        );
        let json = doc.export_to_json();
        assert_eq!(json.matches("\"section_header\"").count(), 3, "{json}");
        assert!(!json.contains("\"list_item\""), "{json}");
    }
}

#[cfg(test)]
mod fragment_rels_tests {
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};

    /// docling#4243 (2.128): a relationship whose target is a bare fragment
    /// (`Target="#anchor"`, an internal bookmark some generators write as a
    /// relationship) is dropped before the package is read — the hyperlink
    /// keeps its text and carries no target, and a real link still resolves.
    #[test]
    fn fragment_only_relationship_targets_are_dropped() {
        use std::io::Write;
        let body = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body>
<w:p><w:r><w:t xml:space="preserve">see </w:t></w:r><w:hyperlink r:id="rId1"><w:r><w:t>the annex</w:t></w:r></w:hyperlink><w:r><w:t xml:space="preserve"> and </w:t></w:r><w:hyperlink r:id="rId2"><w:r><w:t>the site</w:t></w:r></w:hyperlink></w:p>
</w:body></w:document>"#;
        let rels = r##"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="#_Proc%C3%A9dures" TargetMode="External"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com" TargetMode="External"/></Relationships>"##;
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in [
            ("word/document.xml", body),
            ("word/_rels/document.xml.rels", rels),
        ] {
            zw.start_file(name, opts).unwrap();
            zw.write_all(content.as_bytes()).unwrap();
        }
        let bytes = zw.finish().unwrap().into_inner();
        let src = SourceDocument::from_bytes("t.docx", InputFormat::Docx, bytes);
        let md = super::DocxBackend::default()
            .convert(&src)
            .unwrap()
            .export_to_markdown();
        assert_eq!(md, "see the annex and [the site](https://example.com/)\n");
    }
}

#[cfg(test)]
mod main_part_tests {
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};

    const RELS_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
    const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    fn package(main: &str, styles: &str, strict: bool) -> Vec<u8> {
        use std::io::Write;
        let office_rel = if strict {
            "http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument".to_string()
        } else {
            format!("{OFFICE}/officeDocument")
        };
        let types = format!(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/{main}" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#
        );
        let root_rels = format!(
            r#"<Relationships xmlns="{RELS_NS}"><Relationship Id="R1" Type="{office_rel}" Target="/word/{main}"/></Relationships>"#
        );
        let doc_rels = format!(
            r#"<Relationships xmlns="{RELS_NS}"><Relationship Id="rId1" Type="{OFFICE}/styles" Target="{styles}"/><Relationship Id="rId2" Type="{OFFICE}/hyperlink" Target="https://example.com" TargetMode="External"/></Relationships>"#
        );
        let document = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">Hello from the </w:t></w:r><w:hyperlink r:id="rId2"><w:r><w:t>main document part</w:t></w:r></w:hyperlink><w:r><w:t>.</w:t></w:r></w:p></w:body></w:document>"#;
        let styles_xml = r#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style></w:styles>"#;
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let parts = [
            ("[Content_Types].xml".to_string(), types),
            ("_rels/.rels".to_string(), root_rels),
            (format!("word/{main}"), document.to_string()),
            (format!("word/_rels/{main}.rels"), doc_rels),
            (format!("word/{styles}"), styles_xml.to_string()),
        ];
        for (name, content) in parts {
            zw.start_file(name, opts).unwrap();
            zw.write_all(content.as_bytes()).unwrap();
        }
        zw.finish().unwrap().into_inner()
    }

    fn markdown(bytes: Vec<u8>) -> String {
        let src = SourceDocument::from_bytes("t.docx", InputFormat::Docx, bytes);
        super::DocxBackend::default()
            .convert(&src)
            .unwrap()
            .export_to_markdown()
    }

    /// #1236: the main part is the one `_rels/.rels`'s `officeDocument`
    /// relationship names (`word/document2.xml`), its own relationships are
    /// `word/_rels/document2.xml.rels` (the hyperlink), and the styles part
    /// it names (`styles2.xml`) is the one read — the same output as the
    /// conventional package. Transitional and strict relationship types.
    #[test]
    fn main_part_named_by_the_package_relationship() {
        let expected = "## Title\n\nHello from the [main document part](https://example.com/).\n";
        assert_eq!(
            markdown(package("document.xml", "styles.xml", false)),
            expected
        );
        assert_eq!(
            markdown(package("document2.xml", "styles2.xml", false)),
            expected
        );
        assert_eq!(
            markdown(package("document2.xml", "styles.xml", true)),
            expected
        );
        // Format detection without an extension hint goes by the same
        // relationship and the main part's content type.
        assert_eq!(
            crate::sniff::detect(&package("document2.xml", "styles.xml", false)),
            Some(InputFormat::Docx)
        );
    }
}
