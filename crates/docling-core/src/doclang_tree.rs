//! DocLang straight from docling's item tree (#884) — docling-core's
//! `DocLangDocSerializer` ported call-for-call over an [`ItemTree`], the
//! structure the JSON export writes. Every backend that builds a tree gets
//! its DocLang from here (the LaTeX and RIS ones first, the rest with
//! DocLang 0.9, whose inline runs carry their own whitespace — which only
//! the tree's runs do).
//!
//! The flat serializer (`doclang.rs`) reads the Markdown-flavoured node
//! stream and reproduces `minidom.toprettyxml`'s layout fragment by fragment.
//! That stream cannot say what the tree says: a footnote's label, a
//! caption's or a table cell's inline formulas, a list item's raw text (a
//! LaTeX `*` re-parsed as italics), a paragraph docling never wrote as
//! Markdown. Here the item tree is serialized the way docling-core does it —
//! the *minified* markup first (every part joined by the record delimiter
//! `"\n"`, an inline group's runs concatenated as they are), then the same
//! post-processing `serialize_doc` runs ([`crate::doclang_xml::finish`]):
//! parse, unwrap each `<content>` that reads the same bare, pretty-print with
//! every text block body on one line (DocLang 0.9 reads a line break inside
//! a body as a space), expand the self-closed tokens that may not be
//! self-closing. The layout then falls out of upstream's own rules instead of
//! being rebuilt case by case.
//!
//! Scope: what docling-core's serializer does for documents without
//! provenance or form structure. An item the port does not cover — a
//! located item, a field region — makes
//! [`export`] return `None`, and the caller falls back to the flat
//! serializer, so no content is lost.
//!
//! One deliberate divergence: a TikZ picture's `meta.code` is left out.
//! docling-core writes it as `<custom><code>` holding the field's Python
//! repr (`confidence=None created_by=None text='…' language=<…>`) — a
//! serialization accident the Markdown export leaves out too
//! (docs/MIGRATION.md § LaTeX); the JSON keeps the code.

use std::collections::HashMap;

use crate::doclang::{
    code_lang_label, is_rtl, track_cues_markup, track_msecs, Pictures, TrackCue, TrackTurn,
};
use crate::tree::{ItemTree, TreeKind};
use crate::ContentLayer;

/// docling-core 2.108's `_DOCLANG_VERSION` (docling-core#940) — 0.10 renames
/// the temporal tokens; the body markup is otherwise 0.9's.
const VERSION: &str = "0.10";

/// The pretty-printing delimiter (`_get_delim` with an indentation set).
const DELIM: &str = "\n";

/// The serialized document and, when asked for, the picture assets its
/// `<src>` references name.
pub(crate) type Export = (String, Vec<(String, Vec<u8>)>);

/// Serialize `tree` to DocLang, pictures written per `pictures` (docling's
/// `image_mode`; `Referenced` is `save_as_doclang_archive`'s run: every body
/// picture with an image gets `<src uri="assets/image_….png"/>`). `None`
/// when the tree holds something the port does not cover (module docs).
pub(crate) fn export(
    tree: &ItemTree,
    pages: &[(usize, f64, f64)],
    pictures: Pictures,
) -> Option<Export> {
    let declared: HashMap<usize, (f64, f64)> = pages.iter().map(|&(n, w, h)| (n, (w, h))).collect();
    let outside = tree.items.iter().filter(|it| !it.deleted).find_map(|it| {
        // A located item needs its page's size (docling-core raises on an
        // undeclared page), and an item over several boxes is a thread,
        // which the port does not write yet.
        if it
            .prov
            .iter()
            .chain(&it.more_prov)
            .any(|p| !declared.contains_key(&p.page_no))
        {
            Some("provenance on an undeclared page".to_string())
        } else if !it.more_prov.is_empty()
            && !matches!(
                &it.kind,
                TreeKind::Text { .. } | TreeKind::Code { .. } | TreeKind::Table { .. }
            )
        {
            // docling-core raises on a picture over several boxes, and on a
            // list item over several; so do we decline.
            Some("a picture over several boxes".to_string())
        } else if !it.more_prov.is_empty()
            && matches!(&it.kind, TreeKind::Text { label, .. } if label == "list_item")
        {
            Some("a list item over several boxes".to_string())
        } else {
            unsupported(&it.kind)
        }
    });
    if let Some(why) = outside {
        crate::debug_log!("doclang: item tree outside the port ({why}), serializing the nodes");
        return None;
    }
    // The document docling-core serializes: its `validate_misplaced_list_items`
    // has run on it, and a tree of trimmed runs reads with the pre-1.11 join
    // re-injected (#997) — what the JSON export writes too.
    let mut tree = tree.clone();
    if !tree.inline_whitespace {
        tree.separate_legacy_inline_runs();
    }
    tree.wrap_misplaced_list_items();
    let tree = &tree;
    let mut ser = Ser::new(tree, pictures);
    ser.pages = declared;
    // `serialize_doc`: the parts regrouped page-major when a thread broke
    // inside one, joined, and each page-break marker made one
    // `<page_break/>` per declared page.
    let parts = ser.walk(None, false);
    let parts = ser.order_fragmented_parts_by_page(parts);
    let body = parts
        .iter()
        .map(|p| p.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(DELIM);
    let body = ser.align_page_breaks(&body);
    let xml = format!("<doclang version=\"{VERSION}\">{body}</doclang>");
    Some((
        crate::doclang_xml::finish(&xml),
        ser.assets.unwrap_or_default(),
    ))
}

/// Kinds and payloads outside the port (module docs).
fn unsupported(kind: &TreeKind) -> Option<String> {
    match kind {
        TreeKind::FieldRegion { .. } => Some("field region".into()),
        TreeKind::Text { label, .. } if text_token(label).is_none() => {
            Some(format!("text label {label}"))
        }
        _ => None,
    }
}

/// The element a text item of `label` serializes as — `DocLangTextSerializer`'s
/// mapping — `None` for a label the port does not cover. Titles and section
/// headers (`<heading>`) and list items (`<ldiv/>`, virtual text) get their
/// wrapper from the caller.
fn text_token(label: &str) -> Option<&'static str> {
    Some(match label {
        "title" | "section_header" => "heading",
        "list_item" => "text",
        // v0.5: a caption is only valid in a host's head; a standalone one is text.
        "caption" | "checkbox_selected" | "checkbox_unselected" => "text",
        "empty_value" | "handwritten_text" | "paragraph" | "reference" | "grading_scale" => "text",
        "text" => "text",
        "footnote" => "footnote",
        "formula" => "formula",
        "page_header" => "page_header",
        "page_footer" => "page_footer",
        _ => return None,
    })
}

/// docling-core's `_escape_text` (AUTO escape and wrap modes).
fn escape(text: &str) -> String {
    crate::doclang_xml::escape_text(text, true)
}

/// docling-core's `_escape_xml_attr`.
fn escape_attr(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn wrap(text: &str, tag: &str) -> String {
    format!("<{tag}>{text}</{tag}>")
}

struct Ser<'t> {
    tree: &'t ItemTree,
    visited: Vec<bool>,
    /// docling's `_captions_of_some_item`: a host serializes these itself.
    caption: Vec<bool>,
    /// `_satellite_descendants`: content inside a caption, which no outer
    /// walk may emit again.
    in_caption: Vec<bool>,
    /// Picture → its `_with_pictures_refs` image index.
    pic_index: HashMap<usize, usize>,
    pictures: Pictures,
    assets: Option<Vec<(String, Vec<u8>)>>,
    /// The referenced assets' digests and PNG bytes, decoded up front in
    /// parallel (#898); empty for the other modes.
    digests: crate::pixel_digest::Assets,
    /// The `<track>`s written so far, implicit ones included — the
    /// position that names a track's recordings in the archive.
    tracks: usize,
    /// `doc.pages`: each declared page's `(width, height)`.
    pages: HashMap<usize, (f64, f64)>,
    /// The page breaks written, by the number `_iterate_items` gives one
    /// (`#/pb/N`) — numbered from 0 in *every* walk, and the visited set is
    /// one for the document, so a nested walk's break takes the number of
    /// an outer one, and the other is then skipped. docling-core's
    /// behaviour, kept as it is.
    breaks_seen: std::collections::HashSet<usize>,
    /// `_suppressed_page_breaks`: a page transition a thread already wrote.
    suppressed: std::collections::HashSet<(usize, usize)>,
    /// `_thread_id_by_ref`: the thread id of each item written in
    /// fragments.
    threads: HashMap<usize, usize>,
}

/// One box of a table written as a thread: its slice of the grid
/// (`row_start, row_end, col_start, col_end`), its provenance, the thread,
/// and whether it is the first.
struct TableSlice {
    bounds: (usize, usize, usize, usize),
    prov: crate::tree::TreeProv,
    thread: usize,
    first: bool,
}

