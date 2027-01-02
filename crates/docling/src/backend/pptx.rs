//! PPTX (PowerPoint) backend.
//!
//! Ports docling's `MsPowerpointDocumentBackend`: each slide's shape tree is
//! walked in order, emitting titles, paragraphs, bullet/numbered lists, tables,
//! and pictures. Bullet detection follows docling's `_get_effective_list_marker`:
//! the paragraph's own `a:pPr` marker wins (`buNone`/`buChar`/`buAutoNum`/
//! `buBlip`), then the owning shape's `a:lstStyle` level properties for the
//! paragraph's level supply an inherited one (#406); a placeholder then reads
//! its layout placeholder's `a:lstStyle` and, through it, the master's
//! `p:txStyles` (#627, docling#4581); with no marker anywhere an indented
//! paragraph is a list item (docling's `level > 0` fallback) and any other
//! stays a paragraph.
//!
//! The walk builds two things at once. The flat [`Node`] stream is what
//! Markdown / DocLang / LaTeX render. The JSON export reads docling's item
//! tree instead ([`docling_core::tree::ItemTree`], filled here as
//! `MsPowerpointDocumentBackend._walk_linear` would): one `chapter` group per
//! slide, a `paragraph`/`title` text or a `list` group of `list_item`s per
//! text shape, tables with only their non-empty cells, pictures with the
//! file's dpi, charts as classified pictures with a caption, speaker notes
//! and `comment_section` groups on the `notes` layer — every item carrying
//! upstream's provenance verbatim (the shape's EMU box tagged `BOTTOMLEFT`,
//! a `charspan` over the item's text) and numbered in creation order. The
//! slides convert in parallel; each one's fragment is merged in slide order
//! with [`ItemTree::append`], which renumbers it as if built sequentially.

use std::collections::{HashMap, HashSet};

use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeKind, TreeProv};
use docling_core::{
    ContentLayer, DoclingDocument, Node, PictureDescription, PictureImage, Table, TableCell,
    TableStructure,
};
use rayon::prelude::*;
use roxmltree::{Document, Node as XmlNode};

use crate::backend::docx::format_enum_counter;
use crate::backend::docx_drawingml::{self, Rendered, SmartArt, Theme};
use crate::backend::media::{media_ref, MediaKind};
use crate::backend::ooxml::{
    content_type, image_dpi, is_metafile, picture_image, resolve, Package,
};
use crate::backend::pptx_chart::{self, PptxChart};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

pub struct PptxBackend;

impl DeclarativeBackend for PptxBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        PptxOptions::default().convert(source)
    }
}

/// A deck's conversion options: what its drawings become (#1382). docling
/// reads a slide's shapes as their texts alone and drops a SmartArt
/// graphic; with `render_drawings` on, a drawing — a group of shapes, the
/// shapes that connectors join, a SmartArt graphic — is also one SVG
/// picture (`docx_drawingml`, as a Word drawing is, #858) before its texts,
/// and its flowchart, when its connectors name the shapes they join, an
/// `extract_diagrams` code item after it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PptxOptions {
    /// `render_drawings`: off by default, docling's reading.
    pub(crate) render_drawings: bool,
    /// `extract_diagrams`.
    pub(crate) extract_diagrams: crate::DiagramFormat,
}

/// The drawing context of a deck converted with `render_drawings` (#1382):
/// the theme its shapes' colours resolve through, and the diagram format.
struct DeckDrawings {
    theme: Theme,
    diagrams: crate::DiagramFormat,
}

impl DeclarativeBackend for PptxOptions {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let mut pkg = Package::open(&source.bytes)
            .ok_or_else(|| ConversionError::Parse("pptx: bad zip".into()))?;
        pkg.check_limits(&super::ooxml::PackageLimits::from_env())
            .map_err(|e| ConversionError::with_source("pptx", e))?;
        // The main part by the package's `officeDocument` relationship
        // (#1236), read as `ppt/presentation.xml` when it is named otherwise.
        pkg.follow_main_part(
            "ppt/presentation.xml",
            &[("/commentAuthors", "ppt/commentAuthors.xml")],
        );
        let mut doc = DoclingDocument::new(&source.name);

        let presentation = pkg
            .read("ppt/presentation.xml")
            .ok_or_else(|| ConversionError::Parse("pptx: no presentation.xml".into()))?;
        let slide_size = slide_size(&presentation);
        let content_types = pkg.read("[Content_Types].xml").unwrap_or_default();
        let rid_to_part: HashMap<String, String> = pkg
            .rels_for("ppt/presentation.xml")
            .iter()
            .map(|r| (r.id.clone(), resolve("ppt", &r.target)))
            .collect();
        let authors = comment_authors(&mut pkg);
        // #1382: the presentation's theme (its relationship from
        // `presentation.xml`) and default text size, for the drawings.
        let deck_drawings = self.render_drawings.then(|| {
            let theme = pkg
                .rels_for("ppt/presentation.xml")
                .iter()
                .find(|r| !r.external && r.rel_type.ends_with("/theme"))
                .and_then(|r| pkg.read(&resolve("ppt", &r.target)))
                .map(|xml| Theme::parse(&xml))
                .unwrap_or_default()
                .with_default_size(docx_drawingml::presentation_text_size(&presentation));
            DeckDrawings {
                theme,
                diagrams: self.extract_diagrams,
            }
        });

        // Slides are independent, so they convert in parallel — each worker
        // clones the package (cheap: shared bytes + zip central directory)
        // and builds its fragment; the ordered collect keeps output identical
        // to the sequential walk.
        let slides: Vec<(usize, String)> = slide_rids(&presentation)
            .into_iter()
            .enumerate()
            .filter_map(|(ix, rid)| rid_to_part.get(&rid).map(|p| (ix, p.clone())))
            .collect();
        // docling#5602: a slide listed several times in `sldIdLst` is walked
        // once per listing, so it counts once per listing.
        let slide_parts: Vec<String> = slides.iter().map(|(_, p)| p.clone()).collect();
        pkg.check_reference_total(&slide_parts, &super::ooxml::PackageLimits::from_env())
            .map_err(|e| ConversionError::with_source("pptx", e))?;
        let frags: Vec<Option<SlideFrag>> = slides
            .par_iter()
            .map(|(ix, part)| {
                convert_slide(
                    pkg.clone(),
                    part,
                    *ix,
                    slide_size,
                    &content_types,
                    &authors,
                    deck_drawings.as_ref(),
                )
            })
            .collect();
        // #1698: the runs of an inline group keep their own spaces
        // (`styled_runs` trims only the block's outer edges, docling's
        // `trim_run_edges`), so no legacy `" "` join is put between them.
        let mut tree = ItemTree {
            inline_whitespace: true,
            ..ItemTree::default()
        };
        for ((slide_ix, _), frag) in slides.into_iter().zip(frags) {
            let Some(SlideFrag { tree: slide_tree }) = frag else {
                continue;
            };
            tree.append(slide_tree);
            // docling records every slide as a page sized in EMU, which is
            // what its item provenance is expressed in (#402).
            doc.push(Node::PageInfo {
                page_no: slide_ix + 1,
                width: slide_size.0 as f32,
                height: slide_size.1 as f32,
            });
            // docling gives each slide a `chapter` group named `slide-{0-based}`
            // and hangs everything the slide holds off it (#402), so a note or
            // a caption belongs to its slide rather than to the document body.
            // Groups are transparent to Markdown and DocLang, so only the JSON
            // gains the structure.
            // DocLang page break: docling's serializer places each slide
            // boundary's break *after* the following slide's content (every
            // slide beyond the first trails one — same artifact as XLSX
            // sheets, see the xlsx module docs).
            // Review comments (`p:cm`) carry no provenance, so they serialize
            // after the page break, matching docling's comment_section groups.
        }
        // The JSON serializes docling's item tree (see the module docs) —
        // and every other serializer reads the nodes lowered from it
        // (#1426); the nodes built above are what the lowering is held to.
        doc.tree = Some(tree);
        super::lower::lower_tree(&mut doc, docling_core::tree::TreeFlavor::Backend);
        Ok(doc)
    }
}

/// One converted slide: its flat content nodes (shapes + speaker notes), its
/// review-comment nodes, and its fragment of docling's item tree (the slide
/// group with everything under it, then the slide's `comment_section`
/// groups as body children — upstream's creation order within a slide).
struct SlideFrag {
    tree: ItemTree,
}

/// What every shape handler on a slide reads.
struct SlideCtx<'a> {
    /// Relationship ids whose target is an image-typed part.
    valid_imgs: &'a HashSet<String>,
    /// The decodable ones, with their pixels.
    images: &'a HashMap<String, PictureImage>,
    /// The undecodable ones that are Windows metafiles: docling keeps those
    /// as payload-less pictures and drops any other undecodable image.
    metafiles: &'a HashSet<String>,
    /// Native chart parts by relationship id (#756).
    charts: &'a HashMap<String, PptxChart>,
    /// Every relationship target of the slide part by id, as written — what
    /// a shape's `a:hlinkClick` resolves through (#767).
    targets: &'a HashMap<String, String>,
    /// Every relationship's location by id: the part's path inside the
    /// package (`ppt/media/media1.mp4`), or the link target of an external
    /// one — where a slide's video or audio file is (docling#4752).
    locations: &'a HashMap<String, String>,
    slide_size: (i64, i64),
    phmap: &'a PhMap,
    /// 1-based slide number — docling's `page_no`.
    page_no: usize,
    /// `render_drawings` (#1382): the deck's theme and diagram format;
    /// `None` = docling's reading, the drawings as their texts alone.
    drawings: Option<&'a DeckDrawings>,
    /// The slide's SmartArt graphics with the drawings Office cached for
    /// them (#1382), always read (a graphic without one is its text), drawn
    /// only under `render_drawings`.
    smart_art: &'a SmartArt,
    /// The text of the SmartArt graphics Office cached no drawing for
    /// (#1411), by the same relationship ids: [`smart_art_outline`].
    smart_art_text: &'a HashMap<String, Vec<(usize, String)>>,
}

/// What every shape handler on a slide writes: the tree fragment, whose
/// `slide` group every body item hangs off.
struct SlideOut {
    tree: ItemTree,
    slide: usize,
}

impl SlideOut {
    /// How many tree items have been written so far — for
    /// [`move_to_layer`](Self::move_to_layer).
    fn mark(&self) -> usize {
        self.tree.items.len()
    }

    /// Move what was written since `mark` from the layers in `from` (`None`
    /// = body) to `layer`, as docling re-tags `item.content_layer`. Items on
    /// a layer not in `from` (speaker notes, comments) keep it.
    fn move_to_layer(&mut self, items: usize, layer: ContentLayer, from: &[Option<ContentLayer>]) {
        for item in &mut self.tree.items[items..] {
            if from.contains(&item.layer) {
                item.layer = Some(layer);
            }
        }
    }
}

/// Convert one slide part, or `None` when the part is absent or not parsable
/// XML (such a slide contributes nothing — not even a page break).
fn convert_slide(
    mut pkg: Package,
    part: &str,
    slide_ix: usize,
    slide_size: (i64, i64),
    content_types: &str,
    authors: &HashMap<String, (String, String)>,
    drawings: Option<&DeckDrawings>,
) -> Option<SlideFrag> {
    // Placeholder geometry inherited from the slide's layout → master,
    // for shapes that carry no own `<a:xfrm>` (python-pptx resolves
    // `shape.left/top/...` up this chain).
    let phmap = slide_placeholders(&mut pkg, part);
    // Relationship ids whose target is a real, image-typed part — only
    // these become pictures (linked/missing/wrong-type blips are dropped,
    // matching python-pptx + PIL).
    let dir = part
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or("")
        .to_string();
    let mut valid_imgs: HashSet<String> = HashSet::new();
    let mut images: HashMap<String, PictureImage> = HashMap::new();
    let mut metafiles: HashSet<String> = HashSet::new();
    // Native charts (docling PR #3794, every plot since docling#4773): each
    // chart part parsed up front as python-pptx reads it, keyed by its
    // relationship id — see `pptx_chart`.
    let mut charts: HashMap<String, PptxChart> = HashMap::new();
    let rels = pkg.rels_for(part);
    let targets: HashMap<String, String> = rels
        .iter()
        .map(|r| (r.id.clone(), r.target.clone()))
        .collect();
    let locations: HashMap<String, String> = rels
        .iter()
        .map(|r| {
            let at = if r.external {
                r.target.clone()
            } else {
                resolve(&dir, &r.target).trim_start_matches('/').to_string()
            };
            (r.id.clone(), at)
        })
        .collect();
    for r in rels {
        let p = resolve(&dir, &r.target);
        if r.rel_type.ends_with("/chart") {
            if let Some(chart) = pkg.read(&p).as_deref().and_then(pptx_chart::parse) {
                charts.insert(r.id.clone(), chart);
            }
            continue;
        }
        // An Office 2016 chart (`…/2014/relationships/chartEx`, docling#5371):
        // a part that cannot be read still makes a picture, without data.
        if r.rel_type.ends_with("/chartEx") {
            let chart = pkg
                .read(&p)
                .as_deref()
                .and_then(super::pptx_chartex::parse)
                .unwrap_or_else(|| {
                    eprintln!("docling: Could not read an Office 2016 chart: {p}");
                    super::pptx_chartex::unreadable()
                });
            charts.insert(r.id.clone(), chart);
            continue;
        }
        if !content_type(content_types, &p)
            .map(|ct| ct.starts_with("image/"))
            .unwrap_or(false)
        {
            continue;
        }
        valid_imgs.insert(r.id.clone());
        // Decodable images carry their pixels for export; the rest still
        // emit a placeholder picture.
        if let Some(bytes) = pkg.read_bytes(&p) {
            let is_meta = is_metafile(&bytes);
            match picture_image(&p, bytes) {
                Some(img) => {
                    images.insert(r.id, img);
                }
                None if is_meta => {
                    metafiles.insert(r.id);
                }
                None => {}
            }
        }
    }

    // #1411: a graphic without a cached drawing keeps its text, whatever
    // `render_drawings` says.
    let (smart_art, undrawn) = docx_drawingml::slide_smart_art(&mut pkg, part);
    let smart_art_text: HashMap<String, Vec<(usize, String)>> = undrawn
        .into_iter()
        .map(|(id, data)| (id, smart_art_outline(&data)))
        .collect();

    let xml = pkg.read(part)?;
    // `mc:AlternateContent` settled before parsing, as the DOCX backends do
    // (`mc.rs`): PowerPoint stores a text box holding an equation as an
    // `a14` Choice with a picture Fallback (#575), and the Choice is read.
    // python-pptx iterates only the known shape elements, so docling drops
    // every such block — equations, and any other shape behind a Choice,
    // whose Fallback is kept here; a deliberate divergence (the content is
    // what PowerPoint and anydoc show).
    // An Office 2016 chart's frame is kept first (#1165, docling#5371).
    let xml = super::mc::resolve_chartex_frames(&xml);
    let xml = super::mc::resolve_alternate_content(&xml);
    let slide = Document::parse(&xml).ok()?;
    let page_no = slide_ix + 1;
    let ctx = SlideCtx {
        valid_imgs: &valid_imgs,
        images: &images,
        metafiles: &metafiles,
        charts: &charts,
        targets: &targets,
        locations: &locations,
        slide_size,
        phmap: &phmap,
        page_no,
        drawings,
        smart_art: &smart_art,
        smart_art_text: &smart_art_text,
    };
    let mut out = SlideOut {
        tree: ItemTree::default(),
        slide: 0,
    };
    // docling's `slide-{0-based}` chapter group, created before the page.
    out.slide = out.tree.add(
        None,
        None,
        TreeKind::Group {
            label: "chapter".into(),
            name: format!("slide-{slide_ix}"),
        },
    );
    if let Some(tree) = descendant(slide.root_element(), "spTree") {
        // #1382: the shapes connectors join outside any group, each set
        // drawn before the first of its shapes in reading order.
        let joined = match ctx.drawings {
            Some(_) => joined_shapes(tree),
            None => Vec::new(),
        };
        let mut drawn = vec![false; joined.len()];
        for shape in shapes_by_position(tree, &phmap) {
            if let Some(set) = joined.iter().position(|set| set.contains(&shape)) {
                if !std::mem::replace(&mut drawn[set], true) {
                    push_joined_drawing(&joined[set], &ctx, &mut out);
                }
            }
            handle_shape(shape, &ctx, &mut out);
        }
    }
    // #1627: the text boxes the slide shows from its layout and master.
    let hides_backdrop = shows_no_master_shapes(slide.root_element());
    slide_backdrop_text(hides_backdrop, &ctx, &mut pkg, &mut out);
    // Speaker notes are slide content (docling gives them a zero-bbox
    // provenance on the slide's page), so they precede the page break.
    slide_notes(&mut pkg, part, &dir, page_no, &mut out);
    // docling#4647: PowerPoint does not present a slide marked `show="0"`
    // (Hide Slide), so its content — the slide's chapter group, its body and
    // its furniture — moves to the invisible layer, like a hidden Excel
    // sheet: available, but out of the default exports. Speaker notes keep
    // the notes layer.
    if matches!(
        slide.root_element().attribute("show"),
        Some("0") | Some("false")
    ) {
        out.move_to_layer(
            0,
            ContentLayer::Invisible,
            &[None, Some(ContentLayer::Furniture)],
        );
    }
    slide_comments(&mut pkg, part, &dir, slide_ix, authors, &mut out.tree);
    Some(SlideFrag { tree: out.tree })
}