/// One box of an item written as a thread: its slice of the text, its
/// provenance, the thread it belongs to, and whether it is the first.
struct Fragment {
    text: String,
    prov: crate::tree::TreeProv,
    thread: usize,
    first: bool,
}

/// One part of a walk: its text, whether it is a document-level page break
/// (`_PageBreakSerResult`, with the page it opens), and the page of the
/// first located item it was serialized from.
struct Part {
    text: String,
    doc_break: Option<usize>,
    page: Option<usize>,
}

/// What `_iterate_items` yields with `add_page_breaks`: an item, or the
/// break in front of one on a later page.
enum Step {
    Item(usize),
    Break { n: usize, prev: usize, next: usize },
}

/// `_create_page_break_markup`: the placeholder `serialize_doc` replaces.
fn break_marker(prev: usize, next: usize) -> String {
    format!("#_#_DOCLING_DOC_PAGE_BREAK_{prev}_{next}_#_#")
}

/// `_get_page_breaks`: every placeholder in `text` — `(the marker, prev,
/// next)`.
fn break_markers(text: &str) -> Vec<(String, usize, usize)> {
    const OPEN: &str = "#_#_DOCLING_DOC_PAGE_BREAK_";
    let mut out = Vec::new();
    let mut rest = text;
    // No index into the text: it is the document's own words around our
    // markers, so every cut is `split_once` / `get` / `strip_prefix`.
    while let Some((_, tail)) = rest.split_once(OPEN) {
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let a = digits(tail);
        let parsed = (|| {
            let (prev, after) = (tail.get(..a)?, tail.get(a..)?.strip_prefix('_')?);
            let b = digits(after);
            let (next, end) = (after.get(..b)?, after.get(b..)?.strip_prefix("_#_#")?);
            // The marker as it stands in the text, digit for digit.
            let marker = format!("{OPEN}{prev}_{next}_#_#");
            Some((marker, prev.parse().ok()?, next.parse().ok()?, end))
        })();
        match parsed {
            Some((marker, prev, next, end)) => {
                out.push((marker, prev, next));
                rest = end;
            }
            None => rest = tail,
        }
    }
    out
}

/// Python's `round` — to the nearest integer, a half to the even one.
fn py_round(x: f64) -> i64 {
    let floor = x.floor();
    let diff = x - floor;
    let down = floor as i64;
    if diff > 0.5 || (diff == 0.5 && down % 2 != 0) {
        down + 1
    } else {
        down
    }
}

/// `_create_location_tokens_for_bbox`: the four `<location>` tokens of a
/// top-left box on a page, on DocLang's 512 grid.
fn location_tokens([l, t, r, b]: [f64; 4], (page_w, page_h): (f64, f64)) -> String {
    const RES: i64 = 512;
    // `_quantize_to_resolution`: clamped to `[0, RES)`.
    let q = |v: f64| py_round(RES as f64 * v).clamp(0, RES - 1);
    let (x0, x1) = (l.min(r) / page_w, l.max(r) / page_w);
    let (y0, y1) = (t.min(b) / page_h, t.max(b) / page_h);
    [q(x0), q(y0), q(x1), q(y1)]
        .iter()
        .map(|v| format!("<location value=\"{v}\"/>"))
        .collect()
}

impl<'t> Ser<'t> {
    fn new(tree: &'t ItemTree, pictures: Pictures) -> Self {
        let n = tree.items.len();
        let mut caption = vec![false; n];
        // `_satellites_of_some_item`: captions and footnotes alike — a
        // float serializes them itself.
        for it in &tree.items {
            for &c in captions_of(&it.kind).iter().chain(&footnotes_of(it)) {
                caption[c] = true;
            }
        }
        let mut in_caption = vec![false; n];
        for c in (0..n).filter(|&c| caption[c]) {
            let mut stack: Vec<usize> = tree.items[c].children.clone();
            while let Some(d) = stack.pop() {
                in_caption[d] = true;
                stack.extend(tree.items[d].children.iter().copied());
            }
        }
        // `_with_pictures_refs` counts every body-layer picture of the
        // default `iterate_items` walk (a picture's own children unvisited),
        // image or not — and every track, whose image is its cover
        // (docling-core#940).
        let mut pic_index = HashMap::new();
        let mut order = Vec::new();
        for &b in &tree.body {
            pre_order(tree, b, &mut order);
        }
        for id in order {
            let it = &tree.items[id];
            if matches!(it.kind, TreeKind::Picture { .. } | TreeKind::Track { .. })
                && it.layer.is_none()
            {
                let next = pic_index.len();
                pic_index.insert(id, next);
            }
        }
        let digests = if matches!(pictures, Pictures::Referenced { .. }) {
            let mut ids: Vec<usize> = pic_index.keys().copied().collect();
            ids.sort_unstable();
            crate::pixel_digest::Assets::prepare(ids.into_iter().filter_map(|id| {
                match &tree.items[id].kind {
                    TreeKind::Picture {
                        image: Some(img), ..
                    }
                    | TreeKind::Track {
                        image: Some(img), ..
                    } => Some(img.data.as_slice()),
                    _ => None,
                }
            }))
        } else {
            crate::pixel_digest::Assets::empty()
        };
        Ser {
            tree,
            visited: vec![false; n],
            caption,
            in_caption,
            pic_index,
            pictures,
            assets: matches!(pictures, Pictures::Referenced { collect: true }).then(Vec::new),
            digests,
            tracks: 0,
            pages: HashMap::new(),
            breaks_seen: Default::default(),
            suppressed: Default::default(),
            threads: HashMap::new(),
        }
    }

    /// A provenance box as docling's top-left box on its page
    /// (`to_top_left_origin`), with the page's size.
    fn top_left(&self, prov: &crate::tree::TreeProv) -> Option<([f64; 4], (f64, f64))> {
        let &(w, h) = self.pages.get(&prov.page_no)?;
        let [l, t, r, b] = prov.bbox;
        Some(if prov.bottom_left {
            ([l, h - t, r, h - b], (w, h))
        } else {
            ([l, t, r, b], (w, h))
        })
    }

    /// `_create_location_tokens_for_item` for one provenance entry.
    fn location(&self, prov: &crate::tree::TreeProv) -> String {
        self.top_left(prov)
            .map(|(bbox, page)| location_tokens(bbox, page))
            .unwrap_or_default()
    }

    /// The item's own location tokens — empty for an item without
    /// provenance.
    fn own_location(&self, id: usize) -> String {
        self.tree.items[id]
            .prov
            .as_ref()
            .map(|p| self.location(p))
            .unwrap_or_default()
    }

    /// The page of the first located item in `id`'s walk (itself first).
    fn first_page(&self, id: usize) -> Option<usize> {
        let mut order = Vec::new();
        pre_order(self.tree, id, &mut order);
        order.into_iter().find_map(|i| self.tree.break_page(i))
    }

    /// `_iterate_items(add_page_breaks=True)` over `order`: each item, with
    /// a break in front of the first one on a later page. A list or inline
    /// group announces the break of its first located item ahead of
    /// itself, under the number the item's own break will take.
    fn steps(&self, order: Vec<usize>) -> Vec<Step> {
        let tree = self.tree;
        let mut out = Vec::with_capacity(order.len());
        let mut prev: Option<usize> = None;
        let mut n = 0;
        let mut looked: std::collections::HashSet<usize> = Default::default();
        for id in order {
            let item = &tree.items[id];
            let implicit = !tree.doclang_pages.is_empty();
            let ahead = self.is_list_group(id)
                || self.is_inline_group(id)
                // A transparent group is written whole: announce the break
                // of its first item before it for DocLang without locations.
                || (implicit && matches!(item.kind, TreeKind::Group { .. }));
            if ahead && looked.insert(id) {
                // The first located item of the group's own walk; the groups
                // met on the way have had their look.
                let mut sub = Vec::new();
                pre_order(tree, id, &mut sub);
                let mut first = None;
                for i in sub {
                    if self.is_list_group(i)
                        || self.is_inline_group(i)
                        || (implicit && matches!(tree.items[i].kind, TreeKind::Group { .. }))
                    {
                        looked.insert(i);
                    } else if let Some(page) = tree.break_page(i) {
                        first = Some(page);
                        break;
                    }
                }
                if let (Some(page), Some(before)) = (first, prev) {
                    if page > before {
                        out.push(Step::Break {
                            n,
                            prev: before,
                            next: page,
                        });
                    }
                }
            } else if let (false, Some(page)) = (
                matches!(item.kind, TreeKind::Group { .. }),
                tree.break_page(id),
            ) {
                if prev.is_none_or(|before| page > before) {
                    if let Some(before) = prev {
                        out.push(Step::Break {
                            n,
                            prev: before,
                            next: page,
                        });
                        n += 1;
                    }
                    prev = Some(page);
                }
            }
            out.push(Step::Item(id));
        }
        out
    }

    /// `_order_fragmented_parts_by_page`: when a part broke across pages
    /// inside itself (a thread), the parts are regrouped page-major — each
    /// fragment with its page — and the pages joined by breaks.
    fn order_fragmented_parts_by_page(&self, parts: Vec<Part>) -> Vec<Part> {
        let internal = parts
            .iter()
            .any(|p| p.doc_break.is_none() && !break_markers(&p.text).is_empty());
        if !internal {
            return parts;
        }
        let mut by_page: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
        let mut pending: Vec<String> = Vec::new();
        let mut current: Option<usize> = None;
        let mut put = |page: usize, text: String, pending: &mut Vec<String>| {
            let bucket = by_page.entry(page).or_default();
            bucket.append(pending);
            bucket.push(text);
        };
        for part in parts {
            if let Some(next) = part.doc_break {
                current = Some(next);
                continue;
            }
            let breaks = break_markers(&part.text);
            if let Some(&(_, first_prev, _)) = breaks.first() {
                let mut remainder = part.text.as_str();
                let mut page = first_prev;
                for (marker, _, next) in &breaks {
                    let Some((fragment, rest)) = remainder.split_once(marker.as_str()) else {
                        continue;
                    };
                    if !fragment.is_empty() {
                        put(page, fragment.to_string(), &mut pending);
                    }
                    remainder = rest;
                    page = *next;
                }
                if !remainder.is_empty() {
                    put(page, remainder.to_string(), &mut pending);
                }
                current = Some(page);
                continue;
            }
            match part.page.or(current) {
                None => pending.push(part.text),
                Some(page) => {
                    put(page, part.text, &mut pending);
                    current = Some(page);
                }
            }
        }
        let plain = |text: String| Part {
            text,
            doc_break: None,
            page: None,
        };
        if !pending.is_empty() {
            match current {
                None => return pending.into_iter().map(plain).collect(),
                Some(page) => by_page.entry(page).or_default().append(&mut pending),
            }
        }
        let mut out = Vec::new();
        let mut before: Option<usize> = None;
        for (page, texts) in by_page {
            if let Some(prev) = before {
                out.push(plain(break_marker(prev, page)));
            }
            out.extend(texts.into_iter().map(plain));
            before = Some(page);
        }
        out
    }

    /// `_align_page_breaks`: each marker becomes one `<page_break/>` per
    /// declared page it crosses (at least one), and the declared pages
    /// before the first and after the last page written get theirs.
    fn align_page_breaks(&self, text: &str) -> String {
        const SEP: &str = "<page_break/>";
        let mut declared: Vec<usize> = self.pages.keys().copied().collect();
        declared.sort_unstable();
        // `bisect_right` / `bisect_left` over the declared pages.
        let right = |page: usize| declared.partition_point(|&p| p <= page);
        let left = |page: usize| declared.partition_point(|&p| p < page);
        let breaks = break_markers(text);
        let mut text = text.to_string();
        for (marker, prev, next) in &breaks {
            let skipped = right(*next).saturating_sub(right(*prev)).max(1);
            text = text.replace(marker.as_str(), &SEP.repeat(skipped));
        }
        if declared.is_empty() {
            return text;
        }
        let (first, last) = match breaks.first() {
            Some(&(_, prev, _)) => (prev, breaks.iter().map(|b| b.2).max().unwrap_or(prev)),
            None => {
                // `_first_content_page`: the first located item's page.
                let mut order = Vec::new();
                for &b in &self.tree.body {
                    pre_order(self.tree, b, &mut order);
                }
                let page = order
                    .into_iter()
                    .filter(|&i| !matches!(self.tree.items[i].kind, TreeKind::Group { .. }))
                    .find_map(|i| self.tree.break_page(i))
                    .unwrap_or(declared[0]);
                (page, page)
            }
        };
        format!(
            "{}{text}{}",
            SEP.repeat(left(first)),
            SEP.repeat(declared.len() - right(last))
        )
    }

    /// `DocSerializer.get_parts`: the walk below `root` (the body when
    /// `None`), each item not yet visited serialized in pre-order — what an
    /// item's serializer consumed (an inline group, a list's items, a rich
    /// cell) is visited by then and skipped.
    fn get_parts(&mut self, root: Option<usize>, inline: bool) -> Vec<String> {
        self.walk(root, inline)
            .into_iter()
            .map(|p| p.text)
            .collect()
    }

    /// [`Self::get_parts`] with what `serialize_doc` reads off each part.
    fn walk(&mut self, root: Option<usize>, inline: bool) -> Vec<Part> {
        let mut order = Vec::new();
        match root {
            Some(r) => pre_order(self.tree, r, &mut order),
            None => {
                for &b in &self.tree.body {
                    pre_order(self.tree, b, &mut order);
                }
            }
        }
        let skip_satellites = root.is_none_or(|r| !self.in_caption[r] && !self.caption[r]);
        let mut parts = Vec::new();
        for step in self.steps(order) {
            let id = match step {
                Step::Item(id) => id,
                Step::Break { n, prev, next } => {
                    // `#/pb/N` is visited like any item, and a transition a
                    // thread wrote is not written again.
                    if self.breaks_seen.insert(n) && !self.suppressed.remove(&(prev, next)) {
                        parts.push(Part {
                            text: break_marker(prev, next),
                            doc_break: Some(next),
                            page: None,
                        });
                    }
                    continue;
                }
            };
            if self.visited[id] || (skip_satellites && self.in_caption[id]) {
                continue;
            }
            self.visited[id] = true;
            let text = self.serialize(id, inline);
            if !text.is_empty() {
                parts.push(Part {
                    text,
                    doc_break: None,
                    page: self.first_page(id),
                });
            }
        }
        parts
    }

    /// `DocSerializer.serialize` for one item: the serializer its class picks.
    fn serialize(&mut self, id: usize, inline: bool) -> String {
        self.visited[id] = true;
        let tree = self.tree;
        let item = &tree.items[id];
        // `DocLangDocSerializer.serialize` (docling-core#940): a timed item
        // outside a track starts an implicit `<track>` of the timed siblings
        // that follow it — a transcript read from a 1.11 document.
        if self.is_timed_unit(id)
            && !item
                .parent
                .is_some_and(|p| matches!(tree.items[p].kind, TreeKind::Track { .. }))
        {
            let run = self.implicit_track(id);
            let cues = self.track_cues(&run);
            if !cues.is_empty() {
                self.tracks += 1;
            }
            return if cues.is_empty() {
                String::new()
            } else {
                wrap(&cues, "track")
            };
        }
        match &item.kind {
            TreeKind::Group { label, .. } if is_list_label(label) => self.list(id, inline),
            TreeKind::Group { label, .. } if label == "inline" => self.inline_group(id),
            // `DocLangFallbackSerializer`: a plain group is transparent.
            TreeKind::Group { .. } => self.get_parts(Some(id), false).join(DELIM),
            TreeKind::Track { .. } => self.track(id),
            TreeKind::Text { .. } | TreeKind::Code { .. } => {
                if self.caption[id] {
                    String::new()
                } else if matches!(item.kind, TreeKind::Code { .. }) && !inline {
                    let host = self.text(id, inline);
                    self.with_footnotes(id, host)
                } else {
                    self.text(id, inline)
                }
            }
            TreeKind::Table { .. } => self.table(id),
            TreeKind::Picture { .. } => {
                let host = self.picture(id);
                self.with_footnotes(id, host)
            }
            // `DocLangKeyValueSerializer` writes nothing; a field region never
            // gets here (`export` declines the tree).
            TreeKind::KeyValueGraph { .. } | TreeKind::FieldRegion { .. } => String::new(),
        }
    }

    fn is_list_item(&self, id: usize) -> bool {
        matches!(&self.tree.items[id].kind, TreeKind::Text { label, .. } if label == "list_item")
    }

    fn is_list_group(&self, id: usize) -> bool {
        matches!(&self.tree.items[id].kind, TreeKind::Group { label, .. } if is_list_label(label))
    }

    fn is_inline_group(&self, id: usize) -> bool {
        matches!(&self.tree.items[id].kind, TreeKind::Group { label, .. } if label == "inline")
    }