/// `showMasterSp="0"` on a slide or layout ("Hide Background Graphics"):
/// the shapes of what it is based on are not shown on it.
fn shows_no_master_shapes(root: XmlNode) -> bool {
    matches!(root.attribute("showMasterSp"), Some("0") | Some("false"))
}

/// #1627: the text a slide shows from its layout and its master — a text
/// box placed on them that is not a placeholder (a project name, a
/// confidentiality notice), which PowerPoint draws on every slide based on
/// them — on the slide's furniture layer, master first, as the DOCX
/// backend has a page's header and footer. A deliberate divergence:
/// python-pptx's `slide.shapes` holds the slide's own shapes only, so
/// docling reads none of them; on the furniture layer the default exports
/// stay docling's. Placeholders stay out (a layout's prompt text; a slide
/// fills its own), and so do the layout's master shapes under its
/// `showMasterSp="0"`, and both under the slide's. Only text shapes are
/// read: a picture or drawing there is background art.
fn slide_backdrop_text(hidden: bool, ctx: &SlideCtx, pkg: &mut Package, out: &mut SlideOut) {
    if hidden {
        return;
    }
    // Parsed only for a shape that can be one ([`may_hold_backdrop_text`]):
    // nearly every deck's layouts and master hold placeholders alone.
    for (part, xml) in &ctx.phmap.backdrop {
        let Ok(doc) = Document::parse(xml) else {
            continue;
        };
        let Some(tree) = descendant(doc.root_element(), "spTree") else {
            continue;
        };
        let mut shapes = Vec::new();
        backdrop_shapes(tree, &mut shapes);
        if shapes.is_empty() {
            continue;
        }
        // A link on the shape resolves through its own part's relationships.
        let dir = part.rsplit_once('/').map_or("", |(d, _)| d).to_string();
        let rels = pkg.rels_for(part);
        let targets: HashMap<String, String> = rels
            .iter()
            .map(|r| (r.id.clone(), r.target.clone()))
            .collect();
        let locations: HashMap<String, String> = rels
            .iter()
            .map(|r| {
                let at = if r.external {
                    r.target.clone()
                } else {
                    resolve(&dir, &r.target).trim_start_matches('/').to_string()
                };
                (r.id.clone(), at)
            })
            .collect();
        let empty_imgs = HashSet::new();
        let empty_pictures = HashMap::new();
        let empty_charts = HashMap::new();
        let empty_text = HashMap::new();
        let part_ctx = SlideCtx {
            valid_imgs: &empty_imgs,
            images: &empty_pictures,
            metafiles: &empty_imgs,
            charts: &empty_charts,
            targets: &targets,
            locations: &locations,
            slide_size: ctx.slide_size,
            phmap: ctx.phmap,
            page_no: ctx.page_no,
            drawings: None,
            smart_art: ctx.smart_art,
            smart_art_text: &empty_text,
        };
        let mark = out.mark();
        for shape in shapes {
            handle_text_shape(shape, &part_ctx, out);
        }
        out.move_to_layer(mark, ContentLayer::Furniture, &[None]);
    }
}

/// The shown shapes of a layout or master that are not placeholders, those
/// in a group (`p:grpSp`, at any depth) included, in document order.
fn backdrop_shapes<'a, 'i>(tree: XmlNode<'a, 'i>, out: &mut Vec<XmlNode<'a, 'i>>) {
    for shape in tree.children().filter(|n| !is_hidden_shape(*n)) {
        if shape.has_tag_name("grpSp") {
            backdrop_shapes(shape, out);
        } else if shape.has_tag_name("sp") && descendant(shape, "ph").is_none() {
            out.push(shape);
        }
    }
}

/// Whether a layout or master part may hold a text shape that is not a
/// placeholder (#1627): a `p:sp` with text and no `p:ph`, by a scan of the
/// text — a part written with another prefix than `p:` is parsed anyway.
fn may_hold_backdrop_text(xml: &str) -> bool {
    if !xml.contains("<p:spTree") {
        return true;
    }
    let mut rest = xml;
    while let Some(at) = rest.find("<p:sp") {
        rest = rest.get(at + "<p:sp".len()..).unwrap_or("");
        if !(rest.starts_with('>') || rest.starts_with(' ')) {
            continue;
        }
        let end = rest.find("</p:sp>").unwrap_or(rest.len());
        let shape = rest.get(..end).unwrap_or("");
        if !shape.contains("<p:ph") && (shape.contains("<a:t>") || shape.contains("<a:t ")) {
            return true;
        }
        rest = rest.get(end..).unwrap_or("");
    }
    false
}

/// Author id → (name, initials) from `ppt/commentAuthors.xml`.
fn comment_authors(pkg: &mut Package) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let Some(xml) = pkg.read("ppt/commentAuthors.xml") else {
        return map;
    };
    let Ok(doc) = Document::parse(&xml) else {
        return map;
    };
    for a in doc.descendants().filter(|n| n.has_tag_name("cmAuthor")) {
        map.insert(
            a.attribute("id").unwrap_or("").to_string(),
            (
                a.attribute("name").unwrap_or("").to_string(),
                a.attribute("initials").unwrap_or("").to_string(),
            ),
        );
    }
    map
}

/// Emit a slide's speaker notes: python-pptx's `notes_text_frame.text` (the
/// body placeholder's paragraphs joined with newlines, soft breaks as `\v`),
/// stripped, as one notes-layer text with a zero-bbox location.
fn slide_notes(pkg: &mut Package, part: &str, dir: &str, page_no: usize, out: &mut SlideOut) {
    for r in pkg.rels_for(part) {
        if !r.rel_type.ends_with("/notesSlide") {
            continue;
        }
        let p = resolve(dir, &r.target);
        let Some(xml) = pkg.read(&p) else {
            continue;
        };
        let Ok(ndoc) = Document::parse(&xml) else {
            continue;
        };
        let body = ndoc.descendants().find(|n| {
            n.has_tag_name("sp")
                && n.descendants()
                    .any(|d| d.has_tag_name("ph") && d.attribute("type") == Some("body"))
        });
        let Some(tx) = body.and_then(|sp| descendant(sp, "txBody")) else {
            continue;
        };
        let text = tx
            .children()
            .filter(|n| n.has_tag_name("p"))
            .map(|p| {
                let mut s = String::new();
                for child in p.children().filter(XmlNode::is_element) {
                    match child.tag_name().name() {
                        "r" | "fld" => {
                            if let Some(t) = child.children().find(|n| n.has_tag_name("t")) {
                                s.push_str(t.text().unwrap_or(""));
                            }
                        }
                        "br" => s.push('\u{b}'),
                        _ => {}
                    }
                }
                s
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.trim();
        if !text.is_empty() {
            // docling: a `text` item on the notes layer under the slide, with
            // a zero `BoundingBox()` — top-left origin, unlike the shapes.
            out.tree.add_with_prov(
                Some(out.slide),
                Some(ContentLayer::Notes),
                text_kind("text", text),
                TreeProv {
                    page_no,
                    bbox: [0.0; 4],
                    bottom_left: false,
                    charspan: [0, text.chars().count()],
                },
            );
        }
    }
}

/// A plain text item of the tree: docling's `add_text(label, text)`.
fn text_kind(label: &str, text: &str) -> TreeKind {
    linked_text_kind(label, text, None)
}

/// A text item of the tree carrying its shape's hyperlink, if any.
fn linked_text_kind(label: &str, text: &str, hyperlink: Option<&str>) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting: None,
        hyperlink: hyperlink.map(str::to_string),
        level: None,
        list: None,
    }
}

/// The link on a whole shape — docling's `_shape_hyperlink` (docling#4787,
/// 2.139, #767): the `a:hlinkClick` under the shape's `p:cNvPr`, resolved
/// through the slide's relationships. Only python-pptx's `HYPERLINK` (no
/// `action` attribute) and `OPEN_FILE` (`ppaction://hlinkfile`) actions
/// count: a jump to another slide also carries a relationship target
/// (`slide2.xml`), but nothing a reader can follow. A target without a
/// scheme is kept as a path (`appendix/notes.docx`), an absolute one
/// normalized like pydantic's `AnyUrl` and dropped when malformed — the
/// rules the ODF backend's links follow.
fn shape_hyperlink(shape: XmlNode, ctx: &SlideCtx) -> Option<String> {
    let click = shape
        .children()
        .filter(XmlNode::is_element)
        .flat_map(|nv| nv.children().filter(|c| c.has_tag_name("cNvPr")))
        .find_map(|pr| pr.children().find(|c| c.has_tag_name("hlinkClick")))?;
    click_target(click, ctx)
}

/// The address an `a:hlinkClick` leads to, by [`shape_hyperlink`]'s rules —
/// a shape's or, since docling#4443, a run's (#1550).
fn click_target(click: XmlNode, ctx: &SlideCtx) -> Option<String> {
    if let Some(action) = click.attribute("action") {
        // python-pptx's `action_verb`: the URL before any `?`, past its
        // 11-character `ppaction://` prefix.
        let verb = action
            .split('?')
            .next()
            .unwrap_or("")
            .get(11..)
            .unwrap_or("");
        if verb != "hlinkfile" {
            return None;
        }
    }
    let id = click
        .attributes()
        .find(|a| a.name() == "id")
        .map(|a| a.value())
        .filter(|id| !id.is_empty())?;
    let address = ctx.targets.get(id).filter(|t| !t.is_empty())?;
    super::odf::hyperlink_from_href(Some(address))
}

/// Emit a slide's review comments as notes-layer texts, docling's format:
/// `[author: Name (IN), time: dt]: text` (either metadata part may be absent;
/// `dt` is the raw attribute string). In the tree each one is a
/// `comment_section` group named `comment-slide{page}-{idx}` (the comment's
/// `idx`, else the 0-based slide index) under the body, holding the note.
fn slide_comments(
    pkg: &mut Package,
    part: &str,
    dir: &str,
    slide_ix: usize,
    authors: &HashMap<String, (String, String)>,
    tree: &mut ItemTree,
) {
    for r in pkg.rels_for(part) {
        if !r.rel_type.ends_with("/comments") {
            continue;
        }
        let p = resolve(dir, &r.target);
        let Some(xml) = pkg.read(&p) else {
            continue;
        };
        let Ok(cdoc) = Document::parse(&xml) else {
            continue;
        };
        for cm in cdoc.descendants().filter(|n| n.has_tag_name("cm")) {
            let text = cm
                .children()
                .find(|n| n.has_tag_name("text"))
                .and_then(|t| t.text())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                continue;
            }
            let mut meta = Vec::new();
            if let Some((name, initials)) = authors.get(cm.attribute("authorId").unwrap_or("")) {
                if !name.is_empty() {
                    let mut a = format!("author: {name}");
                    if !initials.is_empty() {
                        a.push_str(&format!(" ({initials})"));
                    }
                    meta.push(a);
                }
            }
            if let Some(dt) = cm.attribute("dt").filter(|d| !d.is_empty()) {
                meta.push(format!("time: {dt}"));
            }
            let full = if meta.is_empty() {
                text.to_string()
            } else {
                format!("[{}]: {}", meta.join(", "), text)
            };
            let idx = cm
                .attribute("idx")
                .unwrap_or(&slide_ix.to_string())
                .to_string();
            let group = tree.add(
                None,
                Some(ContentLayer::Notes),
                TreeKind::Group {
                    label: "comment_section".into(),
                    name: format!("comment-slide{}-{idx}", slide_ix + 1),
                },
            );
            tree.add(
                Some(group),
                Some(ContentLayer::Notes),
                text_kind("text", &full),
            );
        }
    }
}