    /// `_text_item_hyperlink_uri`: a text, list item, heading, formula or
    /// code item's link.
    fn hyperlink(&self, id: usize) -> Option<&'t str> {
        let tree: &'t ItemTree = self.tree;
        match &tree.items[id].kind {
            TreeKind::Text { hyperlink, .. } | TreeKind::Code { hyperlink, .. } => {
                hyperlink.as_deref()
            }
            _ => None,
        }
    }

    /// `_shared_href` (docling-core#1019): the link every run of the inline
    /// group `id` has, when its enclosing element can carry it — an `<href>`
    /// applies to all content of its element. Never for a group under a
    /// list item, another inline group or a heading (a heading reads
    /// formatted-only content as flat text, so its runs keep their links),
    /// nor under a host whose own text has another link (or none).
    fn shared_href(&self, id: usize) -> Option<&'t str> {
        let tree: &'t ItemTree = self.tree;
        let item = &tree.items[id];
        if let Some(p) = item.parent {
            let heading_or_li = matches!(&tree.items[p].kind,
                TreeKind::Text { label, .. } if matches!(label.as_str(), "list_item" | "title" | "section_header"));
            if heading_or_li || self.is_inline_group(p) {
                return None;
            }
        }
        let mut uris = item.children.iter().map(|&c| self.hyperlink(c));
        let first = uris.next()??;
        if !uris.all(|u| u == Some(first)) {
            return None;
        }
        if let Some(p) = item.parent {
            if let TreeKind::Text { text, .. } | TreeKind::Code { text, .. } = &tree.items[p].kind {
                if !text.is_empty() && self.hyperlink(p) != Some(first) {
                    return None;
                }
            }
        }
        Some(first)
    }

    /// `_list_item_segment_sibling`: a nested list or a picture shares the
    /// item's `<ldiv>` segment.
    fn segment_sibling(&self, id: usize) -> bool {
        self.is_list_group(id) || matches!(self.tree.items[id].kind, TreeKind::Picture { .. })
    }

    /// `_list_item_has_segment_siblings`: the item holds a nested list or a
    /// picture, or a nested list follows it in its own list.
    fn has_segment_siblings(&self, id: usize) -> bool {
        let item = &self.tree.items[id];
        if item.children.iter().any(|&c| self.segment_sibling(c)) {
            return true;
        }
        let Some(parent) = item.parent.filter(|&p| self.is_list_group(p)) else {
            return false;
        };
        let siblings = &self.tree.items[parent].children;
        siblings
            .iter()
            .skip_while(|&&c| c != id)
            .skip(1)
            .any(|&c| self.is_list_group(c))
    }

    /// `DocLangListSerializer`: the items' segments (each nested list and
    /// picture of an item right after it), joined and closed by the delimiter.
    fn list(&mut self, id: usize, inline: bool) -> String {
        let tree = self.tree;
        // Each segment with its primary page (`_primary_page_no`): an
        // item's first box's, none for a nested list.
        let mut segments: Vec<(String, Option<usize>)> = Vec::new();
        let page_of = |i: usize| tree.break_page(i);
        let children = &tree.items[id].children;
        for &c in children {
            if self.is_list_group(c) {
                if self.visited[c] {
                    continue;
                }
                self.visited[c] = true;
                let s = self.serialize(c, inline);
                if !s.is_empty() {
                    segments.push((s, None));
                }
                continue;
            }
            if !self.is_list_item(c) || self.visited[c] {
                continue;
            }
            self.visited[c] = true;
            let s = self.serialize(c, inline);
            if !s.is_empty() {
                segments.push((s, page_of(c)));
            }
            for &sub in &tree.items[c].children {
                if !self.segment_sibling(sub) || self.visited[sub] {
                    continue;
                }
                self.visited[sub] = true;
                let s = self.serialize(sub, inline);
                if !s.is_empty() {
                    let group = matches!(tree.items[sub].kind, TreeKind::Group { .. });
                    segments.push((s, if group { None } else { page_of(sub) }));
                }
            }
        }
        if segments.is_empty() {
            return String::new();
        }
        let ordered = children.first().is_some_and(|&c| {
            matches!(&tree.items[c].kind, TreeKind::Text { label, list: Some(m), .. }
                if label == "list_item" && m.enumerated)
        });
        let open = if ordered {
            "<list class=\"ordered\">"
        } else {
            "<list>"
        };
        // A list is split into threaded per-page blocks only to place the
        // page breaks between them.
        let spans_pages = segments
            .windows(2)
            .any(|w| matches!((w[0].1, w[1].1), (Some(a), Some(b)) if a != b));
        if !spans_pages {
            let texts: Vec<String> = segments.into_iter().map(|s| s.0).collect();
            return format!("{open}{}{DELIM}</list>", texts.join(DELIM));
        }
        let thread = self.thread_id(id);
        let list_open = format!("{open}<thread thread_id=\"{thread}\"/>");
        let mut out = String::new();
        let mut block: Vec<String> = Vec::new();
        let mut current: Option<usize> = None;
        for (text, page) in segments {
            if let (false, Some(page), Some(before)) = (block.is_empty(), page, current) {
                if page != before {
                    out.push_str(&format!("{list_open}{}{DELIM}</list>", block.join(DELIM)));
                    self.suppressed.insert((before, page));
                    out.push_str(&break_marker(before, page));
                    block.clear();
                }
            }
            block.push(text);
            if page.is_some() {
                current = page;
            }
        }
        if !block.is_empty() {
            out.push_str(&format!("{list_open}{}{DELIM}</list>", block.join(DELIM)));
        }
        out
    }

    /// `DocLangInlineSerializer`: the runs concatenated as they are — no
    /// delimiter, each run carries its own significant whitespace (DocLang
    /// 0.9: a line break would read as a space; `<content>` is the
    /// whitespace channel, the pretty-printer lays the element out) — after
    /// the group's head (its layer); wrapped in `<text>` unless the group's
    /// parent is a text item (a list item's only when its segment holds more
    /// than the text), and a group nested in a group only when it has a head.
    fn inline_group(&mut self, id: usize) -> String {
        let tree = self.tree;
        let item = &tree.items[id];
        let mut should_wrap = match item.parent {
            None => true,
            Some(p) if self.is_list_item(p) => self.has_segment_siblings(p),
            Some(p) => !matches!(
                tree.items[p].kind,
                TreeKind::Text { .. } | TreeKind::Code { .. }
            ),
        };
        let mut head = String::new();
        if should_wrap {
            // A link shared by all runs moves to the `<text>` wrapper.
            if let Some(uri) = self.shared_href(id) {
                head.push_str(&href_token(uri));
            }
            if let Some(layer) = item.layer {
                head.push_str(&layer_token(layer));
            }
        }
        // The group's location: its list item's own boxes, else one box
        // around its located runs (on the page of the last of them).
        match item.parent.filter(|&p| self.is_list_item(p)) {
            Some(p) if tree.items[p].prov.is_some() => {
                let host = &tree.items[p];
                for prov in host.prov.iter().chain(&host.more_prov) {
                    head.push_str(&self.location(prov));
                }
            }
            _ => {
                let mut order = Vec::new();
                pre_order(tree, id, &mut order);
                let mut around: Option<[f64; 4]> = None;
                let mut page = None;
                for i in order {
                    let it = &tree.items[i];
                    for prov in it.prov.iter().chain(&it.more_prov) {
                        let Some(([l, t, r, b], size)) = self.top_left(prov) else {
                            continue;
                        };
                        around = Some(match around {
                            None => [l, t, r, b],
                            Some([x0, y0, x1, y1]) => [x0.min(l), y0.min(t), x1.max(r), y1.max(b)],
                        });
                        page = Some(size);
                    }
                }
                if let (Some(bbox), Some(size)) = (around, page) {
                    head.push_str(&location_tokens(bbox, size));
                }
            }
        }
        if item.parent.is_some_and(|p| self.is_inline_group(p)) {
            should_wrap = !head.is_empty();
        }
        let runs: String = self.get_parts(Some(id), true).concat();
        let text = head + &runs;
        if should_wrap {
            wrap(&text, "text")
        } else {
            text
        }
    }

    /// `_element_head_prefix` without provenance or meta: label, href, layer,
    /// then the caption. `href` is the link the head carries (the item's own
    /// unless the caller decided otherwise, `_serialize_single_item`); an
    /// inline run takes its host's layer.
    fn head(
        &self,
        id: usize,
        label: Option<&str>,
        href: Option<&str>,
        caption: &str,
        inline: bool,
    ) -> String {
        // An inline run is located through its host.
        let location = if inline {
            String::new()
        } else {
            self.own_location(id)
        };
        self.head_with(id, label, None, href, &location, caption, inline)
    }

    /// [`Self::head`] with the thread and the location tokens the caller
    /// decided on: label, thread, href, layer, location, then the caption —
    /// the element head's order.
    #[allow(clippy::too_many_arguments)]
    fn head_with(
        &self,
        id: usize,
        label: Option<&str>,
        thread: Option<usize>,
        href: Option<&str>,
        location: &str,
        caption: &str,
        inline: bool,
    ) -> String {
        let item = &self.tree.items[id];
        let mut s = String::new();
        if let Some(l) = label {
            s.push_str(&format!("<label value=\"{}\"/>", escape_attr(l)));
        }
        if let Some(n) = thread {
            s.push_str(&format!("<thread thread_id=\"{n}\"/>"));
        }
        if let Some(uri) = href {
            s.push_str(&href_token(uri));
        }
        if !inline {
            if let Some(layer) = item.layer {
                s.push_str(&layer_token(layer));
            }
        }
        s.push_str(location);
        s.push_str(caption);
        s
    }

    /// `serialize_captions`: each caption as a `<caption>` satellite — its
    /// head, its own text, then its children (an inline group of runs).
    fn captions(&mut self, id: usize) -> String {
        let caps = captions_of(&self.tree.items[id].kind).to_vec();
        self.satellites(&caps, "caption")
    }

    /// `_serialize_satellite` for each of `ids`: a `<caption>` or
    /// `<footnote>` holding the item's head, its own text, then its
    /// children.
    fn satellites(&mut self, ids: &[usize], tag: &str) -> String {
        let tree = self.tree;
        let mut out = String::new();
        for &c in ids {
            let TreeKind::Text { text, .. } = &tree.items[c].kind else {
                continue;
            };
            let mut s = self.head(c, None, self.hyperlink(c), "", false);
            if !text.is_empty() {
                // docling-core#1087: the satellite's text goes through
                // `post_process` — `<rtl>` when right-to-left.
                s.push_str(&rtl(escape(text), text));
            }
            for &child in &tree.items[c].children {
                s.push_str(&self.serialize(child, false));
            }
            if !s.is_empty() {
                out.push_str(&wrap(&s, tag));
            }
        }
        out
    }

    /// `_serialize_floating_satellites`: a float with footnotes is wrapped
    /// with them in a `<group>` so they re-attach on reading — each before
    /// or after the host by layout (`_satellite_placement`), in reading
    /// order (page, top, left) on either side; a footnote whose place
    /// cannot be told (no provenance) goes after the host.
    fn with_footnotes(&mut self, id: usize, host: String) -> String {
        let notes = footnotes_of(&self.tree.items[id]);
        if notes.is_empty() {
            return host;
        }
        type Key = (usize, f64, f64);
        let mut before: Vec<(Key, String)> = Vec::new();
        let mut after: Vec<(Key, String)> = Vec::new();
        let mut unplaced = String::new();
        for note in notes {
            let text = self.satellites(&[note], "footnote");
            if text.is_empty() {
                continue;
            }
            match self.satellite_placement(note, id) {
                Some((true, key)) => after.push((key, text)),
                Some((false, key)) => before.push((key, text)),
                None => unplaced.push_str(&text),
            }
        }
        let by_key = |a: &(Key, String), b: &(Key, String)| {
            a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
        };
        before.sort_by(by_key);
        after.sort_by(by_key);
        if before.is_empty() && after.is_empty() && unplaced.is_empty() {
            return host;
        }
        let join = |side: Vec<(Key, String)>| side.into_iter().map(|s| s.1).collect::<String>();
        wrap(
            &format!("{}{host}{}{unplaced}", join(before), join(after)),
            "group",
        )
    }

    /// `_satellite_placement`: whether the footnote `sat` goes after its
    /// `host` — on a later page, below it, to its right when beside it, or
    /// with its centre lower when over it — and its reading-order key.
    /// `None` when either has no place.
    fn satellite_placement(&self, sat: usize, host: usize) -> Option<(bool, (usize, f64, f64))> {
        let tree = self.tree;
        // `_first_leaf_prov`: the satellite's own box, else its first
        // located descendant's.
        let mut order = Vec::new();
        pre_order(tree, sat, &mut order);
        let sat_prov = order
            .into_iter()
            .find_map(|i| tree.items[i].prov.as_ref())?;
        let host_item = &tree.items[host];
        let host_provs: Vec<&crate::tree::TreeProv> =
            host_item.prov.iter().chain(&host_item.more_prov).collect();
        if host_provs.is_empty() {
            return None;
        }
        let ([sl, st, sr, sb], _) = self.top_left(sat_prov)?;
        let key = (sat_prov.page_no, st, sl);
        let pages = host_provs.iter().map(|p| p.page_no);
        if sat_prov.page_no < pages.clone().min()? {
            return Some((false, key));
        }
        if sat_prov.page_no > pages.max()? {
            return Some((true, key));
        }
        let host_prov = host_provs.iter().find(|p| p.page_no == sat_prov.page_no)?;
        let ([hl, ht, hr, hb], _) = self.top_left(host_prov)?;
        // Clearly above or below the host, then beside it, then over it.
        Some(if sb <= ht {
            (false, key)
        } else if st >= hb {
            (true, key)
        } else if sr <= hl {
            (false, key)
        } else if sl >= hr {
            (true, key)
        } else {
            ((st + sb) / 2.0 > (ht + hb) / 2.0, key)
        })
    }

    /// `DocLangTextSerializer._serialize_single_item`.
    fn text(&mut self, id: usize, inline: bool) -> String {
        let item = &self.tree.items[id];
        if item.more_prov.is_empty() {
            return self.text_item(id, inline, None);
        }
        // `DocLangTextSerializer.serialize`: an item over several boxes is
        // one element per box — the slice of its `orig` the box's charspan
        // names — linked by a thread id, with a page break between two
        // boxes on different pages (which the document walk then does not
        // write again).
        let thread = self.thread_id(id);
        let orig: Vec<char> = match &item.kind {
            TreeKind::Text { text, orig, .. } | TreeKind::Code { text, orig, .. } => {
                orig.as_deref().unwrap_or(text).chars().collect()
            }
            _ => Vec::new(),
        };
        let provs: Vec<crate::tree::TreeProv> =
            item.prov.iter().chain(&item.more_prov).cloned().collect();
        let mut out = String::new();
        for (n, prov) in provs.iter().enumerate() {
            let [from, to] = prov.charspan;
            let (from, to) = (from.min(orig.len()), to.min(orig.len()));
            let piece: String = orig[from.min(to)..to].iter().collect();
            if n > 0 && provs[n - 1].page_no != prov.page_no {
                let (prev, next) = (provs[n - 1].page_no, prov.page_no);
                self.suppressed.insert((prev, next));
                out.push_str(&break_marker(prev, next));
            }
            let fragment = Fragment {
                text: piece,
                prov: prov.clone(),
                thread,
                first: n == 0,
            };
            out.push_str(&self.text_item(id, inline, Some(&fragment)));
        }
        out
    }

    /// `allocate_thread_id`: a document-wide positive number per threaded
    /// item, in the order they are first written.
    fn thread_id(&mut self, id: usize) -> usize {
        let next = self.threads.len() + 1;
        *self.threads.entry(id).or_insert(next)
    }

    /// `_serialize_single_item`; `fragment` makes it one box of a thread.
    fn text_item(&mut self, id: usize, inline: bool, fragment: Option<&Fragment>) -> String {
        let tree = self.tree;
        let item = &tree.items[id];
        let (label, text, formatting) = match &item.kind {
            TreeKind::Text {
                label,
                text,
                formatting,
                ..
            } => (label.as_str(), text.as_str(), *formatting),
            TreeKind::Code {
                text, formatting, ..
            } => ("code", text.as_str(), *formatting),
            _ => unreachable!("text() on a non-text item"),
        };
        // A fragment carries its own slice of the text.
        let text = fragment.map_or(text, |f| f.text.as_str());
        let is_list_item = label == "list_item";
        let open: Option<String> = match (&item.kind, label) {
            (TreeKind::Code { .. }, _) => Some("<code>".into()),
            (_, "title") => Some("<heading>".into()),
            (TreeKind::Text { level, .. }, "section_header") => {
                // Clamped like docling-core: level 1 is the title.
                let level = (level.unwrap_or(1) as usize + 1).min(6);
                Some(if level == 1 {
                    "<heading>".into()
                } else {
                    format!("<heading level=\"{level}\">")
                })
            }
            // `_determine_list_item_wrapper` without provenance: a text item
            // is bare (virtual text) unless it has a link or its segment
            // holds more.
            (_, "list_item") if !text.is_empty() => (self.hyperlink(id).is_some()
                || self.has_segment_siblings(id))
            .then(|| "<text>".into()),
            // An empty located item over children: runs locate themselves
            // through it (the inline serializer), anything else is a group.
            (_, "list_item") => {
                let first = item.children.first().copied();
                (item.prov.is_some() && first.is_some_and(|c| !self.is_inline_group(c)))
                    .then(|| "<group>".into())
            }
            (_, "checkbox_selected" | "checkbox_unselected") => {
                let in_text = item.parent.is_some_and(|p| {
                    matches!(&tree.items[p].kind,
                        TreeKind::Text { text, .. } | TreeKind::Code { text, .. } if text.is_empty())
                });
                (!in_text).then(|| "<text>".into())
            }
            _ => Some(format!("<{}>", text_token(label).unwrap_or("text"))),
        };

        let ldiv = match &item.kind {
            TreeKind::Text { list: Some(m), .. } if is_list_item && !m.marker.is_empty() => {
                format!("<ldiv><marker>{}</marker></ldiv>", escape(&m.marker))
            }
            _ if is_list_item => "<ldiv/>".to_string(),
            _ => String::new(),
        };

        let code_label = match &item.kind {
            TreeKind::Code { language, .. } => language.as_deref().and_then(code_lang_label),
            _ => None,
        };
        // A code item is a floating item: its captions ride in its head.
        // …the first fragment's, when the item is a thread.
        let caption = match &item.kind {
            TreeKind::Code { .. } if fragment.is_none_or(|f| f.first) => self.captions(id),
            _ => String::new(),
        };
        // An href applies to all content of its element: a linked run needs
        // its own head unless the enclosing element carries the link, and a
        // host of runs carries one only when all its content shares it.
        let mut href = self.hyperlink(id);
        let parent_group = item.parent.filter(|&p| inline && self.is_inline_group(p));
        if let Some(g) = parent_group {
            if href == self.shared_href(g) {
                href = None;
            }
        }
        let first_group = item
            .children
            .first()
            .copied()
            .filter(|&c| self.is_inline_group(c));
        let runs_href = first_group.and_then(|g| self.shared_href(g));
        let head_href = if first_group.is_some() {
            runs_href
        } else {
            href
        };
        // `_should_skip_location_for_list_item`: an empty located list item
        // whose first child is an inline group leaves the location to it
        // (and, in that branch, the caption out).
        let skip_location =
            is_list_item && text.is_empty() && item.prov.is_some() && first_group.is_some();
        let thread = fragment.map(|f| f.thread);
        let mut res = if skip_location {
            self.head_with(id, code_label, thread, head_href, "", "", false)
        } else {
            // An inline run is located through its host; a fragment by its
            // own box.
            let location = match fragment {
                _ if inline => String::new(),
                Some(f) => self.location(&f.prov),
                None => self.own_location(id),
            };
            self.head_with(
                id, code_label, thread, head_href, &location, &caption, inline,
            )
        };

        let children = &item.children;
        let checkbox = match label {
            "checkbox_selected" => Some("<checkbox class=\"selected\"/>"),
            "checkbox_unselected" => Some("<checkbox class=\"unselected\"/>"),
            _ => None,
        };
        let own = |ser: &Self| -> String {
            let mut t = ser.post_process(&escape(text), formatting);
            if label == "handwritten_text" {
                t = wrap(&t, "handwriting");
            } else if let Some(cb) = checkbox {
                t = format!("{cb}{t}");
            }
            t
        };
        let text_part = match children.first() {
            Some(&first) if self.is_inline_group(first) => {
                let runs = self.serialize(first, false);
                if text.is_empty() {
                    runs
                } else {
                    // The host's own link covers only its own text when the
                    // runs do not all share it.
                    let mut own = own(self);
                    if let (Some(uri), None) = (href, runs_href) {
                        own = wrap(&format!("{}{own}", href_token(uri)), "text");
                    }
                    // Two runs of one inline flow: a plain space between them.
                    [own, runs]
                        .into_iter()
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            }
            Some(_) if text.is_empty() => {
                let mut subs = Vec::new();
                for &c in children {
                    if is_list_item && self.segment_sibling(c) {
                        continue;
                    }
                    subs.push(self.serialize(c, false));
                }
                subs.join(if inline { "" } else { DELIM })
            }
            _ => own(self),
        };
        if inline && href.is_some() && text_part.is_empty() {
            // A linked run whose content is excluded leaves nothing to link.
            return String::new();
        }
        res.push_str(&text_part);

        // An inline run of plain unlinked text is the host's text node,
        // unwrapped.
        let bare_in_inline = inline
            && href.is_none()
            && matches!(
                label,
                "text" | "handwritten_text" | "checkbox_selected" | "checkbox_unselected"
            );
        if let Some(open) = open.filter(|_| !bare_in_inline) {
            let tag = open[1..]
                .split([' ', '>'])
                .next()
                .unwrap_or("text")
                .to_string();
            res = format!("{open}{res}</{tag}>");
        }
        format!("{ldiv}{res}")
    }

    /// docling-core's `post_process` with DocLang's hooks: the formatting
    /// wrappers, then `<rtl>` for a right-to-left text.
    fn post_process(&self, text: &str, formatting: Option<crate::tree::Formatting>) -> String {
        let mut res = text.to_string();
        if let Some(f) = formatting {
            if f.bold {
                res = wrap(&res, "bold");
            }
            if f.italic {
                res = wrap(&res, "italic");
            }
            if f.underline {
                res = wrap(&res, "underline");
            }
            if f.strikethrough {
                res = wrap(&res, "strikethrough");
            }
            match f.script {
                crate::Script::Sub => res = wrap(&res, "subscript"),
                crate::Script::Super => res = wrap(&res, "superscript"),
                crate::Script::Baseline => {}
            }
        }
        rtl(res, text)
    }

    /// `DocLangTableSerializer`: the caption head, then the OTSL grid — a
    /// rich cell's content serialized in place — with the table's footnotes
    /// around it. A table over several boxes is one element per box, a
    /// slice of its grid each (`_table_fragment_bounds`), under a shared
    /// thread id; the captions and the footnotes go with the first.
    fn table(&mut self, id: usize) -> String {
        let tree = self.tree;
        let item = &tree.items[id];
        let TreeKind::Table { table, .. } = &item.kind else {
            unreachable!("table() on a non-table item");
        };
        if item.more_prov.is_empty() {
            let host = self.table_fragment(id, None);
            return self.with_footnotes(id, host);
        }
        let provs: Vec<crate::tree::TreeProv> =
            item.prov.iter().chain(&item.more_prov).cloned().collect();
        let data = crate::json::raw_table_data(table);
        let (rows, cols) = if data.has_cells() {
            data.dims()
        } else {
            (0, 0)
        };
        let n = provs.len();
        // Boxes on one page cut the columns, boxes on several the rows.
        let one_page = provs.iter().all(|p| p.page_no == provs[0].page_no);
        let thread = self.thread_id(id);
        let mut out = String::new();
        for (i, prov) in provs.iter().enumerate() {
            let bounds = if one_page {
                (0, rows, i * cols / n, (i + 1) * cols / n)
            } else {
                (i * rows / n, (i + 1) * rows / n, 0, cols)
            };
            if i > 0 && provs[i - 1].page_no != prov.page_no {
                let (prev, next) = (provs[i - 1].page_no, prov.page_no);
                self.suppressed.insert((prev, next));
                out.push_str(&break_marker(prev, next));
            }
            let slice = TableSlice {
                bounds,
                prov: prov.clone(),
                thread,
                first: i == 0,
            };
            let host = self.table_fragment(id, Some(&slice));
            out.push_str(&if i == 0 {
                self.with_footnotes(id, host)
            } else {
                host
            });
        }
        out
    }

    /// `_serialize_single_table`: the whole table, or one slice of it.
    fn table_fragment(&mut self, id: usize, slice: Option<&TableSlice>) -> String {
        let tree = self.tree;
        let TreeKind::Table {
            table, rich_cells, ..
        } = &tree.items[id].kind
        else {
            unreachable!("table() on a non-table item");
        };
        let rich: HashMap<(usize, usize), usize> =
            rich_cells.iter().map(|&(r, c, g)| ((r, c), g)).collect();
        let caption = if slice.is_none_or(|s| s.first) {
            self.captions(id)
        } else {
            String::new()
        };
        let otsl = self.otsl(table, &rich, slice.map(|s| s.bounds));
        let head = match slice {
            None => self.head(id, None, self.hyperlink(id), &caption, false),
            Some(s) => self.head_with(
                id,
                None,
                Some(s.thread),
                self.hyperlink(id),
                &self.location(&s.prov),
                &caption,
                false,
            ),
        };
        // A table of contents (docling's `document_index` label) is an
        // `<index>`.
        let tag = if table.document_index {
            "index"
        } else {
            "table"
        };
        wrap(&format!("{head}{otsl}"), tag)
    }

    /// `_emit_otsl` without cell locations: the grid's OTSL tokens, a rich
    /// cell's content serialized in place.
    fn otsl(
        &mut self,
        table: &crate::Table,
        rich: &HashMap<(usize, usize), usize>,
        bounds: Option<(usize, usize, usize, usize)>,
    ) -> String {
        let data = crate::json::raw_table_data(table);
        let mut otsl = String::new();
        if data.has_cells() {
            let (rows, cols) = data.dims();
            // A fragment's slice of the grid (`row_start..row_end`,
            // `col_start..col_end`); the whole grid otherwise.
            let (row_start, row_end, col_start, col_end) = bounds.unwrap_or((0, rows, 0, cols));
            for i in row_start..row_end.min(rows) {
                for j in col_start..col_end.min(cols) {
                    let cell = data.at(i, j);
                    let (r0, c0) = (cell.start_row, cell.start_col);
                    if r0 != i || c0 != j {
                        // A spanned slot: its content went out at the origin.
                        otsl.push_str(match (r0 != i, c0 != j) {
                            (true, true) => "<xcel/>",
                            (true, false) => "<ucel/>",
                            _ => "<lcel/>",
                        });
                        continue;
                    }
                    let rich_group = rich.get(&(i, j)).copied();
                    let content = match rich_group {
                        Some(g) => self.serialize(g, false).trim().to_string(),
                        None => cell.text.trim().to_string(),
                    };
                    // `_otsl_origin_token_for_slice`: a cell opening a
                    // later slice of columns reads as a continuation.
                    let cont_left = j == col_start && col_start > 0;
                    let cont_up = r0 < row_start && i == row_start;
                    let token = match (cell.column_header, cell.row_header) {
                        _ if cont_left && cont_up => "xcel",
                        _ if cont_up => "ucel",
                        _ if cont_left => "lcel",
                        (true, true) => "corn",
                        _ if content.is_empty() => "ecel",
                        (true, false) => "ched",
                        (false, true) => "rhed",
                        _ if cell.row_section => "srow",
                        _ => "fcel",
                    };
                    otsl.push_str(&format!("<{token}/>"));
                    if !content.is_empty() && token != "ecel" {
                        otsl.push_str(&match rich_group {
                            Some(_) => content,
                            // docling-core#1087: a plain cell's text goes
                            // through `post_process` — `<rtl>` when
                            // right-to-left; a rich cell's items carry theirs.
                            None => rtl(escape(&content), &content),
                        });
                    }
                }
                otsl.push_str("<nl/>");
            }
        }
        otsl
    }

    /// `DocLangPictureSerializer`: the head (the classification's label,
    /// the captions, the description), then the body — the `<src>`, a
    /// chart's `<tabular>`, the picture's own children.
    fn picture(&mut self, id: usize) -> String {
        let tree = self.tree;
        let caption = self.captions(id);
        let mut body = String::new();
        if let TreeKind::Picture {
            image: Some(img), ..
        } = &tree.items[id].kind
        {
            if let Some(uri) = self.image_uri(id, img) {
                body.push_str(&format!("<src uri=\"{}\"/>", escape_attr(&uri)));
            }
        }
        // A chart's data grid follows the `<src>` as its `<tabular>` (the
        // picture then `class="chart"`) — for a picture classified as a
        // chart only; any other keeps it out (`tabular_chart` is never a
        // `<custom>` field).
        let chart = match &tree.items[id].kind {
            TreeKind::Picture {
                chart: Some(t),
                classification: Some(c),
                ..
            } if is_chart_class(c) => Some(t),
            _ => None,
        };
        if let Some(t) = chart {
            let otsl = self.otsl(t, &HashMap::new(), None);
            if !otsl.is_empty() {
                body.push_str(&wrap(&otsl, "tabular"));
            }
        }
        let caps = captions_of(&tree.items[id].kind);
        for &c in &tree.items[id].children {
            if caps.contains(&c) {
                continue;
            }
            body.push_str(&self.serialize(c, false));
        }
        // The classification is the head's `<label>` (AUTO label mode: not
        // when `undefined`); a description follows the captions.
        // …or the classifier's main prediction (`get_main_prediction`: the
        // most confident, the first of equals).
        let main = tree.items[id]
            .classes
            .iter()
            .fold(None::<&crate::PictureClass>, |best, c| match best {
                Some(b) if b.confidence >= c.confidence => Some(b),
                _ => Some(c),
            })
            .map(|c| c.class_name.as_str())
            .filter(|c| *c != "undefined");
        let (label, mut caption) = (picture_label(&tree.items[id].kind).or(main), caption);
        if let TreeKind::Picture {
            description: Some(d),
            ..
        } = &tree.items[id].kind
        {
            caption.push_str(&wrap(&escape(&d.text), "description"));
        }
        let head = self.head(id, label, self.hyperlink(id), &caption, false);
        let open = if body.contains("<tabular>") && chart.is_some() {
            "<picture class=\"chart\">"
        } else {
            "<picture>"
        };
        format!("{open}{head}{body}</picture>")
    }
}