/// Ordered slide relationship ids from `<p:sldIdLst>`.
fn slide_rids(presentation: &str) -> Vec<String> {
    let Ok(doc) = Document::parse(presentation) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|n| n.has_tag_name("sldId"))
        .filter_map(|n| {
            n.attributes()
                .find(|a| a.name() == "id" && a.namespace().is_some())
                .map(|a| a.value().to_string())
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
/// Order a shape collection in visual reading order (docling#3393's
/// `_iter_shapes_by_position`): resolve each shape's top/left (its own
/// `<a:xfrm>`, else the inherited placeholder geometry — python-pptx's
/// `shape.top`), sort by top (stable, so ties keep z-order), band shapes whose
/// top sits within 0.05" (45720 EMU) of the *previous* shape's top into one
/// row — adjacency is chained, so a contiguous band can span several
/// tolerance steps — and sort each row left-to-right. Shapes with no
/// resolvable geometry sort last in their original order (upstream's
/// `fallback_position`).
fn shapes_by_position<'a>(tree: XmlNode<'a, 'a>, phmap: &PhMap) -> Vec<XmlNode<'a, 'a>> {
    const ROW_TOLERANCE_EMU: i64 = 45720; // 0.05 inch

    struct Info<'a> {
        index: usize,
        node: XmlNode<'a, 'a>,
        top: i64,
        left: i64,
    }
    let mut infos: Vec<Info<'a>> = tree
        .children()
        .filter(|n| matches!(n.tag_name().name(), "sp" | "grpSp" | "pic" | "graphicFrame"))
        .enumerate()
        .map(|(index, node)| {
            let geom = xfrm_geom(node).or_else(|| inherited_geom(node, phmap));
            let (left, top) = geom.map_or((i64::MAX, i64::MAX), |g| (g[0], g[1]));
            Info {
                index,
                node,
                top,
                left,
            }
        })
        .collect();
    infos.sort_by_key(|s| (s.top, s.index));

    let mut out = Vec::with_capacity(infos.len());
    let mut row: Vec<Info<'a>> = Vec::new();
    let mut prev_top: Option<i64> = None;
    fn flush<'a>(row: &mut Vec<Info<'a>>, out: &mut Vec<XmlNode<'a, 'a>>) {
        row.sort_by_key(|s| (s.left, s.index));
        out.extend(row.drain(..).map(|s| s.node));
    }
    for info in infos {
        if prev_top.is_some_and(|p| info.top - p > ROW_TOLERANCE_EMU) {
            flush(&mut row, &mut out);
        }
        prev_top = Some(info.top);
        row.push(info);
    }
    flush(&mut row, &mut out);
    out
}

fn handle_shape(shape: XmlNode, ctx: &SlideCtx, out: &mut SlideOut) {
    if !is_hidden_shape(shape) {
        handle_shape_content(shape, ctx, out);
        return;
    }
    // docling#4733: PowerPoint does not present a shape hidden in the
    // Selection Pane. It still goes through the normal handlers, so nothing
    // is lost; whatever they add for it — for a group, for every shape inside
    // it — moves from the body to the invisible layer.
    let mark = out.mark();
    handle_shape_content(shape, ctx, out);
    out.move_to_layer(mark, ContentLayer::Invisible, &[None]);
}

/// Whether PowerPoint's Selection Pane hides the shape — docling's
/// `_is_hidden_shape`: `hidden` = `1`/`true` on the `p:cNvPr` that every
/// shape kind carries under its non-visual properties (`./*/p:cNvPr`).
fn is_hidden_shape(shape: XmlNode) -> bool {
    shape.children().filter(XmlNode::is_element).any(|nv| {
        nv.children().any(|c| {
            c.has_tag_name("cNvPr") && matches!(c.attribute("hidden"), Some("1") | Some("true"))
        })
    })
}

fn handle_shape_content(shape: XmlNode, ctx: &SlideCtx, out: &mut SlideOut) {
    match shape.tag_name().name() {
        "grpSp" => {
            // #1382: a slide's group of shapes is one drawing, a picture
            // before its texts (a group inside it is part of it).
            if let Some(drawings) = ctx.drawings {
                let on_slide = shape.parent().is_some_and(|p| p.has_tag_name("spTree"));
                let drawable = shape
                    .descendants()
                    .any(|n| n.has_tag_name("sp") || n.has_tag_name("cxnSp"));
                if on_slide && drawable {
                    if let Some(rendered) =
                        docx_drawingml::render_shapes(&[shape], &drawings.theme, ctx.smart_art)
                    {
                        let alt = shape_alt(shape);
                        push_drawing(rendered, alt, shape_prov(shape, ctx, 0), ctx, out);
                    }
                }
            }
            // Group children re-sort in visual order too (docling#3393); their
            // coordinates share the group's child space, so relative order is
            // well-defined. Groups carry no placeholder geometry — the phmap
            // lookup just never fires for them.
            for child in shapes_by_position(shape, ctx.phmap) {
                handle_shape(child, ctx, out);
            }
        }
        "graphicFrame" => {
            if let Some(tbl) = descendant(shape, "tbl") {
                if let Some(table) = parse_table(tbl) {
                    // docling keeps only the cells with text (`_handle_tables`)
                    // and skips a table with none at all.
                    let cells = tree_table_cells(tbl);
                    if !cells.is_empty() {
                        out.tree.add_with_prov(
                            Some(out.slide),
                            None,
                            TreeKind::Table {
                                footnotes: Vec::new(),
                                table: Box::new(Table {
                                    rows: table.rows.clone(),
                                    cells: Some(cells),
                                    ..Table::default()
                                }),
                                rich_cells: Vec::new(),
                                captions: Vec::new(),
                            },
                            shape_prov(shape, ctx, 0),
                        );
                    }
                }
            } else if let Some(chart_el) = descendant(shape, "chart") {
                let rid = chart_el
                    .attributes()
                    .find(|a| a.name() == "id")
                    .map(|a| a.value());
                // An Office 2016 chart whose part is missing still keeps
                // its place, without data (docling#5371); a classic chart
                // without its part is dropped, as python-pptx drops it.
                let unreadable;
                let chart = match rid.and_then(|r| ctx.charts.get(r)) {
                    Some(chart) => chart,
                    None if chart_el.tag_name().namespace()
                        == Some(super::pptx_chartex::CHARTEX_NS) =>
                    {
                        eprintln!("docling: Could not read an Office 2016 chart: no part");
                        unreadable = super::pptx_chartex::unreadable();
                        &unreadable
                    }
                    None => return,
                };
                // The picture an Office 2016 chart's `mc:Fallback` held is
                // its image (`_chartex_fallback_image`).
                let image = shape
                    .attribute(super::mc::CHARTEX_FALLBACK_ATTR)
                    .and_then(|rid| ctx.images.get(rid));
                // A native chart frame (docling PR #3794): one prediction
                // per plot type (the back-most plot's first) + the data grid,
                // chart title as the caption. docling adds the caption to the
                // slide first — with the chart's box and a charspan over the
                // title — then the picture.
                let PptxChart {
                    labels,
                    title,
                    table,
                } = chart;
                let kind = labels[0].to_string();
                // No data (an unreadable Office 2016 chart): no
                // `tabular_chart` in the JSON.
                let chart_table = table.clone();
                let caption = title.as_deref().filter(|t| !t.is_empty()).map(|t| {
                    out.tree.add_with_prov(
                        Some(out.slide),
                        None,
                        text_kind("caption", t),
                        shape_prov(shape, ctx, t.chars().count()),
                    )
                });
                out.tree.add_with_prov(
                    Some(out.slide),
                    None,
                    TreeKind::Picture {
                        captions: caption.into_iter().collect(),
                        image: image.cloned().map(Box::new),
                        classification: Some(kind.clone()),
                        extra_classes: labels[1..].iter().map(|l| l.to_string()).collect(),
                        description: None,
                        confidence: None,
                        chart: chart_table.clone().map(Box::new),
                        dpi: image.map(|img| pptx_dpi(&img.data)),
                    },
                    shape_prov(shape, ctx, 0),
                );
            } else if let Some(rid) =
                ole_preview_rid(shape).filter(|rid| ctx.valid_imgs.contains(rid))
            {
                // An embedded OLE object (a Visio drawing, a ChemDraw
                // structure): its preview, the picture PowerPoint shows.
                push_picture(shape, &rid, ctx, out);
            } else if let Some(points) = descendant(shape, "relIds")
                .and_then(|r| r.attributes().find(|a| a.name() == "dm"))
                .and_then(|dm| ctx.smart_art_text.get(dm.value()))
            {
                push_smart_art_text(points, shape, ctx, out);
            } else if let Some(drawings) = ctx.drawings {
                // #1382: a SmartArt graphic, drawn from the shapes Office
                // cached for it, in its frame.
                let data = descendant(shape, "relIds").and_then(|r| r.parent_element());
                let frame = xfrm_geom(shape).map(|[_, _, cx, cy]| (cx as f64, cy as f64));
                if let (Some(data), Some(frame)) = (data, frame) {
                    if let Some(rendered) =
                        docx_drawingml::render_frame(data, frame, &drawings.theme, ctx.smart_art)
                    {
                        let alt = shape_alt(shape);
                        push_drawing(rendered, alt, shape_prov(shape, ctx, 0), ctx, out);
                    }
                }
            }
        }
        "pic" => {
            // Emit only loadable embedded images (an `r:embed` into an image part).
            let embedded = descendant(shape, "blip").and_then(|b| {
                b.attributes()
                    .find(|a| a.name() == "embed")
                    .map(|a| a.value().to_string())
            });
            if let Some(rid) = embedded.filter(|rid| ctx.valid_imgs.contains(rid)) {
                push_picture(shape, &rid, ctx, out);
            }
        }
        "sp" => {
            // docling#4989 (#1018): a shape filled with a picture (Format
            // Shape > Fill > Picture — `p:spPr/a:blipFill/a:blip`) is a
            // picture, then whatever text the shape carries. A fill that only
            // links an external file (`r:link`, no `r:embed`) or points at a
            // missing part adds no picture, as upstream's `_picture_fill_rid`
            // / `_handle_pictures` skip it; the text stays either way.
            if let Some(rid) = picture_fill_rid(shape).filter(|rid| ctx.valid_imgs.contains(*rid)) {
                push_picture(shape, rid, ctx, out);
            }
            handle_text_shape(shape, ctx, out)
        }
        _ => {}
    }
}

/// The shapes connectors join on a slide, outside any group (#1382): each
/// `p:cxnSp` whose `a:stCxn` / `a:endCxn` name shapes of the slide joins
/// them, and a set of shapes joined that way, with its connectors, is one
/// drawing — kept in z-order, as they are drawn. A shape takes part when it
/// has a box of its own (a placeholder that inherits its box is text) and
/// is not hidden; a set needs two shapes.
fn joined_shapes<'a>(tree: XmlNode<'a, 'a>) -> Vec<Vec<XmlNode<'a, 'a>>> {
    let items: Vec<XmlNode<'a, 'a>> = tree
        .children()
        .filter(|n| {
            (n.has_tag_name("cxnSp") || (n.has_tag_name("sp") && xfrm_geom(*n).is_some()))
                && !is_hidden_shape(*n)
        })
        .collect();
    let id_of = |n: XmlNode<'a, 'a>| descendant(n, "cNvPr").and_then(|c| c.attribute("id"));
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..items.len()).collect();
    for (i, connector) in items.iter().enumerate() {
        if !connector.has_tag_name("cxnSp") {
            continue;
        }
        for site in ["stCxn", "endCxn"] {
            let Some(id) = descendant(*connector, site).and_then(|s| s.attribute("id")) else {
                continue;
            };
            let joined = items
                .iter()
                .position(|n| n.has_tag_name("sp") && id_of(*n) == Some(id));
            if let Some(j) = joined {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[b] = a;
            }
        }
    }
    let mut sets: Vec<(usize, Vec<XmlNode<'a, 'a>>)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let r = root(&mut parent, i);
        match sets.iter_mut().find(|(root, _)| *root == r) {
            Some((_, set)) => set.push(*item),
            None => sets.push((r, vec![*item])),
        }
    }
    sets.into_iter()
        .map(|(_, set)| set)
        .filter(|set| set.iter().filter(|n| n.has_tag_name("sp")).count() >= 2)
        .collect()
}

/// A drawing of shapes joined by connectors (#1382, [`joined_shapes`]):
/// its picture over the box they bound.
fn push_joined_drawing(set: &[XmlNode], ctx: &SlideCtx, out: &mut SlideOut) {
    let Some(drawings) = ctx.drawings else {
        return;
    };
    let Some(rendered) = docx_drawingml::render_shapes(set, &drawings.theme, ctx.smart_art) else {
        return;
    };
    let [l, t, r, b] = set
        .iter()
        .map(|s| shape_box(*s, ctx.slide_size, ctx.phmap))
        .map(|[l, t, r, b]| [l.min(r), t.min(b), l.max(r), t.max(b)])
        .reduce(|a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        })
        .unwrap_or([0.0, 0.0, ctx.slide_size.0 as f64, ctx.slide_size.1 as f64]);
    let prov = TreeProv {
        page_no: ctx.page_no,
        bbox: [l, t, r, b],
        bottom_left: false,
        charspan: [0, 0],
    };
    push_drawing(rendered, None, prov, ctx, out);
}

/// The author's alt text of a group or a graphic frame (#676): its
/// `p:cNvPr/@descr`.
fn shape_alt(shape: XmlNode) -> Option<String> {
    descendant(shape, "cNvPr").and_then(crate::backend::ooxml::alt_text_of)
}

/// A drawing's picture (#1382): its SVG, the author's alt text, and the
/// flowchart its connectors describe as a code item after it
/// (`extract_diagrams`).
fn push_drawing(
    rendered: Rendered,
    alt: Option<String>,
    prov: TreeProv,
    ctx: &SlideCtx,
    out: &mut SlideOut,
) {
    let diagram = ctx
        .drawings
        .and_then(|d| docx_drawingml::diagram(&rendered, d.diagrams));
    let image = rendered.image;
    out.tree.add_with_prov(
        Some(out.slide),
        None,
        TreeKind::Picture {
            captions: Vec::new(),
            image: Some(Box::new(image.clone())),
            extra_classes: Vec::new(),
            classification: None,
            description: alt.clone().map(PictureDescription::alt_text),
            confidence: None,
            chart: None,
            dpi: None,
        },
        prov.clone(),
    );
    if let Some((language, text)) = diagram {
        out.tree.add_with_prov(
            Some(out.slide),
            None,
            TreeKind::Code {
                text: text.clone(),
                orig: None,
                language: Some(language.clone()),
                formatting: None,
                hyperlink: None,
                captions: Vec::new(),
            },
            TreeProv {
                charspan: [0, text.chars().count()],
                ..prov
            },
        );
    }
}