impl<'t> Ser<'t> {
    /// `_image_src_uri` for the image of item `id` (a picture, a frame, a
    /// track's cover). `REFERENCED` names the asset `_with_pictures_refs`
    /// saved — body pictures only: any other keeps the data URI
    /// `ImageRef.from_pil` gave it, which both modes write as is;
    /// `EMBEDDED` inlines it.
    fn image_uri(&mut self, id: usize, img: &crate::PictureImage) -> Option<String> {
        let embedded = || Some(crate::pixel_digest::docling_data_uri(img).1);
        match self.pictures {
            Pictures::Placeholder => None,
            Pictures::Embedded => embedded(),
            Pictures::Referenced { .. } if !self.pic_index.contains_key(&id) => embedded(),
            Pictures::Referenced { .. } => self.pic_index.get(&id).copied().map(|idx| {
                let path = format!(
                    "assets/image_{idx:06}_{}.png",
                    self.digests.digest(&img.data)
                );
                if self.assets.is_some() {
                    let bytes = self.digests.take_png(&img.data);
                    if let Some(assets) = self.assets.as_mut() {
                        assets.push((path.clone(), bytes));
                    }
                }
                path
            }),
        }
    }

    /// `_is_timed_unit`: a text or picture with a `TrackSource`, or an
    /// inline group whose runs all are timed texts.
    fn is_timed_unit(&self, id: usize) -> bool {
        let it = &self.tree.items[id];
        match &it.kind {
            TreeKind::Group { label, .. } if label == "inline" => {
                !it.children.is_empty()
                    && it.children.iter().all(|&c| {
                        let run = &self.tree.items[c];
                        matches!(run.kind, TreeKind::Text { .. } | TreeKind::Code { .. })
                            && run.source.is_some()
                    })
            }
            TreeKind::Text { .. } | TreeKind::Code { .. } | TreeKind::Picture { .. } => {
                it.source.is_some()
            }
            _ => false,
        }
    }

    /// `_implicit_track`: the run of timed siblings that starts at `id` —
    /// any other item ends it, and it stays within `id`'s parent.
    fn implicit_track(&self, id: usize) -> Vec<usize> {
        let siblings = match self.tree.items[id].parent {
            Some(p) => &self.tree.items[p].children,
            None => &self.tree.body,
        };
        let start = siblings.iter().position(|&s| s == id).unwrap_or(0);
        siblings[start..]
            .iter()
            .copied()
            .filter(|&s| !self.tree.items[s].deleted)
            .take_while(|&s| self.is_timed_unit(s))
            .collect()
    }

    /// `_track_turns`: a timed text's turn (a formatted one — empty text
    /// over an inline group — takes its runs' text), or an inline group's
    /// runs merged while the time and voice stay the same. Formatting is
    /// not kept.
    fn track_turns(&self, id: usize) -> Vec<(u64, u64, TrackCue<usize>)> {
        let tree = self.tree;
        let turn = |text: String, t: &crate::tree::TreeTrack| {
            (
                track_msecs(t.start_time),
                track_msecs(t.end_time),
                TrackCue::Turn(TrackTurn {
                    text,
                    voice: t.voice.clone(),
                }),
            )
        };
        let it = &tree.items[id];
        if let (TreeKind::Text { text, .. } | TreeKind::Code { text, .. }, Some(src)) =
            (&it.kind, &it.source)
        {
            let text = if text.is_empty() {
                it.children
                    .iter()
                    .filter(|&&g| {
                        matches!(&tree.items[g].kind, TreeKind::Group { label, .. } if label == "inline")
                    })
                    .flat_map(|&g| tree.items[g].children.iter())
                    .filter_map(|&r| match &tree.items[r].kind {
                        TreeKind::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect()
            } else {
                text.clone()
            };
            return vec![turn(text, src)];
        }
        let mut turns: Vec<(String, &crate::tree::TreeTrack)> = Vec::new();
        for &r in &it.children {
            let run = &tree.items[r];
            let (TreeKind::Text { text, .. } | TreeKind::Code { text, .. }, Some(src)) =
                (&run.kind, &run.source)
            else {
                continue;
            };
            match turns.last_mut() {
                Some((t, last))
                    if (last.start_time, last.end_time, &last.voice)
                        == (src.start_time, src.end_time, &src.voice) =>
                {
                    t.push_str(text)
                }
                _ => turns.push((text.clone(), src)),
            }
        }
        turns.into_iter().map(|(t, src)| turn(t, src)).collect()
    }

    /// `_serialize_track_cues`: the cue blocks of `items` — a track's
    /// children, or an implicit track's run. The track writes its cues
    /// itself, so everything under them is visited; a child that is no
    /// cue is left out (upstream warns).
    fn track_cues(&mut self, items: &[usize]) -> String {
        let tree = self.tree;
        let mut cues = Vec::new();
        for &id in items {
            let mut sub = Vec::new();
            sub_tree(tree, id, &mut sub);
            for s in sub {
                self.visited[s] = true;
            }
            if !self.is_timed_unit(id) {
                crate::debug_log!(
                    "doclang: track item {id} is not a text or picture with a track source, \
                     so it is not serialized"
                );
                continue;
            }
            match (&tree.items[id].kind, &tree.items[id].source) {
                (TreeKind::Picture { .. }, Some(src)) => cues.push((
                    track_msecs(src.start_time),
                    track_msecs(src.end_time),
                    TrackCue::Frame(id),
                )),
                _ => cues.extend(self.track_turns(id)),
            }
        }
        track_cues_markup(cues, |frame| self.frame(frame))
    }

    /// A `<frame>`'s inside: the picture's element head (layer, captions,
    /// description), then its `<src>`.
    fn frame(&mut self, id: usize) -> String {
        let mut caption = self.captions(id);
        let tree = self.tree;
        if let TreeKind::Picture {
            description: Some(d),
            ..
        } = &tree.items[id].kind
        {
            caption.push_str(&wrap(&escape(&d.text), "description"));
        }
        let mut s = self.head(id, None, None, &caption, false);
        if let TreeKind::Picture {
            image: Some(img), ..
        } = &tree.items[id].kind
        {
            if let Some(uri) = self.image_uri(id, img) {
                s.push_str(&format!("<src uri=\"{}\"/>", escape_attr(&uri)));
            }
        }
        s
    }

    /// `_serialize_track`: `<track>` — the element head (layer, captions),
    /// the `<cover>`, then a cue block per time; an empty one is still
    /// written (`suppress_empty_elements` is off by default).
    fn track(&mut self, id: usize) -> String {
        let tree = self.tree;
        self.tracks += 1;
        if let (Some(assets), TreeKind::Track { audio, video, .. }) =
            (self.assets.as_mut(), &tree.items[id].kind)
        {
            assets.extend(crate::doclang::track_media_assets(
                self.tracks,
                [audio.as_ref(), video.as_ref()],
            ));
        }
        let caption = self.captions(id);
        let mut inner = self.head(id, None, None, &caption, false);
        if let TreeKind::Track {
            image: Some(img), ..
        } = &tree.items[id].kind
        {
            if let Some(uri) = self.image_uri(id, img) {
                inner.push_str(&wrap(
                    &format!("<src uri=\"{}\"/>", escape_attr(&uri)),
                    "cover",
                ));
            }
        }
        let caps = captions_of(&tree.items[id].kind);
        let items: Vec<usize> = tree.items[id]
            .children
            .iter()
            .copied()
            .filter(|c| !caps.contains(c) && !tree.items[*c].deleted)
            .collect();
        inner.push_str(&self.track_cues(&items));
        wrap(&inner, "track")
    }
}

/// `iterate_items(root=id, with_groups=True, traverse_pictures=True)`:
/// everything under `id`, itself included.
fn sub_tree(tree: &ItemTree, id: usize, out: &mut Vec<usize>) {
    out.push(id);
    for &c in &tree.items[id].children {
        sub_tree(tree, c, out);
    }
}

/// `_picture_is_chart`: the main prediction is one of docling's chart classes.
fn is_chart_class(class: &str) -> bool {
    matches!(
        class,
        "pie_chart"
            | "bar_chart"
            | "stacked_bar_chart"
            | "line_chart"
            | "flow_chart"
            | "scatter_chart"
            | "heatmap"
    )
}

/// `_picture_classification_label_value` under the AUTO label mode: the
/// main prediction's class (`_picture_classification_label_to_doclang` maps
/// `other` to DocLang's `other`, i.e. keeps it), none for `undefined`.
fn picture_label(kind: &TreeKind) -> Option<&str> {
    match kind {
        TreeKind::Picture {
            classification: Some(c),
            ..
        } => Some(c.as_str()).filter(|c| *c != "undefined"),
        _ => None,
    }
}

fn is_list_label(label: &str) -> bool {
    matches!(label, "list" | "ordered_list")
}

/// A float's footnotes: a table's own list, a picture's or code item's
/// [`crate::tree::TreeItem::footnotes`].
fn footnotes_of(item: &crate::tree::TreeItem) -> Vec<usize> {
    match &item.kind {
        TreeKind::Table { footnotes, .. } => footnotes.clone(),
        TreeKind::Picture { .. } | TreeKind::Code { .. } => item.footnotes.clone(),
        _ => Vec::new(),
    }
}

fn captions_of(kind: &TreeKind) -> &[usize] {
    match kind {
        TreeKind::Table { captions, .. }
        | TreeKind::Picture { captions, .. }
        | TreeKind::Code { captions, .. }
        | TreeKind::Track { captions, .. } => captions,
        _ => &[],
    }
}

/// `_create_href_token`: `<href uri="…"/>` in an element head.
fn href_token(uri: &str) -> String {
    format!("<href uri=\"{}\"/>", escape_attr(uri))
}

fn layer_token(layer: ContentLayer) -> String {
    format!(
        "<layer value=\"{}\"/>",
        crate::doclang_xml::layer_value(layer)
    )
}

/// docling's `iterate_items` walk from `id` (itself first), a picture's
/// children other than its captions left out (`traverse_pictures=False`).
fn pre_order(tree: &ItemTree, id: usize, out: &mut Vec<usize>) {
    let item = &tree.items[id];
    if item.deleted {
        return;
    }
    out.push(id);
    let caps = match &item.kind {
        TreeKind::Picture { captions, .. } => Some(captions),
        _ => None,
    };
    for &c in &item.children {
        if caps.is_some_and(|caps| !caps.contains(&c)) {
            continue;
        }
        pre_order(tree, c, out);
    }
}

/// docling-core's `serialize_rtl` hook of `post_process`: `markup` (the
/// escaped, formatted `text`) wrapped in `<rtl>` when `text` reads right to
/// left.
fn rtl(markup: String, text: &str) -> String {
    if is_rtl(text) {
        wrap(&markup, "rtl")
    } else {
        markup
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(label: &str, text: &str) -> TreeKind {
        TreeKind::Text {
            label: label.into(),
            text: text.into(),
            orig: None,
            formatting: None,
            hyperlink: None,
            level: None,
            list: (label == "list_item").then(Default::default),
        }
    }

    fn group(label: &str) -> TreeKind {
        TreeKind::Group {
            label: label.into(),
            name: "group".into(),
        }
    }

    /// The item tree's shapes the flat nodes lose (#884): a CDATA list item
    /// ends its line at the list's indent, a caption's inline formula is an
    /// element, a footnote keeps its label, a LaTeX `*` stays text — the
    /// string docling-core 2.106's `export_to_doclang()` writes for the same
    /// document.
    #[test]
    fn tree_shapes_follow_docling_core() {
        let mut t = ItemTree {
            inline_whitespace: true,
            ..Default::default()
        };
        let list = t.add(None, None, group("list"));
        t.add(Some(list), None, text("list_item", "\"C\" cell"));
        t.add(Some(list), None, text("list_item", "plain"));
        let pic = t.add(
            None,
            None,
            TreeKind::Picture {
                captions: Vec::new(),
                image: None,
                classification: None,
                extra_classes: Vec::new(),
                description: None,
                confidence: None,
                chart: None,
                dpi: None,
            },
        );
        let cap = t.add(None, None, text("caption", ""));
        let runs = t.add(Some(cap), None, group("inline"));
        t.add(Some(runs), None, text("text", "size "));
        t.add(Some(runs), None, text("formula", "k"));
        if let TreeKind::Picture { captions, .. } = &mut t.items[pic].kind {
            captions.push(cap);
        }
        t.add(None, None, text("footnote", "A note."));
        t.add(None, None, text("text", "Zhang* and Liu*"));
        let (xml, _) = export(&t, &[], Pictures::Placeholder).expect("covered tree");
        assert_eq!(
            xml,
            "<doclang version=\"0.10\">\n  <list>\n    <ldiv/>\n    <![CDATA[\"C\" cell]]>\n    \
             <ldiv/>\n    plain\n  </list>\n  <picture>\n    <caption>size <formula>k</formula></caption>\n  \
             </picture>\n  <footnote>A note.</footnote>\n  <text>Zhang* and Liu*</text>\n</doclang>"
        );
    }

    /// A located item is outside the port: the caller falls back to the nodes.
    #[test]
    fn uncovered_tree_falls_back() {
        let mut t = ItemTree::default();
        let id = t.add(None, None, text("text", "x"));
        t.items[id].prov = Some(crate::tree::TreeProv {
            page_no: 1,
            bbox: [0.0, 0.0, 1.0, 1.0],
            bottom_left: false,
            charspan: [0, 1],
        });
        assert!(export(&t, &[], Pictures::Placeholder).is_none());
    }

    #[test]
    fn escape_matches_docling_core() {
        assert_eq!(escape("a"), "a");
        assert_eq!(escape("a & b"), "<![CDATA[a & b]]>");
        assert_eq!(escape(" a"), "<content> a</content>");
        assert_eq!(escape("x]]>y"), "<![CDATA[x]]]]><![CDATA[>y]]>");
        assert_eq!(escape("a\u{1}"), "a[U+0001]");
    }
}