/// The levels a SmartArt outline nests at most, far beyond a real graphic's:
/// a deeper point stays at the last one, so a crafted chain of points cannot
/// build a tree too deep to serialize.
const MAX_SMART_ART_LEVEL: usize = 64;

/// The text of a SmartArt graphic from its data part (#1411), a
/// `dgm:dataModel`: `(level, text)` of each point (`dgm:pt`) that carries
/// content — a `node` (the default type) or an `asst`, an org chart's
/// assistant — in document order. The other types repeat or decorate those:
/// the `doc` root, the presentation points of the layout (`pres`) and the
/// `parTrans` / `sibTrans` arrows between points. A point without text, a
/// placeholder nobody filled in, is skipped.
///
/// The level comes from the `parOf` connections (`dgm:cxn`, the default
/// type): a point is one level under its parent while only points below that
/// parent were listed since. One listed later, as Office appends a point
/// added afterwards, keeps its place at level 0. The level never rises by
/// more than one from an item to the next.
pub(super) fn smart_art_outline(data: &str) -> Vec<(usize, String)> {
    let data = super::mc::resolve_alternate_content(data);
    let Ok(dom) = Document::parse(&data) else {
        return Vec::new();
    };
    let parents: HashMap<&str, &str> = dom
        .descendants()
        .filter(|n| n.has_tag_name("cxn") && matches!(n.attribute("type"), None | Some("parOf")))
        .filter_map(|n| Some((n.attribute("destId")?, n.attribute("srcId")?)))
        .collect();
    let points = descendant(dom.root_element(), "ptLst")
        .into_iter()
        .flat_map(|list| list.children())
        .filter(|n| n.has_tag_name("pt"))
        .filter(|n| matches!(n.attribute("type"), None | Some("node" | "asst")));
    let mut outline = Vec::new();
    // The points the next one may be under, outermost first, each with the
    // level of what is under it.
    let mut open: Vec<(&str, usize)> = Vec::new();
    for point in points {
        let id = point.attribute("modelId").unwrap_or("");
        let parent = parents.get(id).copied();
        while open.last().is_some_and(|&(id, _)| Some(id) != parent) {
            open.pop();
        }
        let level = open.last().map_or(0, |&(_, level)| level);
        let text = point
            .children()
            .filter(|n| n.has_tag_name("t"))
            .flat_map(|t| t.children())
            .filter(|n| n.has_tag_name("p"))
            .map(|p| paragraph_text(p).trim().to_string())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            // What is under it takes its place.
            open.push((id, level));
        } else {
            open.push((id, (level + 1).min(MAX_SMART_ART_LEVEL)));
            outline.push((level, text));
        }
    }
    outline
}

/// A SmartArt graphic's text ([`smart_art_outline`]) as one bulleted list,
/// nested by level like a text shape's, every item with the graphic's box.
fn push_smart_art_text(
    points: &[(usize, String)],
    shape: XmlNode,
    ctx: &SlideCtx,
    out: &mut SlideOut,
) {
    // The open `list` groups, outermost first, each with its last item.
    let mut lists: Vec<(usize, Option<usize>)> = Vec::new();
    for (level, text) in points {
        lists.truncate(level + 1);
        if lists.len() <= *level {
            let parent = lists.last().and_then(|(_, item)| *item);
            let group = out
                .tree
                .add(parent.or(Some(out.slide)), None, list_group_kind());
            lists.push((group, None));
        }
        let (group, last_item) = lists.last_mut().expect("a list is open");
        *last_item = Some(out.tree.add_with_prov(
            Some(*group),
            None,
            TreeKind::Text {
                label: "list_item".into(),
                text: text.clone(),
                orig: None,
                formatting: None,
                hyperlink: None,
                level: None,
                list: Some(ListMeta {
                    enumerated: false,
                    marker: String::new(),
                }),
            },
            shape_prov(shape, ctx, text.chars().count()),
        ));
    }
}

/// The relationship id of an OLE object frame's preview picture: the
/// `p:pic` PowerPoint 2010 and later write inside its `p:oleObj` (`mc.rs`
/// keeps that branch of the frame's `mc:AlternateContent`).
fn ole_preview_rid(frame: XmlNode) -> Option<String> {
    let pic = descendant(frame, "oleObj")?
        .children()
        .find(|c| c.is_element() && c.tag_name().name() == "pic")?;
    descendant(pic, "blip")?
        .attributes()
        .find(|a| a.name() == "embed")
        .map(|a| a.value().to_string())
}

/// The relationship id of a `p:sp`'s embedded picture fill:
/// `p:spPr/a:blipFill/a:blip/@r:embed`, `None` for any other fill or a
/// fill without an embedded image — docling's `_picture_fill_rid`.
fn picture_fill_rid<'a>(sp: XmlNode<'a, '_>) -> Option<&'a str> {
    sp.children()
        .find(|n| n.has_tag_name("spPr"))?
        .children()
        .find(|n| n.has_tag_name("blipFill"))?
        .children()
        .find(|n| n.has_tag_name("blip"))?
        .attributes()
        .find(|a| a.name() == "embed")
        .map(|a| a.value())
        .filter(|v| !v.is_empty())
}

/// Emit the picture whose image part `rid` names for `shape` (a `p:pic`, or a
/// picture-filled `p:sp`) — docling's `_handle_pictures`.
fn push_picture(shape: XmlNode, rid: &str, ctx: &SlideCtx, out: &mut SlideOut) {
    let image = ctx.images.get(rid);
    // The author's alt text (#676): the shape's `p:cNvPr/@descr`.
    let alt = descendant(shape, "cNvPr")
        .and_then(crate::backend::ooxml::alt_text_of)
        .map(PictureDescription::alt_text);
    // docling#4752: a video or audio object — a picture shape that plays a
    // file — is a track, its picture (the poster frame, the speaker icon)
    // the cover. Its image must decode, as any picture's.
    if let (Some(img), Some((kind, media))) = (image, media_of(shape, ctx)) {
        let (audio, video) = match kind {
            MediaKind::Audio => (Some(media), None),
            MediaKind::Video => (None, Some(media)),
        };
        out.tree.add_with_prov(
            Some(out.slide),
            None,
            TreeKind::Track {
                captions: Vec::new(),
                image: Some(Box::new(img.clone())),
                dpi: Some(pptx_dpi(&img.data)),
                audio,
                video,
            },
            shape_prov(shape, ctx, 0),
        );
        return;
    }
    // docling: PIL decodes it → a picture with the image (at the
    // file's dpi); a metafile PIL cannot → a payload-less picture;
    // anything else undecodable → no picture at all.
    if image.is_some() || ctx.metafiles.contains(rid) {
        out.tree.add_with_prov(
            Some(out.slide),
            None,
            TreeKind::Picture {
                captions: Vec::new(),
                image: image.cloned().map(Box::new),
                extra_classes: Vec::new(),
                classification: None,
                description: alt.clone(),
                confidence: None,
                chart: None,
                dpi: image.map(|img| pptx_dpi(&img.data)),
            },
            shape_prov(shape, ctx, 0),
        );
    }
}

/// docling#4752's `_media_of`: the video or audio file a picture shape
/// plays — PowerPoint draws a video or audio object as a picture (its
/// poster frame, a speaker icon) with `a:videoFile` / `a:quickTimeFile` /
/// `a:audioFile` / `a:wavAudioFile` in its `p:nvPr` (`a:audioCd` names CD
/// tracks, not a file). The file is the first relationship, the `p14:media`
/// extension's then the media element's, `r:embed` before `r:link`, that
/// resolves; `None` for a container a track cannot reference
/// ([`media_ref`]).
fn media_of(shape: XmlNode, ctx: &SlideCtx) -> Option<(MediaKind, docling_core::MediaRef)> {
    const DRAWINGML: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
    const P14: &str = "http://schemas.microsoft.com/office/powerpoint/2010/main";
    const RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let nv_pr = shape
        .children()
        .find(|n| n.has_tag_name("nvPicPr"))?
        .children()
        .find(|n| n.has_tag_name("nvPr"))?;
    let (file, kind) = nv_pr.children().find_map(|n| {
        if n.tag_name().namespace() != Some(DRAWINGML) {
            return None;
        }
        let kind = match n.tag_name().name() {
            "videoFile" | "quickTimeFile" => MediaKind::Video,
            "audioFile" | "wavAudioFile" => MediaKind::Audio,
            _ => return None,
        };
        Some((n, kind))
    })?;
    let p14 = shape
        .descendants()
        .filter(|n| n.tag_name().namespace() == Some(P14) && n.tag_name().name() == "media");
    let location = p14
        .chain(std::iter::once(file))
        .flat_map(|el| {
            ["embed", "link"]
                .into_iter()
                .filter_map(move |a| el.attribute((RELS, a)))
        })
        .find_map(|rid| ctx.locations.get(rid))?;
    Some((kind, media_ref(kind, location)?))
}

/// docling's `_generate_prov`: the shape's box in EMU — `shape.left/top/
/// width/height` (its own `<a:xfrm>`, else the placeholder geometry it
/// inherits), the whole slide when none resolves — as
/// `BoundingBox.from_tuple((l, t, l + w, t + h), origin=TOPLEFT)`. python-pptx
/// reports left/top from the slide's top-left corner with y growing downward,
/// which is what docling#4294 (2.130) tags it as; the box used to be tagged
/// `BOTTOMLEFT`, which read the tuple as `(l, b, r, t)` and swapped the
/// vertical edges. `charspan` covers `char_len` characters.
fn shape_prov(shape: XmlNode, ctx: &SlideCtx, char_len: usize) -> TreeProv {
    let [mut l, mut t, mut r, mut b] = shape_box(shape, ctx.slide_size, ctx.phmap);
    // `from_tuple`'s normalization: `l <= r`, and for a top-left box `t <= b`.
    if r < l {
        std::mem::swap(&mut l, &mut r);
    }
    if b < t {
        std::mem::swap(&mut t, &mut b);
    }
    TreeProv {
        page_no: ctx.page_no,
        bbox: [l, t, r, b],
        bottom_left: false,
        charspan: [0, char_len],
    }
}

/// python-pptx's `Image.dpi`: PIL's horizontal dpi rounded (half to even,
/// Python's `round`), 72 when the file records none or the value falls
/// outside 1–2048.
fn pptx_dpi(data: &[u8]) -> u32 {
    match image_dpi(data).map(f64::round_ties_even) {
        Some(d) if (1.0..=2048.0).contains(&d) => d as u32,
        _ => 72,
    }
}

/// docling's `MAX_ROWSPAN` / `MAX_COLSPAN` (docling#5603): the largest
/// spans a PPTX table cell keeps.
const MAX_ROW_SPAN: usize = 65_534;
const MAX_COL_SPAN: usize = 1_000;

/// docling's `_declared_span`: a `rowSpan` / `gridSpan` value clamped to
/// `[1, limit]`; missing, signed, zero or non-integer → 1.
fn declared_span(value: Option<&str>, limit: usize) -> usize {
    let Some(digits) = value.map(str::trim) else {
        return 1;
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 1;
    }
    let limit = limit.max(1);
    // Too many digits to parse means far above any limit.
    digits.parse::<usize>().map_or(limit, |v| v.clamp(1, limit))
}

/// The `TableCell`s docling's `_handle_tables` records for a table: one per
/// `<a:tc>` (merge continuations included — python-pptx's `row.cells`) whose
/// stripped text is non-empty, spanning its `rowSpan` × `gridSpan`, every
/// first-row cell a column header.
fn tree_table_cells(tbl: XmlNode) -> Vec<TableCell> {
    let mut cells = Vec::new();
    let rows: Vec<XmlNode> = tbl.children().filter(|n| n.has_tag_name("tr")).collect();
    let num_rows = rows.len();
    let num_cols = rows
        .iter()
        .map(|r| r.children().filter(|n| n.has_tag_name("tc")).count())
        .max()
        .unwrap_or(0);
    for (ri, row) in rows.iter().enumerate() {
        for (ci, tc) in row.children().filter(|n| n.has_tag_name("tc")).enumerate() {
            let text = cell_text(tc);
            if text.is_empty() {
                continue;
            }
            // docling#5603: a span is clamped to what fits from the cell's
            // place — `rowSpan` to `min(65534, rows − r)`, `gridSpan` to
            // `min(1000, cols − c)` — and a malformed one is 1; a raw
            // `gridSpan="1000000000"` went into the JSON as is.
            let span = |name: &str| -> usize {
                let limit = if name == "rowSpan" {
                    MAX_ROW_SPAN.min(num_rows - ri)
                } else {
                    MAX_COL_SPAN.min(num_cols - ci)
                };
                declared_span(tc.attribute(name), limit)
            };
            cells.push(TableCell {
                text,
                bbox: None,
                start_row: ri,
                start_col: ci,
                row_span: span("rowSpan"),
                col_span: span("gridSpan"),
                column_header: ri == 0,
                row_header: false,
                row_section: false,
            });
        }
    }
    cells
}

/// Slide size (EMU) from `<p:sldSz cx cy>`, defaulting to the 4:3 standard.
fn slide_size(presentation: &str) -> (i64, i64) {
    Document::parse(presentation)
        .ok()
        .and_then(|d| {
            let sz = d.descendants().find(|n| n.has_tag_name("sldSz"))?;
            Some((
                sz.attribute("cx")?.parse().ok()?,
                sz.attribute("cy")?.parse().ok()?,
            ))
        })
        .unwrap_or((9144000, 6858000))
}

/// A shape's box `[left, top, right, bottom]` on the slide, in EMU: its own
/// or inherited geometry ([`xfrm_geom`], [`inherited_geom`]) mapped out of
/// every enclosing group ([`group_to_slide`]), the whole slide when it has
/// none.
fn shape_box(shape: XmlNode, (w, h): (i64, i64), phmap: &PhMap) -> [f64; 4] {
    match xfrm_geom(shape).or_else(|| inherited_geom(shape, phmap)) {
        Some([x, y, cx, cy]) => {
            let [x, y, cx, cy] = [x, y, cx, cy].map(|v| v as f64);
            group_to_slide(shape, [x, y, x + cx, y + cy])
        }
        None => [0.0, 0.0, w as f64, h as f64],
    }
}

/// Map a grouped shape's box from its group's child coordinates to the
/// slide — docling's `_to_slide_coordinates` (docling#4859, 2.140, #766). A
/// shape inside a `p:grpSp` is positioned in the group's child space
/// (`a:chOff`/`a:chExt`), which matches the slide only until the group is
/// moved, resized or flipped; each enclosing group maps that space onto its
/// own box (`a:off`/`a:ext`), innermost first: `off + (v − chOff) · ext /
/// chExt` (scale 1 for a zero `chExt`), `flipH`/`flipV` mirroring within
/// `off..off + ext`. Group rotation is not applied, and a group whose
/// transform is incomplete or unparsable is skipped.
fn group_to_slide(shape: XmlNode, [mut l, mut t, mut r, mut b]: [f64; 4]) -> [f64; 4] {
    let mut parent = shape.parent_element();
    while let Some(group) = parent.filter(|p| p.has_tag_name("grpSp")) {
        parent = group.parent_element();
        let Some(xfrm) = group
            .children()
            .find(|n| n.has_tag_name("grpSpPr"))
            .and_then(|pr| pr.children().find(|n| n.has_tag_name("xfrm")))
        else {
            continue;
        };
        let pair = |tag: &str, a: &str, b: &str| -> Option<(f64, f64)> {
            let n = xfrm.children().find(|n| n.has_tag_name(tag))?;
            let v = |k: &str| n.attribute(k)?.parse::<i64>().ok().map(|v| v as f64);
            Some((v(a)?, v(b)?))
        };
        let (Some((off_x, off_y)), Some((ext_x, ext_y)), Some((ch_x, ch_y)), Some((ch_cx, ch_cy))) = (
            pair("off", "x", "y"),
            pair("ext", "cx", "cy"),
            pair("chOff", "x", "y"),
            pair("chExt", "cx", "cy"),
        ) else {
            continue;
        };
        let scale_x = if ch_cx != 0.0 { ext_x / ch_cx } else { 1.0 };
        let scale_y = if ch_cy != 0.0 { ext_y / ch_cy } else { 1.0 };
        l = off_x + (l - ch_x) * scale_x;
        r = off_x + (r - ch_x) * scale_x;
        t = off_y + (t - ch_y) * scale_y;
        b = off_y + (b - ch_y) * scale_y;
        let flag = |k: &str| matches!(xfrm.attribute(k), Some("1") | Some("true"));
        if flag("flipH") {
            (l, r) = (2.0 * off_x + ext_x - r, 2.0 * off_x + ext_x - l);
        }
        if flag("flipV") {
            (t, b) = (2.0 * off_y + ext_y - b, 2.0 * off_y + ext_y - t);
        }
    }
    [l, t, r, b]
}

/// A shape/placeholder's own transform `[x, y, cx, cy]` in EMU, from its
/// `<a:xfrm>` (`<p:xfrm>` for a graphic frame — `descendant` matches either).
fn xfrm_geom(node: XmlNode) -> Option<[i64; 4]> {
    let x = descendant(node, "xfrm")?;
    let off = x.children().find(|n| n.has_tag_name("off"))?;
    let ext = x.children().find(|n| n.has_tag_name("ext"))?;
    Some([
        off.attribute("x")?.parse().ok()?,
        off.attribute("y")?.parse().ok()?,
        ext.attribute("cx")?.parse().ok()?,
        ext.attribute("cy")?.parse().ok()?,
    ])
}

/// The geometry a placeholder shape inherits from its layout/master: match its
/// `<p:ph>` by `idx` first, then by `type` (python-pptx's inheritance keys).
fn inherited_geom(shape: XmlNode, phmap: &PhMap) -> Option<[i64; 4]> {
    let ph = descendant(shape, "ph")?;
    if let Some(idx) = ph.attribute("idx") {
        if let Some(g) = phmap.by_idx.get(idx) {
            return Some(*g);
        }
    }
    if let Some(t) = ph.attribute("type") {
        if let Some(g) = phmap.by_type.get(t) {
            return Some(*g);
        }
    }
    None
}

/// Placeholder geometries a slide can inherit, keyed by `<p:ph>` `idx` and
/// `type`. The layout is consulted before the master (layout wins).
///
/// Also the tail of docling's list-marker cascade (#627): the markers each
/// layout placeholder's list style declares, and the master's text styles.
#[derive(Default)]
struct PhMap {
    by_idx: HashMap<String, [i64; 4]>,
    by_type: HashMap<String, [i64; 4]>,
    /// The layout's placeholders in shape-tree order, by `idx` (python-pptx's
    /// default 0 when absent), each with the markers of its
    /// `a:lstStyle/a:lvl{N}pPr` — empty levels when it has no text body.
    layout_lists: Vec<(u32, LevelMarkers)>,
    /// The master's `p:txStyles`: `titleStyle`, `bodyStyle`, `otherStyle`.
    master_styles: [LevelMarkers; 3],
    /// The master and layout parts, by name, that may hold text the slide
    /// shows (#1627, [`slide_backdrop_text`]) — master first, read here
    /// with the rest so a slide reads each part once.
    backdrop: Vec<(String, String)>,
}

/// The marker [`declared_marker`] reads from each of the nine `a:lvl{N}pPr`
/// of a list style, indexed by paragraph level.
type LevelMarkers = [Option<Option<ListKind>>; 9];

/// What a list paragraph's effective marker declares: a bullet (`buChar`,
/// `buBlip`, or no marker on an indented paragraph) or an `a:buAutoNum`
/// with its counting scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListKind {
    Bulleted,
    Numbered(Option<AutoScheme>),
}

impl ListKind {
    fn numbered(self) -> bool {
        matches!(self, ListKind::Numbered(_))
    }
}

/// An `a:buAutoNum/@type` that counts with Latin letters or Roman numerals
/// (docling#5122, #1018 — docling's `_AUTO_NUMBER_SCHEME`): the counter as
/// the OOXML `numFmt` [`format_enum_counter`] renders, and the text around
/// it. Every other scheme (`arabicPeriod`, `arabicParenR`,
/// `circleNumDbPlain`, the East Asian ones, …) keeps the decimal `N.`, as
/// numbered DOCX lists do upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AutoScheme {
    num_fmt: &'static str,
    prefix: &'static str,
    suffix: &'static str,
}

impl AutoScheme {
    pub(super) fn parse(ty: &str) -> Option<Self> {
        let (num_fmt, rest) = [
            ("alphaLc", "lowerLetter"),
            ("alphaUc", "upperLetter"),
            ("romanLc", "lowerRoman"),
            ("romanUc", "upperRoman"),
        ]
        .into_iter()
        .find_map(|(head, fmt)| ty.strip_prefix(head).map(|rest| (fmt, rest)))?;
        let (prefix, suffix) = match rest {
            "ParenBoth" => ("(", ")"),
            "ParenR" => ("", ")"),
            "Period" => ("", "."),
            _ => return None,
        };
        Some(Self {
            num_fmt,
            prefix,
            suffix,
        })
    }
}

/// The marker PowerPoint shows for the `n`th auto-numbered paragraph —
/// docling's `_auto_number_marker`.
pub(super) fn auto_number_marker(n: u64, scheme: Option<AutoScheme>) -> String {
    match scheme {
        Some(s) => format!(
            "{}{}{}",
            s.prefix,
            format_enum_counter(n as i64, Some(s.num_fmt)),
            s.suffix
        ),
        None => format!("{n}."),
    }
}

/// Which `p:txStyles` bucket a placeholder takes its master marker from —
/// docling's `_get_master_text_style_node`: BODY/OBJECT (`body`, `obj`, or no
/// `type`, which python-pptx reads as OBJECT) → `bodyStyle`, TITLE →
/// `titleStyle`, everything else — `ctrTitle` and `subTitle` included —
/// `otherStyle`. Deliberately not [`placeholder_kind`], which lumps a centred
/// title in with the titles and every other type in with the body.
fn master_style_slot(ph: XmlNode) -> usize {
    match ph.attribute("type") {
        Some("title") => 0,
        None | Some("body") | Some("obj") => 1,
        Some(_) => 2,
    }
}

/// A `<p:ph>`'s `idx` the way python-pptx reads it: 0 when absent.
fn ph_idx(ph: XmlNode) -> u32 {
    ph.attribute("idx")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// The markers of a list-style-like element's `a:lvl{N}pPr` children
/// (`descend`: anywhere below it, as docling's `.//a:lvl{N}pPr` searches a
/// master text style; otherwise direct children, as in an `a:lstStyle`).
fn level_markers(style: Option<XmlNode>, descend: bool) -> LevelMarkers {
    let mut out = LevelMarkers::default();
    let Some(style) = style else {
        return out;
    };
    for (lvl, slot) in out.iter_mut().enumerate() {
        let tag = format!("lvl{}pPr", lvl + 1);
        let found = if descend {
            style.descendants().find(|n| n.has_tag_name(tag.as_str()))
        } else {
            style.children().find(|n| n.has_tag_name(tag.as_str()))
        };
        *slot = found.and_then(declared_marker);
    }
    out
}

/// Build the [`PhMap`] for a slide: its layout part (via the slide's `.rels`)
/// then that layout's master (via the layout's `.rels`). Placeholders already
/// seen (layout) are not overwritten by the master.
fn slide_placeholders(pkg: &mut Package, slide_part: &str) -> PhMap {
    let mut map = PhMap::default();
    let slide_dir = slide_part.rsplit_once('/').map_or("", |(d, _)| d);
    let Some(layout_part) = rel_target(pkg, slide_part, slide_dir, "/slideLayout") else {
        return map;
    };
    let mut layout_backdrop = None;
    let mut layout_hides_master = false;
    if let Some(xml) = pkg.read(&layout_part) {
        collect_placeholders(&xml, &mut map);
        map.layout_lists = layout_list_styles(&xml);
        // `showMasterSp` sits on the root element, ahead of the shape tree.
        let head = xml
            .find("<p:cSld")
            .and_then(|end| xml.get(..end))
            .unwrap_or(&xml);
        layout_hides_master =
            head.contains("showMasterSp=\"0\"") || head.contains("showMasterSp=\"false\"");
        if may_hold_backdrop_text(&xml) {
            layout_backdrop = Some((layout_part.clone(), xml));
        }
    }
    let layout_dir = layout_part.rsplit_once('/').map_or("", |(d, _)| d);
    if let Some(master_part) = rel_target(pkg, &layout_part, layout_dir, "/slideMaster") {
        if let Some(xml) = pkg.read(&master_part) {
            collect_placeholders(&xml, &mut map);
            map.master_styles = master_text_styles(&xml);
            if !layout_hides_master && may_hold_backdrop_text(&xml) {
                map.backdrop.push((master_part, xml));
            }
        }
    }
    map.backdrop.extend(layout_backdrop);
    map
}

/// Every placeholder of a layout with its list-style markers, in the order
/// python-pptx's `layout.placeholders` yields them: the shape tree's direct
/// children carrying a `<p:ph>` (a placeholder inside a group is not one).
/// docling reads the first `p:txBody` below the shape, then its `a:lstStyle`.
fn layout_list_styles(xml: &str) -> Vec<(u32, LevelMarkers)> {
    let Ok(doc) = Document::parse(xml) else {
        return Vec::new();
    };
    let Some(tree) = descendant(doc.root_element(), "spTree") else {
        return Vec::new();
    };
    tree.children()
        .filter(|n| n.is_element())
        .filter_map(|shape| {
            let ph = shape
                .children()
                .find(|n| n.is_element())
                .and_then(|nv| nv.children().find(|n| n.has_tag_name("nvPr")))
                .and_then(|pr| pr.children().find(|n| n.has_tag_name("ph")))?;
            let list_style = descendant(shape, "txBody")
                .and_then(|b| b.children().find(|n| n.has_tag_name("lstStyle")));
            Some((ph_idx(ph), level_markers(list_style, false)))
        })
        .collect()
}

/// A master's `p:txStyles` markers, `[titleStyle, bodyStyle, otherStyle]`.
fn master_text_styles(xml: &str) -> [LevelMarkers; 3] {
    let Ok(doc) = Document::parse(xml) else {
        return Default::default();
    };
    let styles = descendant(doc.root_element(), "txStyles");
    ["titleStyle", "bodyStyle", "otherStyle"].map(|name| {
        let style = styles.and_then(|s| s.children().find(|n| n.has_tag_name(name)));
        level_markers(style, true)
    })
}

/// Resolve the first relationship of `part` whose type ends with `suffix` to a
/// package path (against `base_dir`).
fn rel_target(pkg: &mut Package, part: &str, base_dir: &str, suffix: &str) -> Option<String> {
    pkg.rels_for(part)
        .iter()
        .find(|r| r.rel_type.ends_with(suffix))
        .map(|r| resolve(base_dir, &r.target))
}

/// Record every placeholder's own `<a:xfrm>` geometry from a layout/master part,
/// keyed by its `<p:ph>` `idx` and `type`. `or_insert` keeps the earlier source
/// (layout before master).
fn collect_placeholders(xml: &str, map: &mut PhMap) {
    let Ok(doc) = Document::parse(xml) else {
        return;
    };
    let Some(tree) = descendant(doc.root_element(), "spTree") else {
        return;
    };
    for sp in tree.children().filter(|n| n.has_tag_name("sp")) {
        let Some(ph) = descendant(sp, "ph") else {
            continue;
        };
        let Some(geom) = xfrm_geom(sp) else {
            continue;
        };
        if let Some(idx) = ph.attribute("idx") {
            map.by_idx.entry(idx.to_string()).or_insert(geom);
        }
        if let Some(t) = ph.attribute("type") {
            map.by_type.entry(t.to_string()).or_insert(geom);
        }
    }
}

/// Whether a shape is a title placeholder (`title` or `ctrTitle`), whose
/// non-list text docling labels `title`. A subtitle stays a paragraph on
/// purpose: docling settled it in docling#3785 and, after briefly moving it to
/// SECTION_HEADER behind an option, reverted to that in docling#4190.
fn is_title_placeholder(ph: Option<XmlNode>) -> bool {
    matches!(
        ph.and_then(|ph| ph.attribute("type")),
        Some("title") | Some("ctrTitle")
    )
}

/// A paragraph's text, run by run (docling#4443, #1550): `(text, the
/// formatting the run sets itself, its link)`, adjacent runs with the same
/// formatting and link merged — PowerPoint splits a word across runs for
/// its spell check. A line break is a plain space. `None` when the
/// paragraph holds an equation, which keeps its own reading, or when no run
/// sets a style or a link: such a paragraph is one item, as before —
/// docling then writes a `formatting` of all `false` on every text, which
/// the corpus mirrored from docling predates and which says nothing.
fn styled_runs(para: XmlNode, ctx: &SlideCtx) -> Option<Vec<StyledRun>> {
    let mut runs: Vec<StyledRun> = Vec::new();
    for child in para.children().filter(XmlNode::is_element) {
        let run = match child.tag_name().name() {
            "r" | "fld" => {
                let text = run_text(child).to_string();
                let props = child.children().find(|n| n.has_tag_name("rPr"));
                let on = |name: &str| {
                    props
                        .and_then(|p| p.attribute(name))
                        .is_some_and(|v| matches!(v, "1" | "true"))
                };
                let formatting = Formatting {
                    bold: on("b"),
                    italic: on("i"),
                    // python-pptx's `font.underline`: any line but `none`.
                    underline: props
                        .and_then(|p| p.attribute("u"))
                        .is_some_and(|u| u != "none"),
                    ..Formatting::default()
                };
                let link = props
                    .and_then(|p| p.children().find(|c| c.has_tag_name("hlinkClick")))
                    .and_then(|click| click_target(click, ctx));
                (text, formatting, link)
            }
            "br" => (" ".to_string(), Formatting::default(), None),
            "m" => return None,
            _ => continue,
        };
        match runs.last_mut() {
            Some(last) if last.1 == run.1 && last.2 == run.2 => last.0.push_str(&run.0),
            _ => runs.push(run),
        }
    }
    if runs
        .iter()
        .all(|(_, formatting, link)| *formatting == Formatting::default() && link.is_none())
    {
        return None;
    }
    // docling's `_block_runs`: the runs with text; when there are several,
    // the outer edges of the block trimmed.
    runs.retain(|(text, _, _)| !text.is_empty());
    if runs.len() > 1 {
        if let Some(first) = runs.first_mut() {
            first.0 = first.0.trim_start().to_string();
        }
        if let Some(last) = runs.last_mut() {
            last.0 = last.0.trim_end().to_string();
        }
        runs.retain(|(text, _, _)| !text.is_empty());
    }
    Some(runs)
}

/// A run of [`styled_runs`]: its text, formatting and link.
type StyledRun = (String, Formatting, Option<String>);

/// The link every run with text of a block shares — docling's
/// `_shared_hyperlink`, a title's only link.
fn shared_link(runs: &[StyledRun]) -> Option<&str> {
    let mut links = runs
        .iter()
        .filter(|(text, _, _)| !text.trim().is_empty())
        .map(|(_, _, link)| link.as_deref());
    let first = links.next()??;
    links.all(|l| l == Some(first)).then_some(first)
}

/// Add a block of [`styled_runs`] under `parent` (#1550): one `label` item
/// with the run's formatting and link, or, for several runs, an `inline`
/// group of one item each — docling's `_handle_text_elements`. A run
/// without a link of its own takes the shape's, `shape_link`.
fn add_styled_runs(
    out: &mut SlideOut,
    parent: usize,
    label: &str,
    runs: &[StyledRun],
    shape_link: Option<&str>,
    prov: impl Fn(usize) -> TreeProv,
) {
    let item = |(text, formatting, link): &StyledRun| TreeKind::Text {
        label: label.into(),
        text: text.clone(),
        orig: None,
        formatting: Some(*formatting),
        hyperlink: link.as_deref().or(shape_link).map(str::to_string),
        level: None,
        list: None,
    };
    let parent = if runs.len() > 1 {
        out.tree.add(
            Some(parent),
            None,
            TreeKind::Group {
                label: "inline".into(),
                name: "group".into(),
            },
        )
    } else {
        parent
    };
    for run in runs {
        out.tree
            .add_with_prov(Some(parent), None, item(run), prov(run.0.chars().count()));
    }
}

fn handle_text_shape(sp: XmlNode, ctx: &SlideCtx, out: &mut SlideOut) {
    let Some(tx_body) = descendant(sp, "txBody") else {
        return;
    };
    // docling skips a shape whose whole text is blank.
    let ph = descendant(sp, "ph");
    let is_title = is_title_placeholder(ph);
    let paragraphs: Vec<XmlNode> = tx_body.children().filter(|n| n.has_tag_name("p")).collect();
    if paragraphs
        .iter()
        .all(|p| paragraph_text(*p).trim().is_empty())
    {
        return;
    }

    // docling#4746: the footer, date and slide-number placeholders are slide
    // chrome, like a PDF's page header and footer — everything the shape
    // adds goes to the furniture layer (on a hidden slide it then moves to
    // the invisible layer with the rest of the slide).
    let chrome = matches!(
        ph.and_then(|ph| ph.attribute("type")),
        Some("dt") | Some("ftr") | Some("sldNum")
    );
    let mark = out.mark();
    // docling#4787: the shape's own link goes on every item it adds.
    let link = shape_hyperlink(sp, ctx);
    let link = link.as_deref();

    // The lists still open while the frame is walked, outermost first —
    // docling's `_OpenList` stack (docling#4397, 2.130): a paragraph at a
    // deeper `a:pPr/@lvl` opens a `list` group nested under the last item of
    // the enclosing list, a shallower one pops back to its level, and every
    // group numbers its enumerated items on its own counter. A non-list
    // paragraph closes them all.
    let mut open_lists: Vec<OpenList> = Vec::new();
    for para in paragraphs {
        let text = paragraph_text(para);
        // docling's `charspan` is over the paragraph's own text, `len()` in
        // code points.
        let prov = shape_prov(sp, ctx, text.chars().count());
        match list_marker(para, Some(tx_body), ph, ctx.phmap) {
            Some(kind) => {
                let numbered = kind.numbered();
                let level = paragraph_level(para);
                while open_lists.len() > 1 && open_lists.last().is_some_and(|l| l.level > level) {
                    open_lists.pop();
                }
                if open_lists.is_empty() {
                    let group = out.tree.add(Some(out.slide), None, list_group_kind());
                    open_lists.push(OpenList::new(group, level));
                } else if open_lists.last().is_some_and(|l| level > l.level) {
                    // Nested under the enclosing list's last item (falling
                    // back to its group when that item is still missing).
                    let parent = open_lists
                        .last()
                        .and_then(|l| l.last_item.or(Some(l.group)));
                    let group = out.tree.add(parent, None, list_group_kind());
                    open_lists.push(OpenList::new(group, level));
                }
                let current = open_lists.last_mut().expect("a list is open");
                let n = if numbered {
                    // A numbered group starts from its first enumerated
                    // paragraph's own `a:buAutoNum/@startAt` (PowerPoint's
                    // "Start at"), as docling's `_get_auto_number_start`.
                    if current.counter == 0 {
                        current.counter = auto_number_start(para) - 1;
                    }
                    current.counter += 1;
                    current.counter
                } else {
                    0
                };
                // docling passes numbered items the marker of their
                // effective `a:buAutoNum/@type` (`a.`, `IV.`, `(C)`, else
                // `N.`, docling#5122) and bulleted ones an empty one.
                let marker = match kind {
                    ListKind::Numbered(scheme) => Some(auto_number_marker(n, scheme)),
                    ListKind::Bulleted => None,
                };
                let list = Some(ListMeta {
                    enumerated: numbered,
                    marker: marker.clone().unwrap_or_default(),
                });
                // #1550: one styled run is the item's own text; several go
                // into an inline group under an empty item.
                let styled = styled_runs(para, ctx);
                let (text, formatting, item_link, inline) = match styled {
                    Some(mut runs) if runs.len() == 1 => {
                        let (text, formatting, run_link) = runs.remove(0);
                        let item_link = run_link.or(link.map(str::to_string));
                        (text, Some(formatting), item_link, None)
                    }
                    Some(runs) if !runs.is_empty() => {
                        (String::new(), None, link.map(str::to_string), Some(runs))
                    }
                    _ => (text.clone(), None, link.map(str::to_string), None),
                };
                let prov = shape_prov(sp, ctx, text.chars().count());
                let item = out.tree.add_with_prov(
                    Some(current.group),
                    None,
                    TreeKind::Text {
                        label: "list_item".into(),
                        text,
                        orig: None,
                        formatting,
                        hyperlink: item_link,
                        level: None,
                        list,
                    },
                    prov,
                );
                if let Some(runs) = inline {
                    add_styled_runs(out, item, "paragraph", &runs, link, |n| {
                        shape_prov(sp, ctx, n)
                    });
                }
                let current = open_lists.last_mut().expect("a list is open");
                current.last_item = Some(item);
            }
            None if !is_title && paragraph_math(para).is_some() => {
                open_lists.clear();
                for latex in paragraph_math(para).unwrap_or_default() {
                    let prov = shape_prov(sp, ctx, latex.chars().count());
                    out.tree.add_with_prov(
                        Some(out.slide),
                        None,
                        linked_text_kind("formula", &latex, link),
                        prov,
                    );
                }
            }
            None => {
                open_lists.clear();
                // docling labels a title placeholder's text `title` and any
                // other non-list text `paragraph` (a `text` in Markdown terms).
                let label = if is_title { "title" } else { "paragraph" };
                match styled_runs(para, ctx) {
                    // #1550: a title is one item; it keeps the link all its
                    // runs share, not their formatting (the theme's).
                    Some(runs) if is_title => {
                        let shared = shared_link(&runs).or(link);
                        out.tree.add_with_prov(
                            Some(out.slide),
                            None,
                            linked_text_kind(label, &text, shared),
                            prov,
                        );
                    }
                    Some(runs) => {
                        let slide = out.slide;
                        add_styled_runs(out, slide, label, &runs, link, |n| shape_prov(sp, ctx, n));
                    }
                    None => {
                        out.tree.add_with_prov(
                            Some(out.slide),
                            None,
                            linked_text_kind(label, &text, link),
                            prov,
                        );
                    }
                }
            }
        }
    }
    if chrome {
        out.move_to_layer(mark, ContentLayer::Furniture, &[None]);
    }
}

/// A `list` group still accepting items while a text frame is walked —
/// docling's `_OpenList`.
struct OpenList {
    /// The tree id of the group items at `level` are added to.
    group: usize,
    /// The paragraph level (`a:pPr/@lvl`) of the group's items.
    level: usize,
    /// Enumerated items added so far — the `N.` counter.
    counter: u64,
    /// The most recent item, which parents any list nested below it.
    last_item: Option<usize>,
}

impl OpenList {
    fn new(group: usize, level: usize) -> Self {
        Self {
            group,
            level,
            counter: 0,
            last_item: None,
        }
    }
}

fn list_group_kind() -> TreeKind {
    TreeKind::Group {
        label: "list".into(),
        name: "list".into(),
    }
}

/// The marker a properties element (`a:pPr` or `a:lvl{N}pPr`) declares, if it
/// declares one at all — docling's `_parse_bullet_from_paragraph_properties`.
/// `Some(None)` is an explicit `buNone`: "this is deliberately not a list".
/// Checked in docling's order — `buNone`, `buChar`, `buAutoNum`, `buBlip` —
/// so a malformed properties element carrying both a character and a
/// numbering bullet reads as the bullet, as upstream's does.
fn declared_marker(p_pr: XmlNode) -> Option<Option<ListKind>> {
    let child = |tag: &str| p_pr.children().find(|n| n.has_tag_name(tag));
    if child("buNone").is_some() {
        Some(None)
    } else if child("buChar").is_some() {
        Some(Some(ListKind::Bulleted))
    } else if let Some(auto) = child("buAutoNum") {
        // The scheme comes from the same properties element that decided
        // the paragraph is numbered — docling's effective `buAutoNum/@type`.
        let scheme = auto.attribute("type").and_then(AutoScheme::parse);
        Some(Some(ListKind::Numbered(scheme)))
    } else if child("buBlip").is_some() {
        Some(Some(ListKind::Bulleted))
    } else {
        None
    }
}

/// The number a numbered paragraph's list starts from: its own
/// `a:pPr/a:buAutoNum/@startAt`, 1 when absent or invalid. The schema
/// (`ST_TextBulletStartAtNum`) bounds it to 1..=32767, and docling#5122
/// (#1018) ignores anything outside: a start of 2000000000 would otherwise
/// build letter markers of ~77 million characters.
fn auto_number_start(para: XmlNode) -> u64 {
    para.children()
        .find(|n| n.has_tag_name("pPr"))
        .and_then(|pr| pr.children().find(|n| n.has_tag_name("buAutoNum")))
        .and_then(|bu| bu.attribute("startAt"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| (1..=MAX_AUTO_NUMBER_START).contains(v))
        .unwrap_or(1)
}

/// docling's `_MAX_AUTO_NUMBER_START`.
pub(super) const MAX_AUTO_NUMBER_START: u64 = 32767;

/// A paragraph's outline level (`a:pPr/@lvl`, 0 when absent), which selects the
/// `a:lvl{lvl+1}pPr` that supplies an inherited marker.
fn paragraph_level(para: XmlNode) -> usize {
    para.children()
        .find(|n| n.has_tag_name("pPr"))
        .and_then(|pr| pr.attribute("lvl"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Whether a paragraph is a list item: `Some(true)` numbered, `Some(false)`
/// bulleted, `None` not a list.
///
/// docling's `_get_effective_list_marker` order: the paragraph's own `a:pPr`
/// first, then — and this is what a styled deck relies on — the *owning shape's*
/// list style, `a:txBody/a:lstStyle/a:lvl{lvl+1}pPr` selected by the paragraph's
/// level (#406). A placeholder (`ph`, its `<p:ph>`) goes on to the layout
/// placeholder with the same `idx` — idx only, as `layout.placeholders.get`
/// matches — and, only when there is one, to the master's text style for its
/// type (#627). A layout `buNone` therefore beats the master's bullet
/// (docling#4581): the "Section Header" or "Title Slide" text of the default
/// template is plain text, not a list. The level only picks which level
/// properties supply the marker; nesting is the caller's.
fn list_marker(
    para: XmlNode,
    tx_body: Option<XmlNode>,
    ph: Option<XmlNode>,
    phmap: &PhMap,
) -> Option<ListKind> {
    let lvl = paragraph_level(para);
    if let Some(p_pr) = para.children().find(|n| n.has_tag_name("pPr")) {
        if let Some(kind) = declared_marker(p_pr) {
            return kind;
        }
    }
    if let Some(lvl_pr) = tx_body
        .and_then(|b| b.children().find(|n| n.has_tag_name("lstStyle")))
        .and_then(|st| {
            st.children()
                .find(|n| n.has_tag_name(format!("lvl{}pPr", lvl + 1).as_str()))
        })
    {
        if let Some(kind) = declared_marker(lvl_pr) {
            return kind;
        }
    }
    if let Some(ph) = ph {
        let idx = ph_idx(ph);
        if let Some((_, layout)) = phmap.layout_lists.iter().find(|(i, _)| *i == idx) {
            let inherited = layout.get(lvl).copied().flatten().or_else(|| {
                phmap.master_styles[master_style_slot(ph)]
                    .get(lvl)
                    .copied()
                    .flatten()
            });
            if let Some(kind) = inherited {
                return kind;
            }
        }
    }
    // No marker anywhere: an indented paragraph is a list item even without
    // one — docling's `paragraph.level > 0` fallback.
    (lvl > 0).then_some(ListKind::Bulleted)
}

/// [`list_marker`] as `Some(true)` numbered, `Some(false)` bulleted, `None`
/// not a list.
#[cfg(test)]
fn list_kind(
    para: XmlNode,
    tx_body: Option<XmlNode>,
    ph: Option<XmlNode>,
    phmap: &PhMap,
) -> Option<bool> {
    list_marker(para, tx_body, ph, phmap).map(ListKind::numbered)
}

/// The text of a run or field (`a:r` / `a:fld`). On a layout or master a
/// slide-number or date field holds a stand-in (`‹#›`, the day the deck was
/// made), not what a slide shows, and reads as nothing; a slide's own field
/// holds the slide's value.
fn run_text<'a>(run: XmlNode<'a, '_>) -> &'a str {
    let stand_in = run.has_tag_name("fld")
        && run
            .attribute("type")
            .is_some_and(|t| t == "slidenum" || t.starts_with("datetime"))
        && matches!(
            run.document().root_element().tag_name().name(),
            "sldLayout" | "sldMaster"
        );
    if stand_in {
        return "";
    }
    run.children()
        .find(|n| n.has_tag_name("t"))
        .and_then(|t| t.text())
        .unwrap_or("")
}

/// Concatenate a paragraph's run text; line breaks (`<a:br>`) become spaces
/// and each equation (`<a14:m>`, see [`paragraph_math`]) an inline `$…$`,
/// set off from the surrounding words by a space.
pub(super) fn paragraph_text(para: XmlNode) -> String {
    let mut out = String::new();
    // Just after an equation: the next text gets a separating space unless
    // it brings its own.
    let mut after_math = false;
    for child in para.children().filter(XmlNode::is_element) {
        match child.tag_name().name() {
            "r" | "fld" => {
                let t = run_text(child);
                if after_math && !t.is_empty() && !t.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                after_math &= t.is_empty();
                out.push_str(t);
            }
            "br" => {
                out.push(' ');
                after_math = false;
            }
            "m" => {
                for eq in math_latex(child) {
                    if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                    out.push('$');
                    out.push_str(&eq);
                    out.push('$');
                    after_math = true;
                }
            }
            _ => {}
        }
    }
    out
}

/// The LaTeX of each `<m:oMath>` inside an `<a14:m>` paragraph child — the
/// same OMML → LaTeX converter the DOCX backend uses (#575). python-pptx has
/// no notion of `a14:m`, so docling drops PowerPoint equations entirely;
/// emitting them is a deliberate divergence (the text is otherwise lost).
fn math_latex(m: XmlNode) -> Vec<String> {
    m.descendants()
        .filter(|n| n.has_tag_name("oMath"))
        .map(crate::backend::omml::to_latex)
        .filter(|eq| !eq.is_empty())
        .collect()
}

/// A paragraph made of equations alone (no run text): their LaTeX, which the
/// caller emits as standalone `$$…$$` formulas the way the DOCX backend
/// treats an OMML-only paragraph. `None` for any paragraph with words.
fn paragraph_math(para: XmlNode) -> Option<Vec<String>> {
    let mut eqs = Vec::new();
    for child in para.children().filter(XmlNode::is_element) {
        match child.tag_name().name() {
            "r" | "fld" => {
                if !run_text(child).trim().is_empty() {
                    return None;
                }
            }
            "m" => eqs.extend(math_latex(child)),
            _ => {}
        }
    }
    (!eqs.is_empty()).then_some(eqs)
}

fn parse_table(tbl: XmlNode) -> Option<Table> {
    let rows: Vec<XmlNode> = tbl.children().filter(|n| n.has_tag_name("tr")).collect();
    let num_cols = rows
        .iter()
        .map(|r| r.children().filter(|n| n.has_tag_name("tc")).count())
        .max()
        .unwrap_or(0);
    if rows.is_empty() || num_cols == 0 {
        return None;
    }
    // `<a:tblPr firstRow="1">` marks the first row as a header band (→ `<ched/>`).
    let first_row_header = descendant(tbl, "tblPr")
        .and_then(|p| p.attribute("firstRow"))
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);

    // Every grid position has its own `<a:tc>` (merge continuations included), so
    // the column index maps directly. A `hMerge` continuation is a horizontal
    // span (`<lcel/>`), a `vMerge` continuation a vertical span (`<ucel/>`); the
    // structure overlay carries those for DocLang. The `rows` text grid keeps
    // docling's Markdown/JSON behaviour: the origin cell's text is replicated
    // across its whole `rowSpan × gridSpan` region.
    let mut grid = vec![vec![String::new(); num_cols]; rows.len()];
    let mut col_continuation = vec![vec![false; num_cols]; rows.len()];
    let mut row_continuation = vec![vec![false; num_cols]; rows.len()];
    for (ri, row) in rows.iter().enumerate() {
        let cells: Vec<XmlNode> = row.children().filter(|n| n.has_tag_name("tc")).collect();
        for (ci, tc) in cells.iter().enumerate().take(num_cols) {
            let h = tc.attribute("hMerge").is_some();
            let v = tc.attribute("vMerge").is_some();
            col_continuation[ri][ci] = h;
            row_continuation[ri][ci] = v;
            // Continuation cells carry no text of their own (DocLang emits only
            // the token); the origin below fills their grid text for Markdown.
            if h || v {
                continue;
            }
            let text = cell_text(*tc);
            let span = |name: &str| -> usize {
                tc.attribute(name).and_then(|s| s.parse().ok()).unwrap_or(1)
            };
            let row_end = (ri + span("rowSpan")).min(rows.len());
            let col_end = (ci + span("gridSpan")).min(num_cols);
            for grow in grid.iter_mut().take(row_end).skip(ri) {
                for cell in grow.iter_mut().take(col_end).skip(ci) {
                    *cell = text.clone();
                }
            }
        }
    }
    let header_row = (0..rows.len())
        .map(|ri| first_row_header && ri == 0)
        .collect();
    Some(Table {
        exact_cell_boxes: None,
        cell_anchors: Vec::new(),
        footnotes: Vec::new(),
        footnotes_as_runs: false,
        rows: grid,
        location: None,
        structure: Some(TableStructure {
            header_row,
            col_continuation,
            row_continuation,
            row_header: Vec::new(),
            col_header: Vec::new(),
        }),
        cell_blocks: None,
        cells: None,
        caption: None,
        caption_parent: Default::default(),
        caption_location: None,
        document_index: false,
    })
}

/// A table cell's text: its paragraphs joined with newlines, then trimmed
/// (matching python-pptx `cell.text.strip()`; the serializer turns `\n` into a
/// space).
fn cell_text(tc: XmlNode) -> String {
    let Some(tx_body) = descendant(tc, "txBody") else {
        return String::new();
    };
    tx_body
        .children()
        .filter(|n| n.has_tag_name("p"))
        .map(|p| paragraph_text(p))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// First descendant element with the given local tag name.
fn descendant<'a, 'input>(node: XmlNode<'a, 'input>, name: &str) -> Option<XmlNode<'a, 'input>> {
    node.descendants().find(|n| n.has_tag_name(name))
}
#[cfg(test)]
mod list_marker_tests {
    use super::{layout_list_styles, list_kind, master_text_styles, PhMap};

    /// #406: a paragraph with no bullet properties of its own takes its marker
    /// from the owning shape's `a:lstStyle`, selected by the paragraph's level —
    /// docling's `_get_effective_list_marker` step 2. The level only picks the
    /// `a:lvl{N}pPr`; it does not nest the item.
    #[test]
    fn a_shape_list_style_supplies_the_inherited_marker() {
        let xml = r#"<p:sp xmlns:p="p" xmlns:a="a"><p:txBody>
            <a:lstStyle>
              <a:lvl1pPr><a:buChar char="■"/></a:lvl1pPr>
              <a:lvl2pPr><a:buChar char="–"/></a:lvl2pPr>
              <a:lvl3pPr><a:buAutoNum type="arabicPeriod"/></a:lvl3pPr>
              <a:lvl4pPr><a:buNone/></a:lvl4pPr>
            </a:lstStyle>
            <a:p><a:r><a:t>level 1 bullet</a:t></a:r></a:p>
            <a:p><a:pPr lvl="1"/><a:r><a:t>level 2 bullet</a:t></a:r></a:p>
            <a:p><a:pPr lvl="2"/><a:r><a:t>level 3 numbered</a:t></a:r></a:p>
            <a:p><a:pPr lvl="3"/><a:r><a:t>level 4: style says no bullet</a:t></a:r></a:p>
            <a:p><a:pPr lvl="5"/><a:r><a:t>level 6: no style at all</a:t></a:r></a:p>
            <a:p><a:pPr lvl="2"><a:buNone/></a:pPr><a:r><a:t>own buNone wins</a:t></a:r></a:p>
        </p:txBody></p:sp>"#;
        let dom = roxmltree::Document::parse(xml).unwrap();
        let body = dom
            .descendants()
            .find(|n| n.has_tag_name("txBody"))
            .unwrap();
        let kinds: Vec<Option<bool>> = body
            .children()
            .filter(|n| n.has_tag_name("p"))
            .map(|p| list_kind(p, Some(body), None, &PhMap::default()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                Some(false), // lvl1pPr buChar
                Some(false), // lvl2pPr buChar
                Some(true),  // lvl3pPr buAutoNum
                None,        // lvl4pPr buNone: deliberately not a list
                Some(false), // no marker anywhere, but indented: docling's level > 0 fallback
                None,        // the paragraph's own buNone beats the style's buAutoNum
            ]
        );
    }

    /// With no marker anywhere — no layout or master to inherit from either —
    /// a paragraph is plain text: there is no body-placeholder default.
    #[test]
    fn without_any_marker_a_placeholder_paragraph_is_text() {
        let dom = roxmltree::Document::parse(
            r#"<p:sp xmlns:p="p" xmlns:a="a"><p:nvSpPr><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:lstStyle/><a:p><a:r><a:t>x</a:t></a:r></a:p></p:txBody></p:sp>"#,
        )
        .unwrap();
        let ph = dom.descendants().find(|n| n.has_tag_name("ph"));
        let body = dom
            .descendants()
            .find(|n| n.has_tag_name("txBody"))
            .unwrap();
        let para = body.children().find(|n| n.has_tag_name("p")).unwrap();
        assert_eq!(list_kind(para, Some(body), ph, &PhMap::default()), None);
        assert_eq!(list_kind(para, Some(body), None, &PhMap::default()), None);
    }

    /// #627: a placeholder's paragraph goes on to the layout placeholder with
    /// its `idx`, then the master text style for its type — docling's
    /// `_get_effective_list_marker` steps 3 and 4. The master is only reached
    /// through a matching layout placeholder.
    #[test]
    fn layout_then_master_supply_a_placeholder_marker() {
        let layout = r#"<p:sldLayout xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
            <p:sp><p:nvSpPr><p:cNvPr id="2" name="t"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr><p:txBody/></p:sp>
            <p:sp><p:nvSpPr><p:cNvPr id="3" name="b"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
              <p:txBody><a:lstStyle><a:lvl2pPr><a:buNone/></a:lvl2pPr></a:lstStyle></p:txBody></p:sp>
            <p:sp><p:nvSpPr><p:cNvPr id="4" name="s"/><p:cNvSpPr/><p:nvPr><p:ph type="subTitle" idx="2"/></p:nvPr></p:nvSpPr><p:txBody/></p:sp>
        </p:spTree></p:cSld></p:sldLayout>"#;
        let master = r#"<p:sldMaster xmlns:p="p" xmlns:a="a"><p:txStyles>
            <p:titleStyle><a:lvl1pPr><a:buNone/></a:lvl1pPr></p:titleStyle>
            <p:bodyStyle><a:lvl1pPr><a:buChar char="•"/></a:lvl1pPr><a:lvl2pPr><a:buChar char="•"/></a:lvl2pPr><a:lvl3pPr><a:buAutoNum type="arabicPeriod"/></a:lvl3pPr></p:bodyStyle>
            <p:otherStyle><a:lvl1pPr><a:buAutoNum type="arabicPeriod"/></a:lvl1pPr></p:otherStyle>
        </p:txStyles></p:sldMaster>"#;
        let map = PhMap {
            layout_lists: layout_list_styles(layout),
            master_styles: master_text_styles(master),
            ..PhMap::default()
        };
        let kind = |ph: &str, lvl: u8| {
            let xml = format!(
                r#"<p:sp xmlns:p="p" xmlns:a="a"><p:nvSpPr><p:nvPr>{ph}</p:nvPr></p:nvSpPr><p:txBody><a:p><a:pPr lvl="{lvl}"/><a:r><a:t>x</a:t></a:r></a:p></p:txBody></p:sp>"#
            );
            let dom = roxmltree::Document::parse(&xml).unwrap();
            let ph = dom.descendants().find(|n| n.has_tag_name("ph"));
            let body = dom.descendants().find(|n| n.has_tag_name("txBody"));
            let para = dom.descendants().find(|n| n.has_tag_name("p")).unwrap();
            list_kind(para, body, ph, &map)
        };
        // Body: lvl1 from the master's bodyStyle bullet, lvl2 the layout's
        // buNone, lvl3 the master's numbering.
        assert_eq!(kind(r#"<p:ph idx="1"/>"#, 0), Some(false));
        assert_eq!(kind(r#"<p:ph idx="1"/>"#, 1), None);
        assert_eq!(kind(r#"<p:ph idx="1"/>"#, 2), Some(true));
        // A centred title (idx 0, matching the layout's) and a subtitle both
        // read otherStyle, not titleStyle.
        assert_eq!(kind(r#"<p:ph type="ctrTitle"/>"#, 0), Some(true));
        assert_eq!(kind(r#"<p:ph type="subTitle" idx="2"/>"#, 0), Some(true));
        // `title` reads titleStyle's buNone.
        assert_eq!(kind(r#"<p:ph type="title"/>"#, 0), None);
        // No layout placeholder with idx 7: the master is not consulted and
        // only the level > 0 fallback is left.
        assert_eq!(kind(r#"<p:ph idx="7"/>"#, 0), None);
        assert_eq!(kind(r#"<p:ph idx="7"/>"#, 1), Some(false));
        // A text box never inherits.
        assert_eq!(kind("", 0), None);
    }
}

#[cfg(test)]
mod json_tree_tests {
    use super::*;
    use crate::backend::ooxml::image_dpi_tests::png;
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};
    use serde_json::Value;

    /// Drop what a conformance comparison never looks at: the file's
    /// `origin` and schema `version`, an image's bytes (PIL re-encodes
    /// them; ours are the embedded file's), and the alt-text description a
    /// picture carries here and not upstream (#676).
    fn normalize(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.remove("origin");
                m.remove("version");
                if let Some(uri) = m.get_mut("uri") {
                    *uri = Value::Null;
                }
                if m.get("meta")
                    .and_then(|meta| meta.pointer("/description/created_by"))
                    == Some(&Value::from("alt_text"))
                {
                    m.remove("meta");
                }
                if let Some(Value::Array(notes)) = m.get_mut("annotations") {
                    notes.retain(|a| a.get("provenance") != Some(&Value::from("alt_text")));
                }
                m.values_mut().for_each(normalize);
            }
            Value::Array(a) => a.iter_mut().for_each(normalize),
            _ => {}
        }
    }

    /// The JSON is docling's item tree: on every mirrored fixture it is
    /// structurally identical to upstream's groundtruth (docling 2.129) —
    /// slide groups, `paragraph`/`title`/`list_item` labels and markers,
    /// list groups, the non-empty table cells, pictures with the file's
    /// dpi, chart captions, notes, `comment_section` groups, and every
    /// item's raw-EMU provenance with its per-item `charspan`.
    /// The fixtures whose groundtruth predates docling#4443 and which have
    /// runs it reads (#1550).
    const PREDATES_DOCLING_4443: &[&str] =
        &["powerpoint_comments.pptx", "powerpoint_issue_2663.pptx"];

    #[test]
    fn json_is_structurally_identical_to_docling_groundtruth() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/pptx");
        let mut compared = 0;
        for entry in std::fs::read_dir(root.join("sources")).expect("pptx corpus") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            let Ok(gt) =
                std::fs::read_to_string(root.join("groundtruth").join(format!("{name}.json")))
            else {
                continue;
            };
            // #1550 ports docling#4443 (a link or a style on part of a
            // paragraph), which the mirrored groundtruth predates; these
            // fixtures have such runs. The regression suite's expected
            // files hold their output until the mirror is refreshed.
            if PREDATES_DOCLING_4443.contains(&name.as_str()) {
                continue;
            }
            let bytes = std::fs::read(&path).expect("fixture bytes");
            let doc = PptxBackend
                .convert(&SourceDocument::from_bytes(&name, InputFormat::Pptx, bytes))
                .expect("converts");
            let mut ours: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
            let mut want: Value = serde_json::from_str(&gt).unwrap();
            for v in [&mut ours, &mut want] {
                v.as_object_mut().unwrap().remove("name");
                normalize(v);
            }
            assert_eq!(
                ours, want,
                "{name}: JSON differs from docling's groundtruth"
            );
            compared += 1;
        }
        assert!(compared >= 6, "{compared} fixtures compared");
    }

    /// python-pptx's `Image.dpi`: Pillow's value rounded half-to-even, 72
    /// when absent or outside 1–2048.
    #[test]
    fn dpi_follows_python_pptx() {
        let phys = |ppu: u32| {
            let mut d = ppu.to_be_bytes().to_vec();
            d.extend(ppu.to_be_bytes());
            d.push(1);
            d
        };
        assert_eq!(
            pptx_dpi(&png(&[(b"pHYs", phys(11811))])),
            300,
            "299.9994 rounds up"
        );
        assert_eq!(pptx_dpi(&png(&[(b"pHYs", phys(2835))])), 72, "72.009");
        assert_eq!(
            pptx_dpi(&png(&[(b"pHYs", phys(100_000))])),
            72,
            "2540 is out of range"
        );
        assert_eq!(pptx_dpi(&png(&[(b"IEND", vec![])])), 72, "no pHYs");
        assert_eq!(pptx_dpi(b"GIF89a"), 72);
    }
}

#[cfg(test)]
mod math_tests {
    use super::*;

    /// #575: `<a14:m>` equations — inline `$…$` among words, a formula of
    /// their own when the paragraph holds nothing else.
    #[test]
    fn paragraph_equations_are_latex() {
        let xml = r#"<p:txBody xmlns:p="p" xmlns:a="a" xmlns:a14="a14" xmlns:m="m">
            <a:p><a:r><a:t>Area</a:t></a:r><a14:m><m:oMath><m:r><m:t>A=</m:t></m:r>
              <m:sSup><m:e><m:r><m:t>r</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup>
            </m:oMath></a14:m><a:r><a:t> here</a:t></a:r></a:p>
            <a:p><a14:m><m:oMathPara><m:oMath><m:r><m:t>E=mc^2</m:t></m:r></m:oMath></m:oMathPara></a14:m></a:p>
        </p:txBody>"#;
        let dom = roxmltree::Document::parse(xml).unwrap();
        let paras: Vec<XmlNode> = dom
            .descendants()
            .filter(|n| n.has_tag_name("p") && n.tag_name().namespace() == Some("a"))
            .collect();
        assert_eq!(paragraph_text(paras[0]), "Area $A=r^{2}$ here");
        assert_eq!(paragraph_math(paras[0]), None);
        assert_eq!(paragraph_text(paras[1]), "$E=mc^2$");
        assert_eq!(paragraph_math(paras[1]), Some(vec!["E=mc^2".to_string()]));
    }

    /// PowerPoint wraps a text box holding an equation in
    /// `mc:AlternateContent`: after `mc.rs` settles it, the `a14` Choice's
    /// shape is on the tree and the picture Fallback is not.
    #[test]
    fn equation_shapes_come_from_the_a14_choice() {
        let xml = r#"<p:spTree xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main">
            <mc:AlternateContent><mc:Choice Requires="a14"><p:sp><p:nvSpPr><p:cNvPr id="2" name="eq"/></p:nvSpPr></p:sp></mc:Choice>
              <mc:Fallback><p:sp><p:nvSpPr><p:cNvPr id="2" name="eq picture"/></p:nvSpPr></p:sp></mc:Fallback></mc:AlternateContent>
        </p:spTree>"#;
        let xml = crate::backend::mc::resolve_alternate_content(xml);
        let dom = roxmltree::Document::parse(&xml).unwrap();
        let names: Vec<&str> = shapes_by_position(dom.root_element(), &PhMap::default())
            .into_iter()
            .filter_map(|sp| descendant(sp, "cNvPr").and_then(|c| c.attribute("name")))
            .collect();
        assert_eq!(names, vec!["eq"]);
    }
}

#[cfg(test)]
mod span_tests {
    use super::*;

    /// #1297 (docling#5603): a table cell's spans are clamped to what fits
    /// from its place; malformed, zero, signed or missing values are 1.
    #[test]
    fn spans_are_clamped_to_the_table() {
        assert_eq!(declared_span(Some("1000000000"), 3), 3);
        assert_eq!(declared_span(Some("99999999999999999999999999"), 3), 3);
        assert_eq!(declared_span(Some("0"), 3), 1);
        assert_eq!(declared_span(Some("-2"), 3), 1);
        assert_eq!(declared_span(Some("2.5"), 3), 1);
        assert_eq!(declared_span(Some(" 2 "), 3), 2);
        assert_eq!(declared_span(None, 3), 1);
        assert_eq!(declared_span(Some("5"), 0), 1);
        let xml = r#"<a:tbl xmlns:a="a"><a:tr><a:tc gridSpan="1000000000" rowSpan="0"><a:txBody><a:p><a:r><a:t>A</a:t></a:r></a:p></a:txBody></a:tc><a:tc hMerge="1"><a:txBody><a:p><a:r><a:t>B</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc rowSpan="70000"><a:txBody><a:p><a:r><a:t>C</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl>"#;
        let dom = roxmltree::Document::parse(xml).unwrap();
        let cells = tree_table_cells(dom.root_element());
        let spans: Vec<(usize, usize)> = cells.iter().map(|c| (c.row_span, c.col_span)).collect();
        assert_eq!(spans, vec![(1, 2), (1, 1), (1, 1)]);
    }
}

#[cfg(test)]
mod run_tests {
    use crate::backend::DeclarativeBackend;
    use crate::source::SourceDocument;
    use crate::InputFormat;

    /// #1550 (docling#4443): a link or a style on part of a paragraph is
    /// kept, as an inline group of runs; a plain paragraph stays one item.
    #[test]
    fn links_and_formatting_on_part_of_a_paragraph() {
        let path = format!(
            "{}/tests/data/pptx/sources/pptx_run_links_and_formatting.pptx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.pptx", InputFormat::Pptx, bytes);
        let doc = super::PptxBackend.convert(&src).expect("converts");
        let md = doc.export_to_markdown();
        assert!(
            md.contains("[the manual](https://example.org/manual?a=1&b=2)"),
            "{md}"
        );
        assert!(md.contains("**first**"), "{md}");
        assert!(md.contains("*italic*"), "{md}");
        assert!(
            md.contains("[whole link](https://example.org/whole)"),
            "{md}"
        );
        assert!(md.contains("\nOnly text\n"), "{md}");
    }

    /// #1697: a formatted paragraph that opens a slide comes after the
    /// slide's `PageInfo`, not before it; #1698: its runs keep their own
    /// spaces, with no legacy join space around each formatted run.
    #[test]
    fn inline_runs_keep_their_spaces_and_their_slide() {
        let path = format!(
            "{}/tests/data/pptx/sources/pptx_inline_runs_pages.pptx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.pptx", InputFormat::Pptx, bytes);
        let doc = super::PptxBackend.convert(&src).expect("converts");
        let seq: Vec<String> = doc
            .nodes()
            .iter()
            .map(|n| match n {
                docling_core::Node::Prov { inner, .. } => inner.as_ref(),
                n => n,
            })
            .map(|n| match n {
                docling_core::Node::Located { inner, .. } => inner.as_ref(),
                n => n,
            })
            .filter_map(|n| match n {
                docling_core::Node::PageInfo { page_no, .. } => Some(format!("page {page_no}")),
                docling_core::Node::InlineGroup { md_text, .. } => Some(md_text.clone()),
                docling_core::Node::Paragraph { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            seq,
            [
                "page 1",
                "Slide one, **formatted**",
                "Slide one, plain",
                "page 2",
                "Slide two, **formatted**",
                "Slide two, plain",
                "page 3",
                "Adapted to [dredging](http://x.y/)-type jobs, **bold**, and *it*alic end.",
            ]
        );
        let md = doc.export_to_markdown();
        assert!(
            md.contains(
                "\nAdapted to [dredging](http://x.y/)-type jobs, **bold**, and *it*alic end.\n"
            ),
            "{md}"
        );
    }

    /// #1627: a text box placed on the slide's master and on its layout
    /// (not a placeholder) is furniture of the slide, master first, after
    /// the slide's own shapes; `showMasterSp="0"` on the slide keeps both
    /// off it. The default export is the slide's own text.
    #[test]
    fn layout_and_master_text_boxes_are_slide_furniture() {
        let path = format!(
            "{}/tests/data/pptx/sources/pptx_layout_master_text.pptx",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture exists");
        let src = SourceDocument::from_bytes("x.pptx", InputFormat::Pptx, bytes);
        let doc = super::PptxBackend.convert(&src).expect("converts");
        let tree = doc.tree.as_ref().expect("tree");
        let texts: Vec<(String, Option<usize>, Option<docling_core::ContentLayer>)> = tree
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                docling_core::tree::TreeKind::Text { text, .. } => {
                    Some((text.clone(), it.parent, it.layer))
                }
                _ => None,
            })
            .collect();
        let f = Some(docling_core::ContentLayer::Furniture);
        assert_eq!(
            texts,
            [
                ("Budget".to_string(), Some(0), None),
                ("Project Falcon".to_string(), Some(0), f),
                ("Text of the layout".to_string(), Some(0), f),
                ("No background".to_string(), Some(4), None),
            ]
        );
        assert_eq!(doc.export_to_markdown(), "# Budget\n\n# No background\n");
    }

    /// A master's text box in a group is read too, one hidden there is not,
    /// and a slide-number or date field on the master (`‹#›`) is no text; a
    /// slide's own field keeps its value.
    #[test]
    fn a_master_group_is_read_and_its_fields_are_not() {
        let sp = |attrs: &str, runs: &str| {
            format!(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="9" name="t"{attrs}/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p>{runs}</a:p></p:txBody></p:sp>"#
            )
        };
        let group = |attrs: &str, inner: &str| {
            format!(
                r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr id="8" name="g"{attrs}/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{inner}</p:grpSp>"#
            )
        };
        let number = r#"<a:fld id="{1}" type="slidenum"><a:rPr/><a:t>‹#›</a:t></a:fld>"#;
        let date = r#"<a:fld id="{2}" type="datetime1"><a:t>1/2/2020</a:t></a:fld>"#;
        let words = |t: &str| format!("<a:r><a:t>{t}</a:t></a:r>");
        let master_shapes = [
            group("", &group("", &sp("", &words("Grouped")))),
            group(r#" hidden="1""#, &sp("", &words("Hidden group"))),
            sp("", number),
            sp("", date),
            sp("", &format!("{}{number}", words("Page "))),
        ]
        .concat();
        let own = sp(
            "",
            r#"<a:fld id="{3}" type="slidenum"><a:t>1</a:t></a:fld>"#,
        );

        let path = format!(
            "{}/tests/data/pptx/sources/pptx_layout_master_text.pptx",
            env!("CARGO_MANIFEST_DIR")
        );
        let mut deck =
            zip::ZipArchive::new(std::fs::File::open(path).expect("fixture exists")).unwrap();
        let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for i in 0..deck.len() {
            let mut part = deck.by_index(i).unwrap();
            let name = part.name().unwrap().to_string();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut part, &mut bytes).unwrap();
            let added = match name.as_str() {
                "ppt/slideMasters/slideMaster1.xml" => Some(&master_shapes),
                "ppt/slides/slide1.xml" => Some(&own),
                _ => None,
            };
            if let Some(added) = added {
                let xml = String::from_utf8(bytes).unwrap();
                bytes = xml
                    .replacen("</p:spTree>", &format!("{added}</p:spTree>"), 1)
                    .into_bytes();
            }
            out.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut out, &bytes).unwrap();
        }
        let bytes = out.finish().unwrap().into_inner();
        let src = SourceDocument::from_bytes("x.pptx", InputFormat::Pptx, bytes);
        let doc = super::PptxBackend.convert(&src).expect("converts");
        let texts = |layer: Option<docling_core::ContentLayer>| -> Vec<String> {
            let tree = doc.tree.as_ref().expect("tree");
            tree.items
                .iter()
                .filter(|it| it.layer == layer)
                .filter_map(|it| match &it.kind {
                    docling_core::tree::TreeKind::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            texts(Some(docling_core::ContentLayer::Furniture)),
            ["Project Falcon", "Grouped", "Page ", "Text of the layout"]
        );
        assert_eq!(texts(None), ["Budget", "1", "No background"]);
    }
}
