//! Document chunking for RAG pipelines — the Rust port of docling-core's
//! `docling_core.transforms.chunker`.
//!
//! Two chunkers, matching docling's semantics output-for-output:
//!
//! * [`HierarchicalChunker`] walks the document tree and yields one chunk per
//!   top-level item (paragraph, whole list, table, picture caption, …), each
//!   carrying the heading path it sits under. Tables are serialized in
//!   docling's *triplet* form (`row, column = value`) by default, or as
//!   Markdown tables ([`TableFormat::Markdown`], docling's
//!   `MarkdownTableSerializer`, #1269); pictures contribute their captions.
//! * [`HybridChunker`] refines the hierarchical chunks with a tokenizer:
//!   oversized chunks are split (at item boundaries first, then within the
//!   text by docling's `semchunk` algorithm), and undersized neighbours that
//!   share the same headings are merged back together.
//!
//! [`contextualize`] renders a chunk to the string an embedding model should
//! see: the heading path plus the chunk text.
//!
//! Anything tokenizer-related is abstracted behind [`ChunkTokenizer`]; a
//! HuggingFace `tokenizers` implementation ships behind the `chunking` cargo
//! feature as [`HuggingFaceTokenizer`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::document::{DoclingDocument, Node, Table};

mod markdown_table;

/// How a chunk prints a table — the table serializer docling's
/// `ChunkingDocSerializer` is given (docling-serve's
/// `chunking_use_markdown_tables`, #1269).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableFormat {
    /// `TripletTableSerializer`: `row, column = value` sentences — docling's
    /// default, what embedders read best.
    #[default]
    Triplet,
    /// `MarkdownTableSerializer`: the table as the Markdown export prints it
    /// (a padded GitHub pipe table), so a chunk keeps the rows and columns.
    /// [`HybridChunker`] splits an oversized one repeating the header row on
    /// every piece, and cuts a table too wide for that by columns.
    Markdown,
}

impl TableFormat {
    /// docling's `use_markdown_tables` flag.
    pub fn from_markdown_flag(markdown: bool) -> Self {
        if markdown {
            Self::Markdown
        } else {
            Self::Triplet
        }
    }
}

/// What kind of document item a [`ChunkItem`] points at — only what the
/// hybrid splitting logic needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChunkItemKind {
    /// A text-ish item (paragraph, list item, code, formula, caption, …).
    Text,
    /// A table item (single-item oversized chunks re-split per line, repeating
    /// docling's header handling).
    Table,
    /// A picture item.
    Picture,
}

/// One document item contributing to a chunk — the analogue of an entry in
/// docling's `DocMeta.doc_items`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkItem {
    /// The item's ref in [`DoclingDocument::export_to_json`] output
    /// (`#/texts/12`, `#/tables/0`, `#/pictures/1`, …).
    pub self_ref: String,
    pub kind: ChunkItemKind,
    /// The item serialized *standalone* (docling re-serializes individual
    /// items when splitting an oversized multi-item chunk — e.g. a nested
    /// list item flattens to `- text` with no indentation). Stored as
    /// `Arc<str>` so splitting an oversized item across many chunks shares
    /// one allocation instead of deep-copying it into every chunk.
    pub text: Arc<str>,
}

/// One chunk — the analogue of docling's `DocChunk` (text + `DocMeta`).
#[derive(Debug, Clone, PartialEq)]
pub struct DocChunk {
    /// The chunk body (markdown-flavoured, unescaped — same text docling puts
    /// in `DocChunk.text`).
    pub text: String,
    /// The heading path above this chunk, outermost first (`DocMeta.headings`;
    /// `None` when the chunk sits above any heading).
    pub headings: Option<Vec<String>>,
    /// The document items the chunk was built from (`DocMeta.doc_items`).
    pub doc_items: Vec<ChunkItem>,
}

/// Render a chunk for embedding: the heading path, then the text, joined with
/// newlines — docling's `BaseChunker.contextualize()`.
pub fn contextualize(chunk: &DocChunk) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(h) = &chunk.headings {
        parts.extend(h.iter().map(String::as_str));
    }
    parts.push(&chunk.text);
    parts.join("\n")
}

// ---------------------------------------------------------------------------
// Hierarchical chunker
// ---------------------------------------------------------------------------

/// Structure-driven chunker: one chunk per document item, lists and inline
/// groups kept whole, heading path tracked as metadata — docling-core's
/// `HierarchicalChunker` with default parameters.
#[derive(Debug, Clone, Default)]
pub struct HierarchicalChunker;

impl HierarchicalChunker {
    /// Chunk the document.
    pub fn chunk(&self, doc: &DoclingDocument) -> Vec<DocChunk> {
        let mut chunks = Vec::new();
        self.chunk_with(doc, &mut |c| {
            chunks.push(c);
            true
        });
        chunks
    }

    /// Stream the chunks: `sink` is called with each chunk as the document
    /// walk produces it, so a consumer can process (embed, forward) chunks
    /// without materializing the whole `Vec` first. A `false` return from
    /// `sink` cancels the walk. [`Self::chunk`] is this with a collecting
    /// sink — the chunks and their order are identical.
    ///
    /// Each chunk's [`ChunkItem::self_ref`] is the item's ref in the
    /// document's [JSON export](DoclingDocument::export_to_json_value)
    /// (#1041): the walk numbers the flat nodes, which is the JSON's
    /// numbering only for a document without an item tree, so the refs are
    /// mapped onto the export's items ([`RefMapper`]).
    pub fn chunk_with(&self, doc: &DoclingDocument, sink: &mut dyn FnMut(DocChunk) -> bool) {
        self.chunk_with_format(doc, TableFormat::Triplet, sink);
    }

    /// [`Self::chunk`] with the tables printed as `tables` says (#1269) —
    /// docling's `HierarchicalChunker` over a `ChunkingDocSerializer` given
    /// that table serializer.
    pub fn chunk_as(&self, doc: &DoclingDocument, tables: TableFormat) -> Vec<DocChunk> {
        let mut chunks = Vec::new();
        self.chunk_with_format(doc, tables, &mut |c| {
            chunks.push(c);
            true
        });
        chunks
    }

    /// [`Self::chunk_with`] with the tables printed as `tables` says.
    pub fn chunk_with_format(
        &self,
        doc: &DoclingDocument,
        tables: TableFormat,
        sink: &mut dyn FnMut(DocChunk) -> bool,
    ) {
        let mut mapper = RefMapper::new(&doc.export_to_json_value(), own_refs(doc));
        Self::walk_nodes(doc, tables, &mut |c| sink(mapper.remap(c)));
    }

    /// The walk itself, its refs in the flat nodes' numbering — what
    /// [`HybridChunker`] splits and merges before the refs are mapped.
    fn walk_nodes(
        doc: &DoclingDocument,
        tables: TableFormat,
        sink: &mut dyn FnMut(DocChunk) -> bool,
    ) {
        // The Markdown-fallback marks (#1205) are the Markdown export's alone.
        let strip = crate::fallback::any_marks();
        let mut sink = |mut c: DocChunk| {
            if strip {
                c.text = crate::fallback::strip_owned(std::mem::take(&mut c.text));
                for h in c.headings.iter_mut().flatten() {
                    *h = crate::fallback::strip_owned(std::mem::take(h));
                }
                for it in &mut c.doc_items {
                    if let std::borrow::Cow::Owned(s) = crate::fallback::strip(&it.text) {
                        it.text = Arc::from(s);
                    }
                }
            }
            sink(c)
        };
        let mut w = Walker {
            tables,
            alloc: Alloc::default(),
            headings: BTreeMap::new(),
            stopped: false,
            sink: &mut sink,
        };
        // A run at a time (#1448): owed nodes are chunked as they are
        // lowered.
        doc.for_each_node_run(&mut |run| w.walk(run));
    }
}

/// Maps the walk's chunk items onto the document's JSON export — a port of
/// `docling_rs.chunking._RefMapper`, which the Python binding has applied to
/// the caller's document since #1012.
///
/// The walk numbers the flat nodes the way the JSON export numbers a
/// document *without* an item tree; a backend's tree (HTML, DOCX, ODF, JATS,
/// LaTeX, …) is numbered by its own structure — a furniture title first, an
/// inline paragraph as several runs, empty items kept — so the refs drift
/// (#1041: on the corpus half of the text refs pointed at another item). The
/// items still arrive in (nearly) reading order with their kind and Markdown
/// text, so each is matched against the export's items walked in the same
/// order (the `body` tree, pictures and tables not descended): a table or
/// picture to the next untaken one of its kind, a text to an item it renders
/// exactly (`Section 2` for `[Section 2](#s2)`, `x` for `- x`), else by
/// containment close to the last match — an inline paragraph the walk
/// reports as one item then maps to the run of items it contains. Candidates
/// lie in a window around the last match, so an item emitted out of tree
/// order (a caption next to its float) neither strands the rest nor goes
/// unmatched; an item repeated across the chunks it is split into maps to
/// the same items again. An item that matches nothing is left out rather
/// than pointed at the wrong item.
///
/// A document *without* an item tree is exported from the very nodes the
/// walk numbers, so there the walk's own ref is taken first whenever the
/// export's item under it agrees — same kind, and for a text one the walk's
/// text renders or is a piece of (#1400). The search is only the fallback
/// there: a PDF that repeats its captions, footnotes and table layout on
/// every page gives it identical candidates a page apart, and one piece
/// matched to the next page's copy pulled every later match a page ahead,
/// until the real items fell out of the window and chunks lost their
/// `doc_items`.
struct RefMapper {
    /// The export's items in reading order: `(ref, kind, normalized text)`.
    order: Vec<(String, ChunkItemKind, String)>,
    /// Per item, a list item's marker and text as its Markdown prints them
    /// (`甲. 甲项`), the marker being a field of its own in the JSON.
    marked: Vec<Option<String>>,
    taken: Vec<bool>,
    /// The earliest untaken item.
    low: usize,
    /// One past the latest match.
    last: usize,
    /// Ref → position in `order`, when the walk's refs are the export's
    /// numbering (no item tree) and are tried first.
    own: Option<std::collections::HashMap<String, usize>>,
    /// Single-slot cache for consecutive `own_ref` hits on split text items,
    /// avoiding storing a copy of every text item in `seen` on tree-less docs.
    last_own_text: Option<(String, Arc<str>, usize)>,
    seen: SeenRefs,
}

type SeenByText = HashMap<Arc<str>, Vec<usize>>;

/// Cached `RefMapper` resolutions, split by `ChunkItemKind` and nested by
/// `(self_ref, text_key)` so lookups borrow `&str` without cloning keys.
#[derive(Default)]
struct SeenRefs {
    by_kind: [HashMap<String, SeenByText>; 3],
}

impl SeenRefs {
    fn kind_index(kind: ChunkItemKind) -> usize {
        match kind {
            ChunkItemKind::Text => 0,
            ChunkItemKind::Table => 1,
            ChunkItemKind::Picture => 2,
        }
    }

    fn get(&self, kind: ChunkItemKind, self_ref: &str, text_key: &str) -> Option<&[usize]> {
        self.by_kind[Self::kind_index(kind)]
            .get(self_ref)
            .and_then(|m| m.get(text_key))
            .map(Vec::as_slice)
    }

    fn insert(
        &mut self,
        kind: ChunkItemKind,
        self_ref: String,
        text_key: Arc<str>,
        runs: Vec<usize>,
    ) {
        self.by_kind[Self::kind_index(kind)]
            .entry(self_ref)
            .or_default()
            .insert(text_key, runs);
    }
}

/// Whether the chunkers' walk numbers the items as the JSON export does: a
/// document without an item tree, written item for node. Not one exported in
/// docling's structure ([`DoclingDocument::item_structure`], #1448), whose
/// runs are items of their own — there the search places each chunk.
fn own_refs(doc: &DoclingDocument) -> bool {
    doc.tree.is_none() && !doc.item_structure
}

impl RefMapper {
    const WINDOW: usize = 64;
    const NEAR: usize = 16;
    const MIN_CONTAINED: usize = 4;

    /// `own_refs`: the walk numbers the nodes the export was written from
    /// (no item tree), so its refs are tried before the search.
    fn new(doc: &serde_json::Value, own_refs: bool) -> Self {
        use serde_json::Value;
        let mut index: std::collections::HashMap<&str, &Value> = std::collections::HashMap::new();
        for key in [
            "texts",
            "tables",
            "pictures",
            "groups",
            "field_regions",
            "field_items",
            "key_value_items",
            "form_items",
        ] {
            for it in doc.get(key).and_then(Value::as_array).into_iter().flatten() {
                if let Some(r) = it.get("self_ref").and_then(Value::as_str) {
                    index.insert(r, it);
                }
            }
        }
        let children = |v: &Value| -> Vec<String> {
            v.get("children")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| c.get("$ref").or_else(|| c.get("cref")))
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        };
        let mut order = Vec::new();
        let mut marked: Vec<Option<String>> = Vec::new();
        let mut stack: Vec<std::vec::IntoIter<String>> = doc
            .get("body")
            .map(|b| vec![children(b).into_iter()])
            .unwrap_or_default();
        // A crafted document can list an item twice or cyclically: each is
        // walked once.
        let mut visited = std::collections::HashSet::new();
        while let Some(top) = stack.last_mut() {
            let Some(r) = top.next() else {
                stack.pop();
                continue;
            };
            let Some(it) = index.get(r.as_str()).copied() else {
                continue;
            };
            if !visited.insert(r.clone()) {
                continue;
            }
            let text_of = |it: &Value| norm(it.get("text").and_then(Value::as_str).unwrap_or(""));
            if r.starts_with("#/texts/") {
                let marker = it.get("marker").and_then(Value::as_str).unwrap_or("");
                while marked.len() < order.len() {
                    marked.push(None);
                }
                marked
                    .push((!marker.is_empty()).then(|| norm(&format!("{marker} {}", text_of(it)))));
                order.push((r, ChunkItemKind::Text, text_of(it)));
            } else if r.starts_with("#/tables/") || r.starts_with("#/pictures/") {
                // A float is not descended, but its captions and footnotes are
                // chunked with it — wherever they hang (a PDF caption is the
                // float's child, a declarative one the body's).
                let refs = |key: &str| -> Vec<String> {
                    it.get(key)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c.get("$ref").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect()
                };
                let mut sat = |order: &mut Vec<(String, ChunkItemKind, String)>, key: &str| {
                    for c in refs(key) {
                        if let Some(t) = index.get(c.as_str()) {
                            if visited.insert(c.clone()) {
                                order.push((c, ChunkItemKind::Text, text_of(t)));
                            }
                        }
                    }
                };
                sat(&mut order, "captions");
                let kind = if r.starts_with("#/tables/") {
                    ChunkItemKind::Table
                } else {
                    ChunkItemKind::Picture
                };
                order.push((r, kind, String::new()));
                sat(&mut order, "footnotes");
                continue;
            }
            stack.push(children(it).into_iter());
        }
        let n = order.len();
        marked.resize(n, None);
        let own = own_refs.then(|| {
            order
                .iter()
                .enumerate()
                .map(|(i, (r, _, _))| (r.clone(), i))
                .collect()
        });
        RefMapper {
            order,
            marked,
            taken: vec![false; n],
            low: 0,
            last: 0,
            own,
            last_own_text: None,
            seen: SeenRefs::default(),
        }
    }

    /// The walk's own ref, when the export's item under it is what the walk
    /// emitted: the same kind and, for a text, the text it renders or one
    /// the walk's piece was split off (#1400). A table or picture has no
    /// text to compare; with the numbering shared its ref is the item.
    fn own_ref(&self, item: &ChunkItem, text: &str) -> Option<usize> {
        let i = *self.own.as_ref()?.get(item.self_ref.as_str())?;
        if self.order[i].1 != item.kind {
            return None;
        }
        if item.kind != ChunkItemKind::Text {
            return Some(i);
        }
        let plain = plain(text);
        let t = &self.order[i].2;
        let agrees = self.matches(i, text, &plain)
            || (!plain.is_empty() && t.contains(plain.as_str()))
            || (!text.is_empty() && t.contains(text));
        agrees.then_some(i)
    }

    /// Untaken items of `kind` in `[lo, hi)`, nearest-first: forward from
    /// the last match, then backward.
    fn near(&self, lo: usize, hi: usize, used: &[usize], kind: ChunkItemKind) -> Vec<usize> {
        let last = self.last.max(lo).min(hi);
        (last..hi)
            .chain((lo..last).rev())
            .filter(|&i| !self.taken[i] && !used.contains(&i) && self.order[i].1 == kind)
            .collect()
    }

    fn find(
        &self,
        (lo, hi): (usize, usize),
        used: &[usize],
        kind: ChunkItemKind,
        text: &str,
    ) -> Option<usize> {
        if kind != ChunkItemKind::Text {
            return self.near(lo, hi, used, kind).first().copied();
        }
        let plain = plain(text);
        if let Some(i) = self
            .near(lo, hi, used, kind)
            .into_iter()
            .find(|&i| self.matches(i, text, &plain))
        {
            return Some(i);
        }
        // Containment only close to the last match and for texts long enough
        // to mean something: a short one ("duck", ")") is contained in many
        // renderings and would pull the mapping out of step.
        let near_lo = lo.max(self.last.saturating_sub(Self::NEAR));
        let near_hi = hi.min(self.last + Self::NEAR);
        if near_lo >= near_hi {
            return None;
        }
        self.near(near_lo, near_hi, used, kind)
            .into_iter()
            .find(|&i| {
                let t = &self.order[i].2;
                t.chars().count() >= Self::MIN_CONTAINED && text.contains(t.as_str())
            })
    }

    /// Whether item `i` is what `text` (or its plain form) renders exactly.
    fn matches(&self, i: usize, text: &str, plain: &str) -> bool {
        let t = &self.order[i].2;
        t == text || t == plain || self.marked[i].as_deref().is_some_and(|m| m == plain)
    }

    /// Past the window, forward from the last match: an item matched
    /// exactly, or a long one the rendering contains — what is left when the
    /// walk skipped more of the export than the window spans (a large
    /// region it does not chunk). Short texts never match this far.
    /// `contained`: the containment pass instead of the exact one.
    fn find_far(
        &self,
        used: &[usize],
        kind: ChunkItemKind,
        text: &str,
        contained: bool,
    ) -> Option<usize> {
        const FAR_CONTAINED: usize = 16;
        // Bounded, so a document whose walk emits many items the export
        // lacks stays linear.
        const FAR: usize = 4096;
        if kind != ChunkItemKind::Text || text.chars().count() < FAR_CONTAINED {
            return None;
        }
        let plain = plain(text);
        let free = |i: &usize| !self.taken[*i] && !used.contains(i) && self.order[*i].1 == kind;
        let end = self.order.len().min(self.last + FAR);
        let far = || (self.last..end).filter(free);
        if !contained {
            return far().find(|&i| self.matches(i, text, &plain));
        }
        far().find(|&i| {
            let t = &self.order[i].2;
            t.chars().count() >= FAR_CONTAINED && text.contains(t.as_str())
        })
    }

    /// A text the walk split off one of the export's items (a paragraph cut
    /// at what its inline parser took for markup): the item that contains
    /// it — the latest match first, though already taken, then an untaken
    /// one close to it. Only for texts long enough to place.
    fn part_of(&self, lo: usize, hi: usize, text: &str) -> Option<usize> {
        let piece = plain(text);
        if piece.chars().count() < 2 * Self::MIN_CONTAINED {
            return None;
        }
        let contains = |i: usize| {
            self.order[i].1 == ChunkItemKind::Text && self.order[i].2.contains(piece.as_str())
        };
        if let Some(prev) = self.last.checked_sub(1).filter(|&p| contains(p)) {
            return Some(prev);
        }
        let near_lo = lo.max(self.last.saturating_sub(Self::NEAR));
        let near_hi = hi.min(self.last + Self::NEAR);
        (near_lo..near_hi).find(|&i| !self.taken[i] && contains(i))
    }

    /// How far item `i` lies from the mapping's position: the item at
    /// `last` (the natural next one) is 0, the latest match 1.
    fn distance(&self, i: usize) -> usize {
        i.abs_diff(self.last)
    }

    /// The text items after a containment match that the same rendering
    /// also contains, in order — the runs of an inline paragraph.
    fn runs_after(&self, hit: usize, hi: usize, used: &[usize], text: &str) -> Vec<usize> {
        let first = &self.order[hit].2;
        let mut pos = text.find(first.as_str()).map_or(0, |p| p + first.len());
        let mut extra = Vec::new();
        let mut j = hit + 1;
        while j < hi
            && !self.taken[j]
            && !used.contains(&j)
            && self.order[j].1 == ChunkItemKind::Text
        {
            let t = &self.order[j].2;
            let Some(at) = (!t.is_empty())
                .then(|| text.get(pos..).and_then(|rest| rest.find(t.as_str())))
                .flatten()
            else {
                break;
            };
            extra.push(j);
            pos += at + t.len();
            j += 1;
        }
        extra
    }

    fn remap(&mut self, mut chunk: DocChunk) -> DocChunk {
        let n = chunk.doc_items.len();
        let lo = self.low.max(self.last.saturating_sub(Self::WINDOW));
        let hi = self.order.len().min(self.last + Self::WINDOW + n);
        let mut used: Vec<usize> = Vec::new();
        let mut items = Vec::with_capacity(n);
        for item in std::mem::take(&mut chunk.doc_items) {
            let is_text = item.kind == ChunkItemKind::Text;
            let mut norm_text: Option<String> = None;
            let mut runs = if !is_text {
                // For tables and pictures, `own_ref` is a single O(1) ref
                // lookup and never touches `item.text`; skip `seen` for those
                // hits.
                self.own_ref(&item, "").map(|h| vec![h]).or_else(|| {
                    self.seen
                        .get(item.kind, &item.self_ref, "")
                        .filter(|r| !r.iter().any(|h| used.contains(h)))
                        .map(|r| r.to_vec())
                })
            } else if let Some((_, _, h)) = self.last_own_text.as_ref().filter(|(r, t, h)| {
                *r == item.self_ref
                    && (Arc::ptr_eq(t, &item.text) || *t == item.text)
                    && !used.contains(h)
            }) {
                Some(vec![*h])
            } else {
                self.seen
                    .get(item.kind, &item.self_ref, item.text.as_ref())
                    .filter(|r| !r.iter().any(|h| used.contains(h)))
                    .map(|r| r.to_vec())
            };
            if runs.is_none() {
                let text = if is_text {
                    norm_text.insert(norm(&item.text)).as_str()
                } else {
                    ""
                };
                if let Some(h) = is_text.then(|| self.own_ref(&item, text)).flatten() {
                    self.last_own_text = Some((item.self_ref.clone(), Arc::clone(&item.text), h));
                    runs = Some(vec![h]);
                } else if lo < hi {
                    let hit = self
                        .find((lo, hi), &used, item.kind, text)
                        .or_else(|| self.find_far(&used, item.kind, text, false));
                    let mut plain_text: Option<String> = None;
                    // A piece of an item (#1400: a line holding two footnotes,
                    // split by the walk's inline parser) belongs to that item
                    // when it is closer than what the piece merely contains — a
                    // lookalike further on (the next page's copy of one of the
                    // footnotes) moves `last`, and every later repeat follows it
                    // a page ahead.
                    let hit_exact = hit.is_some_and(|h| {
                        is_text
                            && self.matches(h, text, plain_text.get_or_insert_with(|| plain(text)))
                    });
                    let part = (is_text && !hit_exact)
                        .then(|| self.part_of(lo, hi, text))
                        .flatten()
                        .filter(|&p| hit.is_none_or(|h| self.distance(p) < self.distance(h)));
                    if let Some(h) = part {
                        runs = Some(vec![h]);
                    } else if let Some(hit) =
                        hit.or_else(|| self.find_far(&used, item.kind, text, true))
                    {
                        let mut r = vec![hit];
                        let exact_after = is_text
                            && self.matches(
                                hit,
                                text,
                                plain_text.get_or_insert_with(|| plain(text)),
                            );
                        if is_text && !exact_after {
                            r.extend(self.runs_after(hit, hi, &used, text));
                        }
                        let cache_key = if is_text {
                            Arc::clone(&item.text)
                        } else {
                            Arc::from("")
                        };
                        self.seen
                            .insert(item.kind, item.self_ref.clone(), cache_key, r.clone());
                        runs = Some(r);
                    }
                }
            }
            let Some(runs) = runs else {
                crate::debug_log!(
                    "chunker: no JSON item for {} ({:?}) in [{lo}, {hi}), last {}",
                    item.self_ref,
                    norm_text
                        .as_deref()
                        .unwrap_or(&item.text)
                        .chars()
                        .take(60)
                        .collect::<String>(),
                    self.last
                );
                continue;
            };
            let mut item_text = Some(item.text);
            for (k, &h) in runs.iter().enumerate() {
                if items
                    .iter()
                    .any(|i: &ChunkItem| i.self_ref == self.order[h].0)
                {
                    continue; // another piece of the same item
                }
                used.push(h);
                self.taken[h] = true;
                self.last = self.last.max(h + 1);
                // The walk's item keeps its own text (what the hybrid splitter
                // re-serializes); the runs after it are the export's items.
                items.push(ChunkItem {
                    self_ref: self.order[h].0.clone(),
                    kind: item.kind,
                    text: if k == 0 {
                        item_text.take().unwrap_or_else(|| Arc::from(""))
                    } else {
                        Arc::from(self.order[h].2.as_str())
                    },
                });
            }
        }
        while self.low < self.taken.len() && self.taken[self.low] {
            self.low += 1;
        }
        chunk.doc_items = items;
        chunk
    }
}

/// `_norm`: an item text comparable to its Markdown rendering — entities
/// decoded, escapes dropped, whitespace collapsed.
fn norm(text: &str) -> String {
    crate::doclang_xml::decode_entities(text)
        .replace('\\', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `_plain`: a Markdown item rendering reduced toward the item's plain text —
/// link targets, emphasis and code markers and a heading or list prefix
/// dropped.
fn plain(md: &str) -> String {
    use std::sync::OnceLock;
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    static PREFIX: OnceLock<regex::Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| regex::Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").expect("static"));
    let prefix = PREFIX.get_or_init(|| {
        regex::Regex::new(r"^(#{1,6}(\s+|$)|[-*+](\s+\[[ xX]\])?(\s+|$)|\d+[.)](\s+|$))")
            .expect("static")
    });
    let mut text = link.replace_all(md, "$1").into_owned();
    for marker in ["**", "~~", "`", "*"] {
        text = text.replace(marker, "");
    }
    let text = prefix.replace(&text, "");
    // A formula renders in `$$…$$` / `$…$`.
    let text = text.trim();
    let text = text
        .strip_prefix("$$")
        .and_then(|t| t.strip_suffix("$$"))
        .or_else(|| text.strip_prefix('$').and_then(|t| t.strip_suffix('$')))
        .unwrap_or(text);
    text.trim().to_string()
}

/// Ref allocator mirroring the numbering `json.rs` gives every item, so
/// `ChunkItem::self_ref` matches the document's JSON export.
#[derive(Debug, Default)]
struct Alloc {
    texts: usize,
    groups: usize,
    tables: usize,
    pictures: usize,
    field_regions: usize,
    field_items: usize,
}

impl Alloc {
    fn text(&mut self) -> String {
        let r = format!("#/texts/{}", self.texts);
        self.texts += 1;
        r
    }
    fn group(&mut self) -> String {
        let r = format!("#/groups/{}", self.groups);
        self.groups += 1;
        r
    }
    fn table(&mut self) -> String {
        let r = format!("#/tables/{}", self.tables);
        self.tables += 1;
        r
    }
    fn picture(&mut self) -> String {
        let r = format!("#/pictures/{}", self.pictures);
        self.pictures += 1;
        r
    }
    fn field_region(&mut self) -> String {
        let r = format!("#/field_regions/{}", self.field_regions);
        self.field_regions += 1;
        r
    }
    fn field_item(&mut self) -> String {
        let r = format!("#/field_items/{}", self.field_items);
        self.field_items += 1;
        r
    }
}

struct Walker<'s> {
    /// How the tables print (#1269).
    tables: TableFormat,
    alloc: Alloc,
    /// Active heading per docling level (title = 0, `section_header` = its
    /// `level`), pruned like docling's `heading_by_level`.
    headings: BTreeMap<u8, String>,
    /// Set once the sink refuses a chunk; the walk unwinds without emitting.
    stopped: bool,
    sink: &'s mut dyn FnMut(DocChunk) -> bool,
}

impl Walker<'_> {
    fn emit(&mut self, text: String, doc_items: Vec<ChunkItem>) {
        if self.stopped || text.is_empty() {
            return;
        }
        let headings: Vec<String> = self.headings.values().cloned().collect();
        self.stopped = !(self.sink)(DocChunk {
            text,
            headings: (!headings.is_empty()).then_some(headings),
            doc_items,
        });
    }

    /// Emit a text chunk whose doc items follow docling's inline granularity:
    /// mixed inline content (a paragraph docling represents as an inline group)
    /// contributes one item per span, plain text one item.
    fn emit_inline(&mut self, md_text: &str, self_ref: String) {
        self.emit_inline_with_runs(md_text, self_ref, &[]);
    }

    fn emit_inline_with_runs(
        &mut self,
        md_text: &str,
        self_ref: String,
        runs: &[crate::InlineRun],
    ) {
        let body = unescape_text(md_text);
        if body.is_empty() {
            return;
        }
        let segments: Vec<String> = inline_segments_tagged(md_text, runs)
            .into_iter()
            .flat_map(|(text, is_plain)| {
                if is_plain {
                    if let Some(split) = split_plain_by_runs(&text, runs) {
                        return split;
                    }
                }
                vec![text]
            })
            .collect();
        let items: Vec<ChunkItem> = if segments.len() <= 1 {
            vec![ChunkItem {
                self_ref,
                kind: ChunkItemKind::Text,
                text: Arc::from(body.as_str()),
            }]
        } else {
            segments
                .into_iter()
                .map(|text| ChunkItem {
                    self_ref: self_ref.clone(),
                    kind: ChunkItemKind::Text,
                    text: Arc::from(text),
                })
                .collect()
        };
        self.emit(body, items);
    }

    fn set_heading(&mut self, doc_level: u8, text: String) {
        self.headings.retain(|k, _| *k < doc_level);
        self.headings.insert(doc_level, text);
    }

    fn walk(&mut self, nodes: &[Node]) {
        let mut i = 0;
        while i < nodes.len() {
            if self.stopped {
                return;
            }
            if matches!(nodes[i], Node::ListItem { .. }) {
                let start = i;
                i += 1;
                loop {
                    match nodes.get(i) {
                        Some(Node::ListItem { .. }) => i += 1,
                        // An empty paragraph between two list items is absorbed
                        // into the run (mirrors json.rs / markdown.rs).
                        Some(Node::Paragraph { text })
                            if text.is_empty()
                                && matches!(nodes.get(i + 1), Some(Node::ListItem { .. })) =>
                        {
                            i += 1
                        }
                        _ => break,
                    }
                }
                self.sibling_lists(&nodes[start..i]);
            } else {
                self.one(&nodes[i]);
                i += 1;
            }
        }
    }

    /// Split a run of list items into sibling lists exactly like
    /// `json.rs::add_sibling_lists`, chunking each list separately (docling
    /// yields one chunk per `ListGroup`).
    fn sibling_lists(&mut self, run: &[Node]) {
        let base = level_of(&run[0]);
        let mut seg = 0;
        for k in 0..run.len() {
            let Node::ListItem {
                first_in_list,
                level,
                ..
            } = &run[k]
            else {
                continue;
            };
            if *level != base {
                continue; // nested item — handled inside `list`
            }
            // The backend's list boundary, as in `json.rs::add_sibling_lists`.
            if k > seg && *first_in_list {
                self.list(&run[seg..k]);
                seg = k;
            }
        }
        self.list(&run[seg..]);
    }

    /// One `ListGroup`: allocate refs in `json.rs::add_list` order (group,
    /// then per top item its text ref followed by any nested groups) and emit
    /// a single chunk whose text is the indented markdown list.
    fn list(&mut self, items: &[Node]) {
        self.alloc.group();
        let mut chunk_items = Vec::new();
        self.list_refs(items, &mut chunk_items);
        let text = render_list(items);
        self.emit(text, chunk_items);
    }

    /// Allocate refs for one list's items (and nested sibling lists), mirroring
    /// `json.rs::add_list` / `add_sibling_lists` recursion, collecting the
    /// non-furniture items in allocation (= document) order.
    fn list_refs(&mut self, items: &[Node], out: &mut Vec<ChunkItem>) {
        let base = level_of(&items[0]);
        let mut i = 0;
        while i < items.len() {
            let Node::ListItem {
                ordered,
                number,
                text,
                level,
                layer,
                ..
            } = &items[i]
            else {
                i += 1;
                continue;
            };
            if *level > base {
                i += 1;
                continue;
            }
            let item_ref = self.alloc.text();
            let mut j = i + 1;
            while j < items.len() && level_of(&items[j]) > base {
                j += 1;
            }
            let has_nested = j > i + 1;
            if layer.is_none() {
                let marker = if *ordered {
                    format!("{number}.")
                } else {
                    "-".to_string()
                };
                // An item that carries both inline spans and a nested list is an
                // empty list item wrapping an inline group in docling's model:
                // its marker and each inline span are separate doc items.
                // docling represents a list item whose content is not pure
                // inline text (it carries a nested list or child pictures) as
                // an empty item wrapping an inline group: its marker and each
                // inline span become separate doc items.
                // docling represents a list item whose content is not pure
                // inline text (it carries a nested list or its own images) as
                // an empty item wrapping an inline group: its marker and each
                // inline span become separate doc items. The chunker's
                // image placeholder is empty, so the markers are stripped from
                // the text before segmentation.
                let has_pics = text.contains("<!-- image -->");
                let text = strip_image_markers(text);
                let text = text.as_str();
                let segments = inline_segments(text);
                if (has_nested || has_pics) && segments.len() > 1 && text.contains("](") {
                    out.push(ChunkItem {
                        self_ref: item_ref.clone(),
                        kind: ChunkItemKind::Text,
                        text: Arc::from(format!("{marker} ")),
                    });
                    for seg in segments {
                        out.push(ChunkItem {
                            self_ref: item_ref.clone(),
                            kind: ChunkItemKind::Text,
                            text: Arc::from(seg),
                        });
                    }
                } else {
                    out.push(ChunkItem {
                        self_ref: item_ref.clone(),
                        kind: ChunkItemKind::Text,
                        text: Arc::from(format!("{marker} {}", unescape_text(text))),
                    });
                }
            }
            // nested items group under this one; each nested sibling list is a
            // fresh group ref
            if j > i + 1 {
                self.nested_sibling_lists(&items[i + 1..j], out);
            }
            i = j;
        }
    }

    fn nested_sibling_lists(&mut self, run: &[Node], out: &mut Vec<ChunkItem>) {
        let base = level_of(&run[0]);
        let mut seg = 0;
        for k in 0..run.len() {
            let Node::ListItem {
                first_in_list,
                level,
                ..
            } = &run[k]
            else {
                continue;
            };
            if *level != base {
                continue;
            }
            if k > seg && *first_in_list {
                self.alloc.group();
                self.list_refs(&run[seg..k], out);
                seg = k;
            }
        }
        self.alloc.group();
        self.list_refs(&run[seg..], out);
    }

    fn one(&mut self, node: &Node) {
        match node {
            Node::Heading { level, text } => {
                let doc_level = if *level == 1 {
                    0
                } else {
                    level.saturating_sub(1)
                };
                self.alloc.text();
                // docling stores heading text unformatted: a heading that is one
                // uniformly formatted span keeps its plain text; a *partially*
                // formatted heading becomes an empty heading whose only child is
                // an inline group. docling-core 2.106 (docling-core#924, #1012)
                // serializes that child as the heading's context and consumes
                // it, so it is no longer a body chunk under an empty heading.
                let runs = crate::inline_runs_from_markdown(text);
                let heading = if runs.len() <= 1 {
                    runs.first()
                        .map(|r| r.text.clone())
                        .unwrap_or_else(|| text.clone())
                } else {
                    text.clone()
                };
                self.set_heading(doc_level, unescape_text(&heading));
            }
            Node::Paragraph { text } | Node::ListText { text, .. } => {
                let t = text.trim();
                let self_ref = self.alloc.text();
                // A whole-paragraph display equation is a formula item; docling's
                // chunk serializer re-wraps the raw latex in `$$…$$`.
                if let Some(inner) = t
                    .strip_prefix("$$")
                    .and_then(|s| s.strip_suffix("$$"))
                    .filter(|s| !s.is_empty())
                {
                    let body = format!("$${inner}$$");
                    let item_text = Arc::from(body.as_str());
                    self.emit(
                        body,
                        vec![ChunkItem {
                            self_ref,
                            kind: ChunkItemKind::Text,
                            text: item_text,
                        }],
                    );
                    return;
                }
                self.emit_inline(text, self_ref);
            }
            // A standalone caption chunks like any text item (docling's chunker
            // does not treat `caption` specially outside a table/picture).
            Node::Caption { text, .. } => {
                let self_ref = self.alloc.text();
                self.emit_inline(text, self_ref);
            }
            // A linked heading (#1397) is a heading to the chunker, under its
            // own text — docling's chunker reads a heading's `text`, never
            // the Markdown link around it.
            Node::LabeledText {
                text,
                level: Some(level),
                ..
            } => self.one(&Node::Heading {
                level: *level,
                text: text.clone(),
            }),
            Node::LabeledText { .. } => self.one(&node.labeled_as_paragraph()),
            Node::CheckboxItem { checked, text } => {
                let self_ref = self.alloc.text();
                let mark = if *checked { "- [x] " } else { "- [ ] " };
                let body = format!("{mark}{}", unescape_text(text));
                let item_text = Arc::from(body.as_str());
                self.emit(
                    body,
                    vec![ChunkItem {
                        self_ref,
                        kind: ChunkItemKind::Text,
                        text: item_text,
                    }],
                );
            }
            // An enriched display formula chunks like docling's formula item:
            // the LaTeX is the chunk text.
            Node::Formula { latex, orig, .. } => {
                // The item takes its `#/texts/N` slot whatever it prints.
                let self_ref = self.alloc.text();
                // An undecoded formula (#1120) chunks as the Markdown
                // serializer prints it — the placeholder — and one with no
                // text at all is no chunk.
                let body = if !latex.is_empty() {
                    format!("$${}$$", latex)
                } else if !orig.is_empty() {
                    crate::markdown::FORMULA_NOT_DECODED.to_string()
                } else {
                    return;
                };
                let item_text = Arc::from(body.as_str());
                self.emit(
                    body,
                    vec![ChunkItem {
                        self_ref,
                        kind: ChunkItemKind::Text,
                        text: item_text,
                    }],
                );
            }
            Node::Code { language, text, .. } => {
                let self_ref = self.alloc.text();
                // docling-core 2.109 names the language on the fence
                // (docling-core#1039), in a chunk as in the Markdown export.
                let lang = crate::markdown::fence_language(language.as_deref());
                let body = crate::markdown::code_fence(&lang, &unescape_text(text));
                let item_text = Arc::from(body.as_str());
                self.emit(
                    body,
                    vec![ChunkItem {
                        self_ref,
                        kind: ChunkItemKind::Text,
                        text: item_text,
                    }],
                );
            }
            Node::Table(t) => {
                // `TripletTableSerializer`: the captions open the table's
                // chunk and are among its doc items — the caption is the
                // `#/texts/N` item the JSON writes ahead of the table (#1041:
                // it took no ref here, so every later text ref pointed one
                // item too early).
                let mut items = Vec::new();
                let mut parts = Vec::new();
                if let Some(cap) = t.caption.as_deref().filter(|c| !c.is_empty()) {
                    let text = unescape_text(cap);
                    items.push(ChunkItem {
                        self_ref: self.alloc.text(),
                        kind: ChunkItemKind::Text,
                        text: Arc::from(text.as_str()),
                    });
                    parts.push(text);
                }
                let self_ref = self.alloc.table();
                let body = match self.tables {
                    TableFormat::Triplet => triplet_table_text(t),
                    TableFormat::Markdown => markdown_table_text(t),
                };
                items.push(ChunkItem {
                    self_ref,
                    kind: ChunkItemKind::Table,
                    text: Arc::from(body.as_str()),
                });
                // docling-core#675: the table's footnotes (the `footnote`
                // texts the JSON writes after it) close its chunk, one
                // paragraph each, and are among its doc items.
                parts.push(body);
                for note in t.footnotes.iter().filter(|n| !n.is_empty()) {
                    let text = unescape_text(note);
                    items.push(ChunkItem {
                        self_ref: self.alloc.text(),
                        kind: ChunkItemKind::Text,
                        text: Arc::from(text.as_str()),
                    });
                    parts.push(text);
                }
                let body = parts
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.emit(body, items);
            }
            Node::Picture {
                caption,
                description,
                ..
            } => {
                let cap = caption.as_deref().filter(|c| !c.is_empty());
                let cap_item = cap.map(|c| ChunkItem {
                    self_ref: self.alloc.text(),
                    kind: ChunkItemKind::Text,
                    text: Arc::from(unescape_text(c)),
                });
                let pic_ref = self.alloc.picture();
                // The picture itself serializes to the (empty) chunking image
                // placeholder, and its caption is already consumed by the
                // caption chunk — so only the caption text is emitted. A
                // description (the picture-OCR text, #645) is the picture's
                // own annotation text — docling's chunker serializes the
                // picture through the Markdown picture serializer, so the
                // description lands in the chunk after the caption.
                let desc = description
                    .as_ref()
                    .map(|d| d.text.as_str())
                    .filter(|t| !t.is_empty());
                match (cap_item, desc) {
                    (Some(cap_item), None) => {
                        let body = cap_item.text.to_string();
                        self.emit(body, vec![cap_item]);
                    }
                    (Some(cap_item), Some(desc)) => {
                        let body = format!("{}\n\n{desc}", cap_item.text);
                        let pic_item = ChunkItem {
                            self_ref: pic_ref,
                            kind: ChunkItemKind::Picture,
                            text: Arc::from(desc),
                        };
                        self.emit(body, vec![cap_item, pic_item]);
                    }
                    (None, Some(desc)) => {
                        let pic_item = ChunkItem {
                            self_ref: pic_ref,
                            kind: ChunkItemKind::Picture,
                            text: Arc::from(desc),
                        };
                        self.emit(desc.to_string(), vec![pic_item]);
                    }
                    (None, None) => {}
                }
            }
            Node::Chart {
                kind,
                table,
                caption,
                ..
            } => {
                let cap = caption.as_deref().filter(|c| !c.is_empty());
                let cap_item = cap.map(|c| ChunkItem {
                    self_ref: self.alloc.text(),
                    kind: ChunkItemKind::Text,
                    text: Arc::from(unescape_text(c)),
                });
                let pic_ref = self.alloc.picture();
                // caption, humanized classification, then the chart's data grid
                // as a (padded) markdown table — docling's picture serializer
                // parts, joined with blank lines.
                let mut parts: Vec<String> = Vec::new();
                if let Some(ci) = &cap_item {
                    parts.push(ci.text.to_string());
                }
                parts.push(humanize_label(kind));
                let grid = crate::markdown::render_table(table, false);
                if !grid.is_empty() {
                    parts.push(unescape_text(&grid));
                }
                let body = parts.join("\n\n");
                // Re-serialized standalone (the hybrid window join), the picture
                // carries its caption itself, while the caption *item* renders
                // empty — docling's markdown serializer emits caption-label text
                // only through the picture.
                let pic_item = ChunkItem {
                    self_ref: pic_ref,
                    kind: ChunkItemKind::Picture,
                    text: Arc::from(body.as_str()),
                };
                let items = match cap_item {
                    Some(mut ci) => {
                        ci.text = Arc::from("");
                        vec![ci, pic_item]
                    }
                    None => vec![pic_item],
                };
                self.emit(body, items);
            }
            // A group on a non-body layer (a hidden spreadsheet sheet) carries
            // no chunkable content, like every other non-body item.
            Node::Group { layer: Some(_), .. } => {}
            Node::Group { children, .. } => {
                // A generic group is a structural container: docling recurses
                // into it rather than chunking it whole.
                self.alloc.group();
                self.walk(children);
            }
            // A track (schema 1.12) is a container in `tracks`, not a
            // group: its cues are chunked like the body items they were.
            Node::TrackItem { children, .. } => self.walk(children),
            // A key-value graph holds no text items, so no chunk comes of it.
            Node::KeyValueGraph { .. } => {}
            Node::FieldRegion { items } => {
                // Each field part (marker / key / value) is its own text item,
                // and docling chunks each one individually.
                self.alloc.field_region();
                for item in items {
                    self.alloc.field_item();
                    for part in [&item.marker, &item.key, &item.value].into_iter().flatten() {
                        let self_ref = self.alloc.text();
                        let body = unescape_text(part);
                        let item_text = Arc::from(body.as_str());
                        self.emit(
                            body,
                            vec![ChunkItem {
                                self_ref,
                                kind: ChunkItemKind::Text,
                                text: item_text,
                            }],
                        );
                    }
                }
            }
            Node::InlineGroup { md_text, runs, .. } => {
                let self_ref = self.alloc.text();
                self.emit_inline_with_runs(md_text, self_ref, runs);
            }
            Node::TextDump(text) => {
                let self_ref = self.alloc.text();
                let body = unescape_text(text);
                let item_text = Arc::from(body.as_str());
                self.emit(
                    body,
                    vec![ChunkItem {
                        self_ref,
                        kind: ChunkItemKind::Text,
                        text: item_text,
                    }],
                );
            }
            // Layout provenance and comment annotations are transparent.
            Node::Located { inner, .. }
            | Node::Prov { inner, .. }
            | Node::Track { inner, .. }
            | Node::ScriptText { inner, .. }
            | Node::Commented { inner, .. } => self.one(inner),
            // A PDF page header/footer is a furniture-layer JSON text item:
            // never chunked (docling's chunker reads the body layer), but it
            // takes a `#/texts/N` number, so later refs keep matching the JSON.
            Node::PageFurniture { .. } | Node::FurnitureText { .. } => {
                self.alloc.text();
            }
            // A picture's children are JSON items docling's chunker never
            // reaches (it iterates without `traverse_pictures`): allocate
            // their refs only — one text each, plus the list group `json.rs`
            // opens for each list item (each starts its own list) — so later
            // refs keep matching the JSON.
            Node::PictureChildren(children) => {
                for child in children {
                    match child {
                        // A header/footer child is numbered exactly as a
                        // top-level one is, whatever the JSON does with it.
                        Node::PageFurniture { .. } => self.one(child),
                        Node::ListItem { .. } => {
                            self.alloc.group();
                            self.alloc.text();
                        }
                        _ => {
                            self.alloc.text();
                        }
                    }
                }
            }
            // Non-body layers and doclang-only nodes don't reach the chunker
            // (nor the JSON body).
            Node::CommentSection { .. }
            | Node::Furniture { .. }
            | Node::PageBreak
            | Node::PageInfo { .. }
            | Node::ProvContinuation { .. }
            | Node::Anchor { .. }
            | Node::DoclangOnly(_) => {}
            // Runs are grouped by `walk`; a stray single item (hand-built
            // document, `Located` wrapper) still chunks instead of panicking.
            Node::ListItem { .. } => self.sibling_lists(std::slice::from_ref(node)),
        }
    }
}

fn level_of(node: &Node) -> u8 {
    match node {
        Node::ListItem { level, .. } => *level,
        _ => 0,
    }
}

/// Render one sibling list as its chunk text: the Markdown list
/// serializer's own layout (docling-core 2.109 — an item's block children
/// and, with them, its sub-lists at its content column, original markers,
/// hard line breaks), as docling-core's chunking serializer prints it.
fn render_list(items: &[Node]) -> String {
    crate::markdown::chunk_list_text(items)
}

/// Strip the Markdown image placeholders a list item's own images fold into
/// its text (the chunking serializer's `image_placeholder` is empty, so
/// docling's chunk text carries no marker), collapsing the newlines that
/// carried them.
fn strip_image_markers(text: &str) -> String {
    if !text.contains("<!-- image -->") {
        return text.to_string();
    }
    let cleaned: Vec<&str> = text
        .split('\n')
        .map(str::trim_end)
        .filter(|l| *l != "<!-- image -->")
        .collect();
    cleaned.join("\n").trim_end().to_string()
}

/// docling-core's `_humanize_text`: underscores to spaces, first letter
/// capitalized (`line_chart` → `Line chart`).
fn humanize_label(label: &str) -> String {
    let text = label.replace('_', " ");
    let mut chars = text.chars();
    match chars.next() {
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
        None => text,
    }
}

/// Maximum depth for recursively serializing nested `Node::Table` cells inside
/// `Table::cell_blocks` (`0` = top-level table, `1` = first nested table).
/// Deeper tables fall back to linear [`flat_table_text`] to prevent exponential
/// blowup.
const MAX_RICH_TABLE_DEPTH: usize = 1;

/// Maximum expanded byte size for a nested table serialized at `table_depth > 0`,
/// and for triplets referencing nested-table cells at `table_depth == 0`.
/// Exceeding this falls back to linear [`flat_table_text`].
const MAX_NESTED_TABLE_BYTES: usize = 64 * 1024;

/// A top-level table's triplets under this many bytes are written whatever
/// they repeat.
const MAX_TRIPLET_FLOOR: usize = 256 * 1024;

/// Past [`MAX_TRIPLET_FLOOR`], a top-level table whose triplets come to more
/// than this many times its own cell text falls back to linear
/// [`flat_table_text`]. A 50-column matrix with a sentence for a row label
/// is about 45×; ordinary tables are under 10×.
const MAX_TRIPLET_RATIO: usize = 64;

/// Maximum recursion depth for non-table wrapper/group nodes in
/// [`block_chunk_text`].
const MAX_BLOCK_CHUNK_DEPTH: usize = 64;

/// Maximum nodes visited by [`flat_table_text`]'s fallback walk over
/// `Table::cell_blocks` when `rows` has no text.
const MAX_FLAT_TABLE_VISITS: usize = 4096;

/// Non-recursive, linear fallback serialization for deeply nested or oversized
/// nested tables: joins unique anchor cells' flattened text with `". "`.
fn flat_table_text(t: &Table) -> String {
    let anchors = t.span_anchors();
    let mut parts: Vec<String> = Vec::new();
    for (ri, row) in t.rows.iter().enumerate() {
        for (ci, cell) in row.iter().enumerate() {
            if anchors
                .get(ri)
                .and_then(|r| r.get(ci))
                .is_some_and(|&(ar, ac)| (ar, ac) != (ri, ci))
            {
                continue;
            }
            let cleaned = unescape_text(cell).replace("<!-- image -->", "");
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
    }
    if parts.is_empty() {
        if let Some(cell_blocks) = t.cell_blocks.as_ref() {
            let mut stack: Vec<&Node> = Vec::new();
            for row in cell_blocks.iter().rev() {
                for cell in row.iter().rev() {
                    for node in cell.iter().rev() {
                        stack.push(node);
                    }
                }
            }
            let mut visits = 0usize;
            while let Some(node) = stack.pop() {
                visits += 1;
                if visits > MAX_FLAT_TABLE_VISITS {
                    break;
                }
                match node {
                    Node::Table(inner) => {
                        let inner_anchors = inner.span_anchors();
                        let mut any_row_text = false;
                        for (ri, row) in inner.rows.iter().enumerate() {
                            for (ci, cell) in row.iter().enumerate() {
                                if inner_anchors
                                    .get(ri)
                                    .and_then(|r| r.get(ci))
                                    .is_some_and(|&(ar, ac)| (ar, ac) != (ri, ci))
                                {
                                    continue;
                                }
                                let cleaned = unescape_text(cell).replace("<!-- image -->", "");
                                let trimmed = cleaned.trim();
                                if !trimmed.is_empty() {
                                    parts.push(trimmed.to_string());
                                    any_row_text = true;
                                }
                            }
                        }
                        if !any_row_text {
                            if let Some(cb) = inner.cell_blocks.as_ref() {
                                for row in cb.iter().rev() {
                                    for cell in row.iter().rev() {
                                        for n in cell.iter().rev() {
                                            stack.push(n);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Node::Paragraph { text }
                    | Node::ListText { text, .. }
                    | Node::Heading { text, .. }
                    | Node::TextDump(text)
                    | Node::Code { text, .. }
                    | Node::ListItem { text, .. }
                    | Node::CheckboxItem { text, .. } => {
                        let cleaned = unescape_text(text);
                        let trimmed = cleaned.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                    Node::LabeledText { text, .. } => {
                        let cleaned = unescape_text(text);
                        let trimmed = cleaned.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                    Node::InlineGroup { md_text, .. } => {
                        let cleaned = unescape_text(md_text);
                        let trimmed = cleaned.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                    Node::Picture { caption, .. } | Node::Chart { caption, .. } => {
                        if let Some(cap) = caption.as_deref() {
                            let cleaned = unescape_text(cap);
                            let trimmed = cleaned.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed.to_string());
                            }
                        }
                    }
                    Node::Located { inner, .. }
                    | Node::Prov { inner, .. }
                    | Node::Track { inner, .. }
                    | Node::ScriptText { inner, .. }
                    | Node::Commented { inner, .. } => stack.push(inner),
                    Node::Group { layer: Some(_), .. } => {}
                    Node::Group { children, .. } | Node::TrackItem { children, .. } => {
                        for child in children.iter().rev() {
                            stack.push(child);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    parts.join(". ")
}

/// docling's `TripletTableSerializer` over `export_to_dataframe` semantics: the
/// leading rows carrying column-header cells become the dataframe's column
/// names (multiple header rows join per column with `.`; no header rows at all
/// yield pandas' integer column names), the rest are data rows; the dataframe
/// is then rendered as `row, column = value` sentences (with the header-only /
/// single-column special cases and the plain-text flatten fallback).
fn triplet_table_text(t: &Table) -> String {
    triplet_table_text_inner(t, 0)
}

fn triplet_table_text_inner(t: &Table, table_depth: usize) -> String {
    let anchors = t.span_anchors();
    let mut rich_cache: HashMap<(usize, usize), (String, bool)> = HashMap::new();
    let rows: Vec<Vec<String>> = t
        .rows
        .iter()
        .enumerate()
        .map(|(ri, r)| {
            (0..r.len())
                .map(|ci| {
                    cell_chunk_text_cached(
                        t,
                        &anchors,
                        ri,
                        ci,
                        TableFormat::Triplet,
                        table_depth,
                        &mut rich_cache,
                    )
                })
                .collect()
        })
        .collect();
    let num_rows = rows.len();
    let num_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if num_rows == 0 || num_cols == 0 {
        return String::new();
    }
    let has_nested = table_depth == 0 && rich_cache.values().any(|&(_, nested)| nested);
    let cell_is_nested = |r: usize, c: usize| -> bool {
        if !has_nested {
            return false;
        }
        let (ar, ac) = anchors
            .get(r)
            .and_then(|row| row.get(c))
            .copied()
            .unwrap_or((r, c));
        rich_cache.get(&(ar, ac)).is_some_and(|&(_, nested)| nested)
    };
    let cell = |r: usize, c: usize| -> &str {
        rows.get(r)
            .and_then(|row| row.get(c))
            .map(String::as_str)
            .unwrap_or("")
    };

    // The header block is the one the Markdown serializer uses
    // (`Table::column_header_row_count`, docling-core#767), without its
    // "no flags -> row 0" fallback: pandas then gets integer column names.
    let num_headers = t.column_header_row_count().min(num_rows);

    // Column names: header-row texts joined per column with '.', or the integer
    // positions when there are no header rows. A header cell spanning several
    // header rows names its column once (docling-core 2.109,
    // docling-core#1050: `Count`, not `Count.Count`) — the rows it merely
    // covers are skipped.
    let columns: Vec<String> = if num_headers > 0 {
        (0..num_cols)
            .map(|c| {
                let mut name = String::new();
                for r in 0..num_headers {
                    if anchors
                        .get(r)
                        .and_then(|row| row.get(c))
                        .is_some_and(|&(ar, _)| ar != r)
                    {
                        continue;
                    }
                    if !name.is_empty() {
                        name.push('.');
                    }
                    name.push_str(cell(r, c));
                }
                name
            })
            .collect()
    } else {
        (0..num_cols).map(|c| c.to_string()).collect()
    };
    let data_rows = num_headers..num_rows;
    let n_data = data_rows.len();

    // Header-only table: emit the header texts directly.
    if n_data == 0 {
        return columns
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(". ");
    }

    let data = |r: usize, c: usize| -> &str { cell(num_headers + r, c) };
    // What the triplets of a top-level table may come to. Each one repeats
    // its row's label and its column's name, so the text is the table's
    // cells times its width — quadratic in the input when a label is long
    // and the row wide: 160 KB of HTML, a 50 KB label in a row of 4000
    // cells, was 200 MB of chunk text, with no nested table in sight (the
    // nested case is `MAX_NESTED_TABLE_BYTES` below). docling's serializer
    // has no such limit — a deliberate divergence, `docs/MIGRATION.md`.
    let own_bytes = rows
        .iter()
        .flatten()
        .fold(0usize, |n, c| n.saturating_add(c.len()));
    let triplet_budget = own_bytes
        .saturating_mul(MAX_TRIPLET_RATIO)
        .max(MAX_TRIPLET_FLOOR);
    let text = if num_cols == 1 {
        // Single-column: the first data row is the column name, the rest are
        // values (a single data row emits its cell text alone).
        let col_name = data(0, 0).trim().to_string();
        if n_data == 1 {
            col_name
        } else {
            let col_nested = cell_is_nested(num_headers, 0);
            let mut parts = Vec::with_capacity(n_data - 1);
            let mut total_bytes = 0usize;
            let mut nested_bytes = 0usize;
            for r in 1..n_data {
                let val = data(r, 0).trim();
                let step = col_name.len().saturating_add(val.len()).saturating_add(5);
                total_bytes = total_bytes.saturating_add(step);
                if table_depth > 0 {
                    if total_bytes > MAX_NESTED_TABLE_BYTES {
                        return flat_table_text(t);
                    }
                } else if total_bytes > triplet_budget {
                    return flat_table_text(t);
                } else if has_nested && (col_nested || cell_is_nested(num_headers + r, 0)) {
                    nested_bytes = nested_bytes.saturating_add(step);
                    if nested_bytes > MAX_NESTED_TABLE_BYTES {
                        return flat_table_text(t);
                    }
                }
                parts.push(format!("{col_name} = {val}"));
            }
            parts.join(". ")
        }
    } else {
        // Triplets over the dataframe with the column names copied as row 0.
        let col_is_nested: Vec<bool> = if has_nested && num_headers > 0 {
            (0..num_cols)
                .map(|c| {
                    (0..num_headers).any(|hr| {
                        anchors
                            .get(hr)
                            .and_then(|row| row.get(c))
                            .is_none_or(|&(ar, _)| ar == hr)
                            && cell_is_nested(hr, c)
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut parts = Vec::new();
        let mut total_bytes = 0usize;
        let mut nested_bytes = 0usize;
        for r in 0..n_data {
            let r0 = data(r, 0).trim();
            let r0_nested = cell_is_nested(num_headers + r, 0);
            for (c, col_name) in columns.iter().enumerate().skip(1) {
                let col = col_name.trim();
                let val = data(r, c).trim();
                let step = r0
                    .len()
                    .saturating_add(col.len())
                    .saturating_add(val.len())
                    .saturating_add(7);
                total_bytes = total_bytes.saturating_add(step);
                if table_depth > 0 {
                    if total_bytes > MAX_NESTED_TABLE_BYTES {
                        return flat_table_text(t);
                    }
                } else if total_bytes > triplet_budget {
                    return flat_table_text(t);
                } else if has_nested
                    && (r0_nested
                        || col_is_nested.get(c).copied().unwrap_or(false)
                        || cell_is_nested(num_headers + r, c))
                {
                    nested_bytes = nested_bytes.saturating_add(step);
                    if nested_bytes > MAX_NESTED_TABLE_BYTES {
                        return flat_table_text(t);
                    }
                }
                parts.push(format!("{r0}, {col} = {val}"));
            }
        }
        parts.join(". ")
    };
    if !text.is_empty() {
        return text;
    }

    // Last-resort flatten: the data rows' non-blank cells joined with '. '
    // (the header rows are the dataframe's columns, so they are not included).
    (0..n_data)
        .flat_map(|r| (0..num_cols).map(move |c| (r, c)))
        .map(|(r, c)| data(r, c).trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(". ")
}

/// docling's `MarkdownTableSerializer` under the chunking serializer (#1269):
/// the Markdown export's table ([`crate::markdown`]'s `render_table` — one
/// header row, docling-core#723's stacked-header flattening, tabulate's
/// padding and numeric right-alignment) over the cells' raw text, as the
/// chunking serializer neither escapes underscores nor HTML. A rich cell
/// prints its blocks, a nested table as a Markdown table of its own, which
/// the grid then folds onto one line.
fn markdown_table_text(t: &Table) -> String {
    markdown_table_text_inner(t, 0)
}

fn markdown_table_text_inner(t: &Table, table_depth: usize) -> String {
    let anchors = t.span_anchors();
    let mut rich_cache: HashMap<(usize, usize), (String, bool)> = HashMap::new();
    let mut grid = t.clone();
    grid.cell_blocks = None;
    for (ri, row) in grid.rows.iter_mut().enumerate() {
        for (ci, cell) in row.iter_mut().enumerate() {
            // The Markdown-fallback marks (#1205) go before the widths are
            // measured — the chunk text drops them.
            *cell = crate::fallback::strip_owned(cell_chunk_text_cached(
                t,
                &anchors,
                ri,
                ci,
                TableFormat::Markdown,
                table_depth,
                &mut rich_cache,
            ));
        }
    }
    if table_depth > 0 {
        let num_cols = grid.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut row_width = 4usize;
        for c in 0..num_cols {
            let col_max = grid
                .rows
                .iter()
                .map(|r| r.get(c).map_or(0, String::len))
                .max()
                .unwrap_or(0);
            row_width = row_width.saturating_add(col_max).saturating_add(3);
        }
        let est_bytes = row_width.saturating_mul(grid.rows.len().saturating_add(2));
        if est_bytes > MAX_NESTED_TABLE_BYTES {
            return flat_table_text(t);
        }
    }
    crate::markdown::render_table(&grid, false)
}

/// Split a markdown-flavoured text into docling's inline-item granularity: a
/// hyperlink / formatted span / inline formula is its own document item in
/// docling's model, with plain text runs between them. Returns the standalone
/// serialization of each item (`[text](url)`, `**bold**`, a formula re-wrapped
/// as `$$latex$$`, plain text), or a single-element vector when the text is one
/// uniform item. The single space docling's serializer inserts between inline
/// items is stripped from the adjacent plain runs.
fn inline_segments(md: &str) -> Vec<String> {
    inline_segments_tagged(md, &[])
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

/// Like [`inline_segments`], with each segment tagged `true` when it came from
/// plain (unmarked) text — those may still need splitting at run boundaries
/// invisible in markdown (underline, soft breaks).
///
/// `runs` are the node's structured inline runs (empty for a plain
/// paragraph). The flat text cannot tell an inline formula's `$…$` from a
/// literal dollar sign (`a bet of $5 … has won $6`, #1065), so a `$…$` span
/// is a formula only when it is one: when the node carries `formula` runs,
/// the span's LaTeX must be one of them; otherwise it must satisfy Pandoc's
/// `tex_math_dollars` delimiter rule ([`dollar_math_closer`]), which no
/// currency amount does.
fn inline_segments_tagged(md: &str, runs: &[crate::InlineRun]) -> Vec<(String, bool)> {
    if !md.contains(['[', '`', '*', '~', '$']) {
        return vec![(unescape_text(md), true)];
    }

    let formula_runs: HashSet<&str> = runs
        .iter()
        .filter(|r| r.formula)
        .map(|r| r.text.trim())
        .collect();
    let bytes = md.as_bytes();
    let n = bytes.len();

    let mut links = LinkIndex::new(md);
    let mut backticks = BacktickIndex::new(md);
    let mut marker_next = [NextSearch::Unknown; 4];
    let mut next_dollar = NextSearch::Unknown;
    let mut ws_cache = WsCache::default();

    let mut out: Vec<(String, bool)> = Vec::new();
    let mut plain = String::new();
    let mut after_span = false;

    fn flush(
        out: &mut Vec<(String, bool)>,
        plain: &mut String,
        before_span: bool,
        after_span: bool,
    ) {
        let mut s = plain.as_str();
        if after_span {
            s = s.strip_prefix(' ').unwrap_or(s);
        }
        if before_span {
            s = s.strip_suffix(' ').unwrap_or(s);
        }
        if !s.is_empty() {
            out.push((unescape_text(s), true));
        }
        plain.clear();
    }

    let mut i = 0;
    'scan: while i < n {
        match bytes[i] {
            // A hyperlink span (not an image): the whole `[text](url)` is one
            // item. The URL may itself contain balanced parentheses
            // (`/Duck_(film)`), so the closing `)` is found by paren depth.
            b'[' => {
                if let Some((close, endp)) = links.match_at(bytes, i) {
                    if let (Some(url), Some(label), Some(full)) = (
                        md.get(close + 2..endp),
                        md.get(i + 1..close),
                        md.get(i..=endp),
                    ) {
                        // An unsafe destination (`javascript:`, #860) is plain
                        // text, not a hyperlink item.
                        if !crate::hyperlink::is_safe_hyperlink(url) {
                            plain.push_str(label);
                            i = endp + 1;
                            continue 'scan;
                        }
                        flush(&mut out, &mut plain, true, after_span);
                        out.push((unescape_text(full), false));
                        i = endp + 1;
                        after_span = true;
                        continue 'scan;
                    }
                }
            }
            // An inline code span is a code item in docling's model, whose
            // standalone form is a fenced block; its backticks may run longer
            // than one (#859).
            b'`' => {
                if let Some((s, e, after)) = backticks.match_at(md, i, &mut ws_cache) {
                    if let Some(inner) = md.get(s..e) {
                        flush(&mut out, &mut plain, true, after_span);
                        out.push((
                            crate::markdown::code_fence("", &unescape_text(inner)),
                            false,
                        ));
                        i = after;
                        after_span = true;
                        continue 'scan;
                    }
                }
            }
            // A formatted span; longest markers first.
            b'*' | b'~' => {
                if let Some(rest) = md.get(i..) {
                    for (mi, marker) in ["***", "**", "*", "~~"].iter().enumerate() {
                        if rest.starts_with(marker) {
                            let mlen = marker.len();
                            if let Some(end) =
                                find_cached(md, i + mlen, marker, &mut marker_next[mi])
                            {
                                // A whitespace-only span (`* *` from a literal
                                // asterisk next to a real italic) is not a
                                // docling run: treat the marker as plain text.
                                if end > i + mlen && ws_cache.has_non_ws(md, i + mlen, end) {
                                    if let Some(span) = md.get(i..end + mlen) {
                                        flush(&mut out, &mut plain, true, after_span);
                                        out.push((unescape_text(span), false));
                                        i = end + mlen;
                                        after_span = true;
                                        continue 'scan;
                                    }
                                }
                            }
                            break;
                        }
                    }
                }
            }
            // A literal `$$` inside running text is not an inline formula; a
            // single `$…$` re-serializes standalone in display form.
            b'$' => {
                if bytes.get(i..).is_some_and(|rest| rest.starts_with(b"$$")) {
                    plain.push_str("$$");
                    i += 2;
                    continue 'scan;
                }
                let end = if formula_runs.is_empty() {
                    dollar_math_closer(md, i, &mut next_dollar)
                } else {
                    find_cached(md, i + 1, "$", &mut next_dollar).filter(|&end| {
                        md.get(i + 1..end)
                            .is_some_and(|latex| formula_runs.contains(latex.trim()))
                    })
                };
                if let Some(end) = end.filter(|&end| end > i + 1) {
                    if let Some(latex) = md.get(i + 1..end) {
                        flush(&mut out, &mut plain, true, after_span);
                        out.push((format!("$${latex}$$"), false));
                        i = end + 1;
                        after_span = true;
                        continue 'scan;
                    }
                }
            }
            _ => {}
        }
        let Some(ch) = md.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        plain.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut out, &mut plain, false, after_span);
    if out.is_empty() {
        out.push((unescape_text(md), true));
    }
    out
}

struct LinkClose {
    close: usize,
    bdepth: isize,
    url_end: Option<usize>,
}

/// Linear pre-scan of hyperlink `](` candidates so bracket balance and
/// balanced URL closing parentheses can be queried in O(1) amortized time.
struct LinkIndex {
    closes: Vec<LinkClose>,
    cursor: usize,
    scanned: usize,
    bdepth: isize,
}

impl LinkIndex {
    fn new(md: &str) -> Self {
        let mut closes = Vec::new();
        if md.contains('[') && md.contains("](") && md.contains(')') {
            let bytes = md.as_bytes();
            let mut active: Vec<(isize, usize)> = Vec::new();
            let mut bdepth = 0isize;
            let mut last_close_bdepth = 0isize;
            let mut pdepth = 0isize;
            for (k, &b) in bytes.iter().enumerate() {
                match b {
                    b'[' => bdepth += 1,
                    b']' => {
                        last_close_bdepth = bdepth;
                        bdepth -= 1;
                    }
                    b'(' => {
                        pdepth += 1;
                        if k > 0 && bytes[k - 1] == b']' {
                            let idx = closes.len();
                            closes.push(LinkClose {
                                close: k - 1,
                                bdepth: last_close_bdepth,
                                url_end: None,
                            });
                            active.push((pdepth, idx));
                        }
                    }
                    b')' => {
                        while active.last().is_some_and(|&(d, _)| d == pdepth) {
                            if let Some((_, idx)) = active.pop() {
                                closes[idx].url_end = Some(k);
                            }
                        }
                        pdepth -= 1;
                    }
                    _ => {}
                }
            }
        }
        Self {
            closes,
            cursor: 0,
            scanned: 0,
            bdepth: 0,
        }
    }

    fn match_at(&mut self, bytes: &[u8], i: usize) -> Option<(usize, usize)> {
        if bytes.get(i..).is_some_and(|rest| rest.starts_with(b"[](")) {
            return None;
        }
        while self.closes.get(self.cursor).is_some_and(|c| c.close <= i) {
            self.cursor += 1;
        }
        let candidate = self.closes.get(self.cursor)?;
        let endp = candidate.url_end?;
        while self.scanned < i {
            match bytes[self.scanned] {
                b'[' => self.bdepth += 1,
                b']' => self.bdepth -= 1,
                _ => {}
            }
            self.scanned += 1;
        }
        // The label may itself contain balanced brackets (`[[ 1 ]](#ref)` has
        // label `[ 1 ]`), but an unbalanced `[` is plain text preceding a real
        // link (`[ [*note*](url) ]`).
        (candidate.bdepth == self.bdepth + 1).then_some((candidate.close, endp))
    }
}

struct BacktickBucket {
    cursor: usize,
    starts: Vec<usize>,
}

/// Linear pre-scan of maximal backtick runs, indexed by exact length with a
/// monotonic cursor per length so code-span matching is O(n) total.
struct BacktickIndex {
    runs: Vec<(usize, usize)>,
    by_len: HashMap<usize, BacktickBucket>,
    cursor: usize,
}

impl BacktickIndex {
    fn new(md: &str) -> Self {
        let mut runs = Vec::new();
        let mut by_len: HashMap<usize, BacktickBucket> = HashMap::new();
        if md.contains('`') {
            let bytes = md.as_bytes();
            let n = bytes.len();
            let mut k = 0;
            while k < n {
                if bytes[k] == b'`' {
                    let start = k;
                    while k < n && bytes[k] == b'`' {
                        k += 1;
                    }
                    runs.push((start, k));
                    by_len
                        .entry(k - start)
                        .or_insert(BacktickBucket {
                            cursor: 0,
                            starts: Vec::new(),
                        })
                        .starts
                        .push(start);
                } else {
                    k += 1;
                }
            }
        }
        Self {
            runs,
            by_len,
            cursor: 0,
        }
    }

    fn match_at(
        &mut self,
        md: &str,
        i: usize,
        ws_cache: &mut WsCache,
    ) -> Option<(usize, usize, usize)> {
        while self
            .runs
            .get(self.cursor)
            .is_some_and(|&(_, run_end)| run_end <= i)
        {
            self.cursor += 1;
        }
        let &(_, run_end) = self.runs.get(self.cursor)?;
        let run_len = run_end - i;
        let bucket = self.by_len.get_mut(&run_len)?;
        while bucket
            .starts
            .get(bucket.cursor)
            .is_some_and(|&start| start < run_end)
        {
            bucket.cursor += 1;
        }
        let &k = bucket.starts.get(bucket.cursor)?;
        let (mut s, mut e) = (run_end, k);
        if e <= s || !ws_cache.has_non_ws(md, s, e) {
            return None;
        }
        // Mirror CommonMark's one-space padding strip from
        // `crate::markdown::code_span_bounds` (keep both in sync);
        // `has_non_ws` above already guarantees the span is not all padding.
        let bytes = md.as_bytes();
        if e - s >= 2
            && bytes
                .get(s)
                .is_some_and(|&b| crate::markdown::is_code_span_pad(b as char))
            && bytes
                .get(e - 1)
                .is_some_and(|&b| crate::markdown::is_code_span_pad(b as char))
        {
            s += 1;
            e -= 1;
        }
        Some((s, e, k + run_len))
    }
}

#[derive(Clone, Copy)]
enum NextSearch {
    Unknown,
    At(usize),
    None,
}

fn find_cached(md: &str, from: usize, pat: &str, state: &mut NextSearch) -> Option<usize> {
    match *state {
        NextSearch::At(pos) if pos >= from => return Some(pos),
        NextSearch::None => return None,
        _ => {}
    }
    match md.get(from..)?.find(pat) {
        Some(rel) => {
            let pos = from + rel;
            *state = NextSearch::At(pos);
            Some(pos)
        }
        None => {
            *state = NextSearch::None;
            None
        }
    }
}

/// Caches the most recently scanned all-whitespace byte window
/// `[blank_start, blank_end)`. When `end_is_non_ws` is true, the character at
/// `blank_end` is known to be non-whitespace. Overlapping checks (such as
/// `***`/`**`/`*` or adjacent backtick runs) reuse this window to avoid
/// rescanning whitespace and keep `inline_segments_tagged` linear overall.
#[derive(Default)]
struct WsCache {
    blank_start: usize,
    blank_end: usize,
    end_is_non_ws: bool,
}

impl WsCache {
    fn has_non_ws(&mut self, md: &str, s: usize, e: usize) -> bool {
        if s >= e {
            return false;
        }
        let scan_start = if s >= self.blank_start && s <= self.blank_end {
            if e <= self.blank_end {
                return false;
            }
            if self.end_is_non_ws {
                return true;
            }
            self.blank_end
        } else {
            s
        };
        let Some(slice) = md.get(scan_start..e) else {
            return false;
        };
        for (rel, ch) in slice.char_indices() {
            if !ch.is_whitespace() {
                self.blank_start = s;
                self.blank_end = scan_start + rel;
                self.end_is_non_ws = true;
                return true;
            }
        }
        if scan_start == self.blank_end && self.blank_start <= s {
            self.blank_end = e;
        } else {
            self.blank_start = s;
            self.blank_end = e;
            self.end_is_non_ws = false;
        }
        false
    }
}

/// The closing `$` of an inline formula opened at `open`, by Pandoc's
/// `tex_math_dollars` rule: the opener has a non-space character right after
/// it, the closer is the next `$`, has a non-space character right before it
/// and is not followed by a digit. `$5 riding … won $6` fails it twice (a
/// space before the second `$`, a digit after it), so a price is never a
/// formula, while `$x$`, `$a+b$` and `$E=mc^2$` still are.
fn dollar_math_closer(md: &str, open: usize, next_dollar: &mut NextSearch) -> Option<usize> {
    let first = md.get(open + 1..)?.chars().next()?;
    if first.is_whitespace() || first == '$' {
        return None;
    }
    let end = find_cached(md, open + 1, "$", next_dollar)?;
    let last = md.get(open + 1..end)?.chars().next_back()?;
    let before_ok = !last.is_whitespace();
    let after_ok = !md.as_bytes().get(end + 1).is_some_and(u8::is_ascii_digit);
    (before_ok && after_ok).then_some(end)
}

/// Split a plain markdown segment at run boundaries the markdown cannot show
/// (an underlined run, a `<sub>`/`<sup>` run): when a consecutive window of
/// two or more unmarked runs exactly covers the segment, each run is its own
/// document item.
fn split_plain_by_runs(segment: &str, runs: &[crate::InlineRun]) -> Option<Vec<String>> {
    let target = segment.trim();
    if target.is_empty() {
        return None;
    }
    let plainish =
        |r: &crate::InlineRun| !r.bold && !r.italic && !r.strike && !r.code && !r.formula;
    let fully_plain =
        |r: &crate::InlineRun| plainish(r) && !r.underline && r.script == crate::Script::Baseline;
    let unmarked: Vec<(&str, bool)> = runs
        .iter()
        .filter(|r| plainish(r))
        .map(|r| (r.text.as_str(), fully_plain(r)))
        .collect();
    for start in 0..unmarked.len() {
        let mut rest = target;
        let mut taken: Vec<(String, bool)> = Vec::new();
        for (t, fully) in &unmarked[start..] {
            let t = t.trim();
            if t.is_empty() {
                continue;
            }
            match rest.strip_prefix(t) {
                Some(r) => {
                    taken.push((unescape_text(t), *fully));
                    rest = r.trim_start();
                    if rest.is_empty() {
                        break;
                    }
                }
                None => break,
            }
        }
        if rest.is_empty() && taken.len() >= 2 {
            // Consecutive fully-plain pieces (no underline / sub / sup) are one
            // annotation in docling's model — `simplify_text_elements` merges
            // them joined with a space, so they never split between themselves.
            // Only an underline / sub / sup run is a genuine boundary.
            let mut merged: Vec<(String, bool)> = Vec::new();
            for (t, fully) in taken {
                match merged.last_mut() {
                    Some((last, true)) if fully => {
                        last.push(' ');
                        last.push_str(&t);
                    }
                    _ => merged.push((t, fully)),
                }
            }
            if merged.len() >= 2 {
                return Some(merged.into_iter().map(|(t, _)| t).collect());
            }
            return None;
        }
    }
    None
}

/// A table cell's text for the triplet/markdown serializer, memoizing rich
/// cell anchors in `rich_cache` so a spanned rich cell is rendered at most
/// once per unique `(anchor_row, anchor_col)`.
fn cell_chunk_text_cached(
    t: &Table,
    anchors: &[Vec<(usize, usize)>],
    r: usize,
    c: usize,
    tables: TableFormat,
    table_depth: usize,
    rich_cache: &mut HashMap<(usize, usize), (String, bool)>,
) -> String {
    // A rich cell's blocks live on its anchor; every position it covers
    // reads them (docling-core#857, #777).
    let (ar, ac) = anchors
        .get(r)
        .and_then(|row| row.get(c))
        .copied()
        .unwrap_or((r, c));
    if let Some(blocks) = t
        .cell_blocks
        .as_ref()
        .and_then(|b| b.get(ar))
        .and_then(|row| row.get(ac))
        .filter(|b| !b.is_empty())
    {
        if let Some((cached, _)) = rich_cache.get(&(ar, ac)) {
            return cached.clone();
        }
        let mut has_nested = false;
        let rendered = cell_blocks_chunk_text(blocks, tables, table_depth, &mut has_nested);
        rich_cache.insert((ar, ac), (rendered.clone(), has_nested));
        return rendered;
    }
    let flat = t
        .rows
        .get(r)
        .and_then(|row| row.get(c))
        .map(String::as_str)
        .unwrap_or("");
    unescape_text(flat)
        .replace("<!-- image -->", "")
        .trim()
        .to_string()
}

fn cell_blocks_chunk_text(
    blocks: &[Node],
    tables: TableFormat,
    table_depth: usize,
    has_nested: &mut bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        // A run of list items is one list, serialized as one part.
        let run = blocks[i..]
            .iter()
            .take_while(|n| matches!(n, Node::ListItem { .. }))
            .count();
        let part = if run > 0 {
            render_list(&blocks[i..i + run])
        } else {
            block_chunk_text(&blocks[i], tables, table_depth, 0, has_nested)
        };
        i += run.max(1);
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts.join("\n\n")
}

/// One block of a rich cell, serialized for chunking.
fn block_chunk_text(
    node: &Node,
    tables: TableFormat,
    table_depth: usize,
    node_depth: usize,
    has_nested: &mut bool,
) -> String {
    if node_depth > MAX_BLOCK_CHUNK_DEPTH {
        return String::new();
    }
    match node {
        Node::Paragraph { text } | Node::ListText { text, .. } => unescape_text(text),
        Node::LabeledText {
            text,
            level: Some(_),
            ..
        } => unescape_text(text),
        Node::LabeledText { .. } => block_chunk_text(
            &node.labeled_as_paragraph(),
            tables,
            table_depth,
            node_depth + 1,
            has_nested,
        ),
        Node::InlineGroup { md_text, .. } => unescape_text(md_text),
        Node::Code { language, text, .. } => crate::markdown::code_fence(
            &crate::markdown::fence_language(language.as_deref()),
            &unescape_text(text),
        ),
        Node::Table(inner) => {
            *has_nested = true;
            if table_depth >= MAX_RICH_TABLE_DEPTH {
                flat_table_text(inner)
            } else {
                match tables {
                    TableFormat::Triplet => triplet_table_text_inner(inner, table_depth + 1),
                    TableFormat::Markdown => markdown_table_text_inner(inner, table_depth + 1),
                }
            }
        }
        Node::Picture { caption, .. } => caption
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(unescape_text)
            .unwrap_or_default(),
        // A chart in a cell (a spreadsheet's chart anchored in a cell): its
        // caption, humanized class and data grid, as the chart's own chunk
        // has them. Without this arm the cell — and a table that is nothing
        // but that cell — chunked to nothing.
        Node::Chart {
            kind,
            table,
            caption,
            ..
        } => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(c) = caption.as_deref().filter(|c| !c.is_empty()) {
                parts.push(unescape_text(c));
            }
            parts.push(humanize_label(kind));
            let grid = crate::markdown::render_table(table, false);
            if !grid.is_empty() {
                parts.push(unescape_text(&grid));
            }
            parts.join("\n\n")
        }
        Node::ListItem {
            ordered,
            number,
            text,
            ..
        } => {
            let marker = if *ordered {
                format!("{number}.")
            } else {
                "-".to_string()
            };
            format!("{marker} {}", unescape_text(text))
        }
        Node::CheckboxItem { checked, text } => {
            let mark = if *checked { "- [x] " } else { "- [ ] " };
            format!("{mark}{}", unescape_text(text))
        }
        Node::Heading { text, .. } => unescape_text(text),
        Node::Located { inner, .. }
        | Node::Prov { inner, .. }
        | Node::Track { inner, .. }
        | Node::ScriptText { inner, .. }
        | Node::Commented { inner, .. } => {
            block_chunk_text(inner, tables, table_depth, node_depth + 1, has_nested)
        }
        Node::Group { layer: Some(_), .. } => String::new(),
        Node::Group { children, .. } | Node::TrackItem { children, .. } => children
            .iter()
            .map(|n| block_chunk_text(n, tables, table_depth, node_depth + 1, has_nested))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Reverse the model's baked markdown text escaping — same mapping as the JSON
/// exporter (docling chunks carry raw text).
fn unescape_text(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("\\_", "_")
}

// ---------------------------------------------------------------------------
// Hybrid chunker
// ---------------------------------------------------------------------------

/// Token counting for [`HybridChunker`] — docling's `BaseTokenizer`.
pub trait ChunkTokenizer {
    /// Number of tokens in `text` (no special tokens).
    fn count_tokens(&self, text: &str) -> usize;
    /// The chunk budget (docling's `max_tokens`, e.g. 256 for MiniLM).
    fn max_tokens(&self) -> usize;
}

/// Tokenization-aware chunker on top of [`HierarchicalChunker`] — docling's
/// `HybridChunker` with default parameters (`merge_peers`,
/// `repeat_table_header` on; `omit_header_on_overflow` off).
pub struct HybridChunker<T: ChunkTokenizer> {
    tokenizer: T,
    merge_peers: bool,
    tables: TableFormat,
}

impl<T: ChunkTokenizer> HybridChunker<T> {
    pub fn new(tokenizer: T) -> Self {
        Self {
            tokenizer,
            merge_peers: true,
            tables: TableFormat::Triplet,
        }
    }

    /// Disable merging of undersized same-heading neighbours.
    pub fn with_merge_peers(mut self, merge_peers: bool) -> Self {
        self.merge_peers = merge_peers;
        self
    }

    /// Print the tables as `tables` says (#1269; triplets by default) —
    /// docling's `HybridChunker` with `serializer_provider` handing out a
    /// `ChunkingDocSerializer(table_serializer=MarkdownTableSerializer())`
    /// for [`TableFormat::Markdown`].
    pub fn with_table_format(mut self, tables: TableFormat) -> Self {
        self.tables = tables;
        self
    }

    pub fn max_tokens(&self) -> usize {
        self.tokenizer.max_tokens()
    }

    /// The tokenizer the chunks are budgeted with — docling's
    /// `HybridChunker.tokenizer`, which docling-serve counts each chunk's
    /// `num_tokens` with (#1259).
    pub fn tokenizer(&self) -> &T {
        &self.tokenizer
    }

    /// Chunk the document.
    pub fn chunk(&self, doc: &DoclingDocument) -> Vec<DocChunk> {
        let mut chunks = Vec::new();
        self.chunk_with(doc, &mut |c| {
            chunks.push(c);
            true
        });
        chunks
    }

    /// Stream the chunks: each hierarchical chunk is split against the token
    /// budget as the document walk produces it, and the peer merge flushes a
    /// merged chunk to `sink` as soon as its window closes (a chunk with
    /// different headings arrives, or the budget fills). A `false` return from
    /// `sink` cancels the chunking. [`Self::chunk`] is this with a collecting
    /// sink — the chunks and their order are identical.
    pub fn chunk_with(&self, doc: &DoclingDocument, sink: &mut dyn FnMut(DocChunk) -> bool) {
        // The refs are mapped onto the JSON export last, on the chunks as
        // emitted: the splitting re-serializes the walk's items (#1041).
        let mut mapper = RefMapper::new(&doc.export_to_json_value(), own_refs(doc));
        let sink = &mut |c: DocChunk| sink(mapper.remap(c));
        let mut merger = PeerMerger::default();
        let mut alive = true;
        HierarchicalChunker::walk_nodes(doc, self.tables, &mut |c| {
            for split in self.split_by_doc_items(c) {
                if !alive {
                    return false;
                }
                alive = self.split_using_plain_text(split, &mut |chunk| {
                    if !alive {
                        return false;
                    }
                    alive = if self.merge_peers {
                        self.merge_push(&mut merger, chunk, sink)
                    } else {
                        sink(chunk)
                    };
                    alive
                });
                if !alive {
                    return false;
                }
            }
            alive
        });
        if alive {
            self.merge_flush(&mut merger, sink);
        }
    }

    fn count_chunk_tokens(&self, chunk: &DocChunk) -> usize {
        self.tokenizer.count_tokens(&contextualize(chunk))
    }

    /// Count tokens for the contextualized merge of `chunks` without cloning
    /// `headings` or `doc_items` (avoiding `merged_chunk` allocations on probes).
    fn count_merged_tokens<'a>(&self, chunks: impl Iterator<Item = &'a DocChunk>) -> usize {
        let mut buf = String::new();
        let mut first = true;
        for c in chunks {
            if first {
                if let Some(headings) = &c.headings {
                    for h in headings {
                        buf.push_str(h);
                        buf.push('\n');
                    }
                }
                first = false;
            } else {
                buf.push('\n');
            }
            buf.push_str(&c.text);
        }
        self.tokenizer.count_tokens(&buf)
    }

    /// docling's `_make_chunk_from_doc_items`: single-item chunks keep their
    /// text; multi-item windows re-join the items' standalone serializations.
    fn window_chunk(&self, chunk: &DocChunk, start: usize, end: usize) -> DocChunk {
        let doc_items: Vec<ChunkItem> = chunk.doc_items[start..=end].to_vec();
        let text = if chunk.doc_items.len() == 1 {
            chunk.text.clone()
        } else {
            doc_items
                .iter()
                .filter(|it| !it.text.is_empty())
                .map(|it| it.text.as_ref())
                .collect::<Vec<_>>()
                .join("\n")
        };
        DocChunk {
            text,
            headings: chunk.headings.clone(),
            doc_items,
        }
    }

    fn split_by_doc_items(&self, chunk: DocChunk) -> Vec<DocChunk> {
        if chunk.doc_items.is_empty() {
            return vec![chunk];
        }
        let max = self.max_tokens();
        let num_items = chunk.doc_items.len();
        let mut chunks = Vec::new();
        let mut window_start = 0usize;
        let mut window_end = 0usize; // inclusive
        while window_end < num_items {
            let mut new_chunk = self.window_chunk(&chunk, window_start, window_end);
            if self.count_chunk_tokens(&new_chunk) <= max {
                if window_end < num_items - 1 {
                    window_end += 1;
                    continue;
                } else {
                    window_end = num_items; // last loop
                }
            } else if window_start == window_end {
                // One item that doesn't fit: keep it; the plain-text splitter
                // takes over.
                window_end += 1;
                window_start = window_end;
            } else {
                // The window without its last item fit; flush that and start a
                // new window at the current item.
                new_chunk = self.window_chunk(&chunk, window_start, window_end - 1);
                window_start = window_end;
            }
            chunks.push(new_chunk);
        }
        chunks
    }

    fn split_using_plain_text(
        &self,
        chunk: DocChunk,
        emit: &mut dyn FnMut(DocChunk) -> bool,
    ) -> bool {
        let total = self.count_chunk_tokens(&chunk);
        let max = self.max_tokens();
        if total <= max {
            return emit(chunk);
        }
        let text_len = self.tokenizer.count_tokens(&chunk.text);
        let other_len = total - text_len;
        if other_len >= max {
            // Headings alone exceed the budget: drop them and retry.
            let stripped = DocChunk {
                headings: None,
                ..chunk
            };
            return self.split_using_plain_text(stripped, emit);
        }
        let available = max - other_len;

        let heading_prefix: Option<String> =
            chunk.headings.as_ref().filter(|h| !h.is_empty()).map(|h| {
                let mut s = h.join("\n");
                s.push('\n');
                s
            });
        let max_overflow = |segments: &[String]| -> usize {
            let mut buf = String::new();
            segments
                .iter()
                .map(|s| {
                    let count = if let Some(prefix) = &heading_prefix {
                        buf.clear();
                        buf.push_str(prefix);
                        buf.push_str(s);
                        self.tokenizer.count_tokens(&buf)
                    } else {
                        self.tokenizer.count_tokens(s)
                    };
                    count.saturating_sub(max)
                })
                .max()
                .unwrap_or(0)
        };
        let one_table =
            chunk.doc_items.len() == 1 && chunk.doc_items[0].kind == ChunkItemKind::Table;
        if one_table && self.tables == TableFormat::Markdown {
            // docling-core's `_split_using_plain_text` over `segment`'s
            // table path (#1269): the header repeats atop every piece, and
            // the budget shrinks by the observed overflow until every
            // contextualized piece fits.
            let mut budget = available;
            while budget > 0 {
                let segments = markdown_table::segment(&chunk.text, budget, &self.tokenizer);
                let overflow = max_overflow(&segments);
                if overflow == 0 {
                    return emit_split_chunks(segments, chunk.headings, chunk.doc_items, emit);
                }
                budget = budget.saturating_sub(overflow);
            }
            // The heading path leaves no room: drop it and retry, as text.
            if chunk.headings.is_some() {
                return self.split_using_plain_text(
                    DocChunk {
                        headings: None,
                        ..chunk
                    },
                    emit,
                );
            }
            let segments = markdown_table::segment(&chunk.text, max, &self.tokenizer);
            return emit_split_chunks(segments, chunk.headings, chunk.doc_items, emit);
        }
        if one_table {
            // Table: split line-based. The triplet serializer has no header
            // lines, so this is a line-preserving split of the table text.
            // docling-core ≥ 2.103 (docling-core#690, docling.rs#987) budgets
            // the pieces at `available` (the window minus the heading path),
            // like text, and re-splits with a smaller budget when a piece's
            // `contextualize()` still overshoots — token counts are not
            // additive, so the subtraction alone can leave a piece a token
            // or two over. (≤ 2.102 packed the full window, so every piece
            // overran by the heading length — a deliberate fix here.)
            let lines: Vec<&str> = chunk
                .text
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();
            let mut tok_cache: HashMap<&str, usize> = HashMap::new();
            let mut budget = available;
            loop {
                let segments =
                    line_chunk_text_cached(&lines, &self.tokenizer, budget, &mut tok_cache);
                let overflow = max_overflow(&segments);
                if overflow == 0 || budget <= overflow {
                    return emit_split_chunks(segments, chunk.headings, chunk.doc_items, emit);
                }
                budget -= overflow;
            }
        }
        let segments = semchunk(&chunk.text, available, &self.tokenizer);
        emit_split_chunks(segments, chunk.headings, chunk.doc_items, emit)
    }

    /// One step of docling's `_merge_chunks_with_matching_metadata`, streamed:
    /// extend the window with `chunk` when its headings match the window's and
    /// the merged window stays within budget, otherwise flush the window to
    /// `sink` and start a new one at `chunk`. Returns `false` once the sink
    /// cancels.
    ///
    /// Linear, as docling-core 2.102 has it (docling-core#823, #782): each
    /// chunk's text is counted once, the window grows on a running estimate
    /// (text tokens, the delimiter's cost, the headings' overhead), an exact
    /// count of the merged window runs only where the estimate overflows, and
    /// the final window is verified exactly — shrunk back to the largest one
    /// that fits when the estimate under-counted, the chunks it gives up
    /// starting the next window. Rebuilding and re-tokenizing the whole window
    /// for every chunk was quadratic in the window's length.
    fn merge_push(
        &self,
        m: &mut PeerMerger,
        chunk: DocChunk,
        sink: &mut dyn FnMut(DocChunk) -> bool,
    ) -> bool {
        self.merge_feed(m, VecDeque::from([(chunk, None)]), sink)
    }

    /// Feed chunks (with their text token count when already known) to the
    /// merge window, closing it whenever a chunk cannot join.
    fn merge_feed(
        &self,
        m: &mut PeerMerger,
        mut pending: VecDeque<(DocChunk, Option<usize>)>,
        sink: &mut dyn FnMut(DocChunk) -> bool,
    ) -> bool {
        while let Some((chunk, tokens)) = pending.pop_front() {
            let tokens = tokens.unwrap_or_else(|| self.tokenizer.count_tokens(&chunk.text));
            if let Err(chunk) = self.merge_extend(m, chunk, tokens) {
                let (alive, rest) = self.merge_close(m, sink);
                if !alive {
                    return false;
                }
                pending.push_front((chunk, Some(tokens)));
                for item in rest.into_iter().rev() {
                    pending.push_front(item);
                }
            }
        }
        true
    }

    /// Add `chunk` (of `tokens` text tokens) to the window, or hand it back
    /// when its headings differ or the window would overflow.
    fn merge_extend(
        &self,
        m: &mut PeerMerger,
        chunk: DocChunk,
        tokens: usize,
    ) -> Result<(), DocChunk> {
        let max = self.max_tokens() as i64;
        if m.window.is_empty() {
            // The headings' overhead around the joined text is shared by every
            // candidate of this window (it may be negative).
            let overhead = if chunk.headings.as_ref().is_none_or(Vec::is_empty) {
                0
            } else if let Some((_, cached)) = m
                .last_overhead
                .as_ref()
                .filter(|(h, _)| *h == chunk.headings)
            {
                *cached
            } else {
                let ov = self.count_chunk_tokens(&chunk) as i64 - tokens as i64;
                m.last_overhead = Some((chunk.headings.clone(), ov));
                ov
            };
            m.overhead = overhead;
            m.running = tokens as i64;
            m.window.push((chunk, tokens));
            return Ok(());
        }
        if chunk.headings != m.window[0].0.headings {
            return Err(chunk);
        }
        let delim = *m.delim.get_or_insert_with(|| {
            // `_estimate_delimiter_tokens`: what joining two texts adds.
            let t = &self.tokenizer;
            t.count_tokens("a\nb") as i64 - t.count_tokens("a") as i64 - t.count_tokens("b") as i64
        });
        m.running += tokens as i64 + delim;
        if m.running + m.overhead > max {
            let exact =
                self.count_merged_tokens(m.window.iter().map(|(c, _)| c).chain([&chunk])) as i64;
            if exact > max {
                return Err(chunk);
            }
            // The estimate overshot; re-anchor it on the exact count.
            m.running = exact - m.overhead;
        }
        m.window.push((chunk, tokens));
        Ok(())
    }

    /// Close the window: verify it exactly, shrinking it back to the largest
    /// prefix that fits, emit that (a single chunk unchanged), and return the
    /// chunks given up, which start the next window.
    fn merge_close(
        &self,
        m: &mut PeerMerger,
        sink: &mut dyn FnMut(DocChunk) -> bool,
    ) -> (bool, Vec<(DocChunk, Option<usize>)>) {
        if m.window.is_empty() {
            return (true, Vec::new());
        }
        let max = self.max_tokens();
        let mut fit = m.window.len() - 1;
        while fit > 0 && self.count_merged_tokens(m.window[..=fit].iter().map(|(c, _)| c)) > max {
            fit -= 1;
        }
        let rest = m
            .window
            .split_off(fit + 1)
            .into_iter()
            .map(|(c, t)| (c, Some(t)))
            .collect();
        let out = if m.window.len() == 1 {
            m.window.pop().expect("single-chunk window").0
        } else {
            let merged = merged_chunk(m.window.iter().map(|(c, _)| c));
            m.window.clear();
            merged
        };
        (sink(out), rest)
    }

    /// Flush the merge window at the end of the stream (feeding back what a
    /// shrunk window gave up). Returns `false` once the sink cancels.
    fn merge_flush(&self, m: &mut PeerMerger, sink: &mut dyn FnMut(DocChunk) -> bool) -> bool {
        while !m.window.is_empty() {
            let (alive, rest) = self.merge_close(m, sink);
            if !alive || !self.merge_feed(m, rest.into(), sink) {
                return false;
            }
        }
        true
    }
}

/// docling's merged peer chunk: the texts joined by `\n`, every chunk's doc
/// items, the first chunk's headings.
fn merged_chunk<'a>(chunks: impl Iterator<Item = &'a DocChunk> + Clone) -> DocChunk {
    let mut first = chunks.clone();
    DocChunk {
        text: chunks
            .clone()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        headings: first.next().and_then(|c| c.headings.clone()),
        doc_items: chunks.flat_map(|c| c.doc_items.iter().cloned()).collect(),
    }
}

/// The in-flight peer-merge window of [`HybridChunker::chunk_with`]: the
/// window's chunks with their text token counts, the running token estimate
/// of the joined text, the window's headings overhead, and the delimiter's
/// token cost (measured once).
#[derive(Default)]
struct PeerMerger {
    window: Vec<(DocChunk, usize)>,
    running: i64,
    overhead: i64,
    delim: Option<i64>,
    last_overhead: Option<(Option<Vec<String>>, i64)>,
}

/// Stream split text segments back into [`DocChunk`]s one at a time, moving
/// `headings` and `doc_items` into the final chunk to avoid one unnecessary
/// clone while preserving each `ChunkItem`'s text (shared via `Arc<str>`).
/// Returns `false` if `emit` cancels.
fn emit_split_chunks(
    segments: Vec<String>,
    mut headings: Option<Vec<String>>,
    mut doc_items: Vec<ChunkItem>,
    emit: &mut dyn FnMut(DocChunk) -> bool,
) -> bool {
    if segments.is_empty() {
        return true;
    }
    let last = segments.len() - 1;
    for (i, text) in segments.into_iter().enumerate() {
        let chunk = if i == last {
            DocChunk {
                text,
                headings: headings.take(),
                doc_items: std::mem::take(&mut doc_items),
            }
        } else {
            DocChunk {
                text,
                headings: headings.clone(),
                doc_items: doc_items.clone(),
            }
        };
        if !emit(chunk) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Line-based token chunking (docling's LineBasedTokenChunker, empty prefix)
// ---------------------------------------------------------------------------

/// `str::floor_char_boundary` compatible with `docling-core`'s MSRV (1.85).
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// `str::ceil_char_boundary` compatible with `docling-core`'s MSRV (1.85).
fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

enum TokenFit {
    /// The entire slice fits within `limit` with exact token count.
    All(usize),
    /// `text[..lo]` fits (`<= limit`, or `lo == 0`) while `text[..hi]` exceeds
    /// `limit`, with `0 <= lo < hi <= text.len()` both valid UTF-8 char boundaries.
    Exceeds { lo: usize, hi: usize },
}

/// Exponentially probe `text` from `hint` to either confirm the whole slice
/// fits within `limit` or bracket the split point in `[lo, hi]`.
fn count_tokens_cached<'a, T: ChunkTokenizer>(
    text: &'a str,
    tok: &T,
    cache: &mut HashMap<&'a str, usize>,
) -> usize {
    if let Some(&n) = cache.get(text) {
        return n;
    }
    let n = tok.count_tokens(text);
    cache.insert(text, n);
    n
}

fn gallop_token_limit<'a, T: ChunkTokenizer>(
    text: &'a str,
    limit: usize,
    tok: &T,
    hint: usize,
    cache: &mut HashMap<&'a str, usize>,
) -> TokenFit {
    if text.is_empty() {
        let n = count_tokens_cached("", tok, cache);
        return if n <= limit {
            TokenFit::All(n)
        } else {
            TokenFit::Exceeds { lo: 0, hi: 0 }
        };
    }
    let mut lo = 0usize;
    let mut probe = ceil_char_boundary(text, hint.max(1).min(text.len()));
    loop {
        let count = count_tokens_cached(text.get(..probe).unwrap_or(text), tok, cache);
        if count > limit {
            // Bounded heuristic covering only the final doubling step: guards
            // near-end slices against minor non-monotonicity of BPE/WordPiece
            // tokenizers when `probe` cuts mid-word close to the end.
            if probe < text.len() && text.len() <= probe.saturating_mul(2) {
                let full = count_tokens_cached(text, tok, cache);
                if full <= limit {
                    return TokenFit::All(full);
                }
            }
            return TokenFit::Exceeds { lo, hi: probe };
        }
        if probe == text.len() {
            return TokenFit::All(count);
        }
        lo = probe;
        let next = probe.saturating_mul(2).min(text.len());
        probe = ceil_char_boundary(text, next);
        if probe <= lo {
            probe = text.len();
        }
    }
}

/// Pack lines into chunks of at most `max_tokens`, splitting a line only when
/// it exceeds the budget on its own — docling's `LineBasedTokenChunker
/// .chunk_text` with an empty prefix (which is what the triplet table
/// serializer yields), preserving the `\n` it prepends to a carried-over
/// segment of an oversized line.
///
/// Uses exponential galloping and bounded bisect over `&str` slices to stay
/// linear-time on large newline-free triplet tables. Output matches docling's
/// full-remainder `len / 2` bisect identically for monotone tokenizers; for
/// non-monotone WordPiece/BPE tokenizers (where cutting mid-word can
/// temporarily increase token count), probing different prefixes may shift a
/// split boundary by a word while keeping every chunk within budget, lossless,
/// and space-aligned when spaces are available. See `docs/MIGRATION.md`.
#[cfg(test)]
fn line_chunk_text<T: ChunkTokenizer>(lines: &[&str], tok: &T, max_tokens: usize) -> Vec<String> {
    let mut cache: HashMap<&str, usize> = HashMap::new();
    line_chunk_text_cached(lines, tok, max_tokens, &mut cache)
}

fn line_chunk_text_cached<'a, T: ChunkTokenizer>(
    lines: &[&'a str],
    tok: &T,
    max_tokens: usize,
    cache: &mut HashMap<&'a str, usize>,
) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    let mut hint = max_tokens.saturating_mul(4).max(16);

    for &line in lines {
        let mut remaining = line;
        loop {
            let available = max_tokens.saturating_sub(current_len);
            match gallop_token_limit(remaining, max_tokens, tok, hint, cache) {
                TokenFit::All(line_tokens) => {
                    if line_tokens <= available {
                        current.push_str(remaining);
                        current_len += line_tokens;
                    } else {
                        chunks.push(std::mem::take(&mut current));
                        current.push_str(remaining);
                        current_len = line_tokens;
                    }
                    break;
                }
                TokenFit::Exceeds { lo, hi } => {
                    // Too large even for an empty chunk: split off what fits.
                    let search_lo = if available == max_tokens { lo } else { 0 };
                    let (mut take, mut rest) = split_by_token_limit_in_range(
                        remaining, available, tok, search_lo, hi, cache,
                    );
                    if take.is_empty() {
                        if rest.is_empty() {
                            break;
                        }
                        let first_len = rest.chars().next().map_or(0, char::len_utf8);
                        if let Some((head, tail)) = rest.split_at_checked(first_len) {
                            take = head;
                            rest = tail;
                        }
                    }
                    if available == max_tokens {
                        hint = take.len().max(16);
                    }
                    current.push('\n');
                    current.push_str(take);
                    chunks.push(std::mem::take(&mut current));
                    current_len = 0;
                    remaining = rest;
                    if remaining.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Binary-search the longest UTF-8 char-boundary prefix of `text` within
/// `token_limit` tokens in `[lo, hi]`, preferring to break at the last ASCII
/// space — docling's `split_by_token_limit`.
fn split_by_token_limit_in_range<'a, T: ChunkTokenizer>(
    text: &'a str,
    token_limit: usize,
    tok: &T,
    mut lo: usize,
    mut hi: usize,
    cache: &mut HashMap<&'a str, usize>,
) -> (&'a str, &'a str) {
    if token_limit == 0 || text.is_empty() {
        return ("", text);
    }
    while lo < hi {
        let Some(ch) = text.get(lo..).and_then(|s| s.chars().next()) else {
            break;
        };
        let next = lo + ch.len_utf8();
        if next >= hi {
            break;
        }
        let mut mid = floor_char_boundary(text, lo + (hi - lo) / 2);
        if mid <= lo {
            mid = next;
        }
        if text
            .get(..mid)
            .is_some_and(|head| count_tokens_cached(head, tok, cache) <= token_limit)
        {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        return ("", text);
    }
    let mut best_idx = lo;
    // Snap back to the last space, if that leaves a non-empty head.
    if let Some(pos) = text.get(..best_idx).and_then(|head| head.rfind(' ')) {
        if pos > 0 {
            best_idx = pos;
        }
    }
    text.split_at_checked(best_idx).unwrap_or(("", text))
}

// ---------------------------------------------------------------------------
// semchunk port (the plain-text splitter HybridChunker delegates to)
// ---------------------------------------------------------------------------

/// Semantically meaningful non-whitespace splitters, most desirable first.
const NON_WS_SPLITTERS: &[&str] = &[
    ".", "?", "!", "*", ";", ",", "(", ")", "[", "]", "\u{201c}", "\u{201d}", "\u{2018}",
    "\u{2019}", "'", "\"", "`", ":", "\u{2014}", "\u{2026}", "/", "\\", "\u{2013}", "&", "-",
];

/// Split `text` into chunks of at most `chunk_size` tokens using the most
/// semantically meaningful splitter available — the `semchunk` algorithm
/// docling's HybridChunker delegates plain-text splitting to.
pub fn semchunk<T: ChunkTokenizer>(text: &str, chunk_size: usize, tok: &T) -> Vec<String> {
    let mut cache: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut counter = |s: &str| -> usize {
        if let Some(n) = cache.get(s) {
            return *n;
        }
        let n = tok.count_tokens(s);
        cache.insert(s.to_string(), n);
        n
    };
    let chunks = semchunk_rec(text, chunk_size, &mut counter);
    // top-level: drop empty / all-whitespace chunks
    chunks
        .into_iter()
        .filter(|c| !c.is_empty() && !c.chars().all(char::is_whitespace))
        .collect()
}

/// One recursion level of semchunk: split, merge windows back up to size, and
/// recurse into oversized splits.
fn semchunk_rec(
    text: &str,
    chunk_size: usize,
    counter: &mut dyn FnMut(&str) -> usize,
) -> Vec<String> {
    let (splitter, splitter_is_ws, splits) = split_text(text);

    let split_lens: Vec<usize> = splits.iter().map(|s| s.chars().count()).collect();
    let mut cum_lens = Vec::with_capacity(splits.len() + 1);
    cum_lens.push(0usize);
    for l in &split_lens {
        cum_lens.push(cum_lens.last().unwrap() + l);
    }
    let num_splits_plus_one = splits.len() + 1;

    let mut chunks: Vec<String> = Vec::new();
    let mut skips: std::collections::HashSet<usize> = std::collections::HashSet::new();

    for i in 0..splits.len() {
        if skips.contains(&i) {
            continue;
        }
        let split = &splits[i];
        if counter(split) > chunk_size {
            let inner = semchunk_rec(split, chunk_size, counter);
            chunks.extend(inner);
        } else {
            let (end, merged) = merge_splits(
                &splits,
                &cum_lens,
                chunk_size,
                &splitter,
                counter,
                i,
                num_splits_plus_one,
            );
            for j in (i + 1)..end {
                skips.insert(j);
            }
            chunks.push(merged);
        }
        // Re-attach a non-whitespace splitter to the last chunk (or emit it as
        // its own chunk if it doesn't fit).
        let is_last = i == splits.len() - 1 || ((i + 1)..splits.len()).all(|j| skips.contains(&j));
        if !splitter_is_ws && !is_last {
            let with_splitter = format!(
                "{}{}",
                chunks.last().map(String::as_str).unwrap_or(""),
                splitter
            );
            if counter(&with_splitter) <= chunk_size {
                if let Some(last) = chunks.last_mut() {
                    *last = with_splitter;
                } else {
                    chunks.push(with_splitter);
                }
            } else {
                chunks.push(splitter.clone());
            }
        }
    }
    chunks
}

/// docling/semchunk's `merge_splits`: extend the window with a cum-length-guided
/// binary search until the token budget is hit.
fn merge_splits(
    splits: &[String],
    cum_lens: &[usize],
    chunk_size: usize,
    splitter: &str,
    counter: &mut dyn FnMut(&str) -> usize,
    start: usize,
    high_init: usize,
) -> (usize, String) {
    let mut average = 0.2f64;
    let mut low = start;
    let mut high = high_init;
    let offset = cum_lens[start];
    let mut target = offset as f64 + (chunk_size as f64 * average);

    while low < high {
        let i = bisect_left(cum_lens, target, low, high);
        let midpoint = i.min(high - 1);
        let joined = splits[start..midpoint.max(start)].join(splitter);
        let tokens = counter(&joined);
        let local_cum = cum_lens[midpoint] - offset;
        if local_cum > 0 && tokens > 0 {
            average = local_cum as f64 / tokens as f64;
            target = offset as f64 + (chunk_size as f64 * average);
        }
        if tokens > chunk_size {
            high = midpoint;
        } else {
            low = midpoint + 1;
        }
    }
    let end = low - 1;
    (end, splits[start..end.max(start)].join(splitter))
}

fn bisect_left(sorted: &[usize], target: f64, mut low: usize, mut high: usize) -> usize {
    while low < high {
        let mid = (low + high) / 2;
        if (sorted[mid] as f64) < target {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

/// semchunk's `_split_text`: pick the most desirable splitter present.
fn split_text(text: &str) -> (String, bool, Vec<String>) {
    // Longest run of newlines/carriage returns.
    if text.contains('\n') || text.contains('\r') {
        let splitter = longest_run(text, |c| c == '\n' || c == '\r');
        return (splitter.clone(), true, split_on(text, &splitter));
    }
    // Longest run of tabs.
    if text.contains('\t') {
        let splitter = longest_run(text, |c| c == '\t');
        return (splitter.clone(), true, split_on(text, &splitter));
    }
    // Longest run of whitespace.
    if text.chars().any(char::is_whitespace) {
        let splitter = longest_run(text, char::is_whitespace);
        if splitter.chars().count() == 1 {
            // Prefer a whitespace char preceded by a semantic splitter.
            for preceder in NON_WS_SPLITTERS {
                if let Some((ws, parts)) = split_after_preceder(text, preceder) {
                    return (ws, true, parts);
                }
            }
        }
        return (splitter.clone(), true, split_on(text, &splitter));
    }
    // Most desirable semantic splitter present.
    for s in NON_WS_SPLITTERS {
        if text.contains(s) {
            return (s.to_string(), false, split_on(text, s));
        }
    }
    // No splitter at all: split into characters.
    (
        String::new(),
        true,
        text.chars().map(|c| c.to_string()).collect(),
    )
}

/// The longest maximal run of chars matching `pred` (first one wins ties).
fn longest_run(text: &str, pred: impl Fn(char) -> bool) -> String {
    let mut best = String::new();
    let mut cur = String::new();
    for c in text.chars() {
        if pred(c) {
            cur.push(c);
        } else {
            if cur.chars().count() > best.chars().count() {
                best = cur.clone();
            }
            cur.clear();
        }
    }
    if cur.chars().count() > best.chars().count() {
        best = cur;
    }
    best
}

fn split_on(text: &str, splitter: &str) -> Vec<String> {
    text.split(splitter).map(str::to_string).collect()
}

/// Python: `re.search(rf'{p}(\s)', text)` → the first whitespace char preceded
/// by `p`; then `re.split(rf'(?<={p}){s}', text)` — split at every occurrence
/// of that whitespace char immediately preceded by `p`.
fn split_after_preceder(text: &str, preceder: &str) -> Option<(String, Vec<String>)> {
    let chars: Vec<char> = text.chars().collect();
    let p: Vec<char> = preceder.chars().collect();
    let mut ws: Option<char> = None;
    for i in p.len()..chars.len() {
        if chars[i].is_whitespace() && chars[i - p.len()..i] == p[..] {
            ws = Some(chars[i]);
            break;
        }
    }
    let ws = ws?;
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == ws && i >= p.len() && chars[i - p.len()..i] == p[..] {
            parts.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push(chars[i]);
        i += 1;
    }
    parts.push(cur);
    Some((ws.to_string(), parts))
}

// ---------------------------------------------------------------------------
// HuggingFace tokenizer (feature `chunking`)
// ---------------------------------------------------------------------------

#[cfg(feature = "chunking")]
mod hf {
    use super::ChunkTokenizer;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::SystemTime;

    /// Where `scripts/install/download_dependencies.sh` puts the hybrid
    /// chunker's default tokenizer (all-MiniLM-L6-v2's `tokenizer.json`),
    /// relative to the process's working directory — the same convention as
    /// the `.models/` ONNX files.
    pub const DEFAULT_TOKENIZER_PATH: &str = ".models/chunk/tokenizer.json";

    /// Resolve the tokenizer path for the hybrid chunker: an explicit path
    /// wins; otherwise fall back to [`DEFAULT_TOKENIZER_PATH`] when it exists
    /// on disk. Errors with the download instructions when neither is
    /// available.
    pub fn resolve_tokenizer_path(explicit: Option<&str>) -> Result<String, String> {
        if let Some(p) = explicit {
            return Ok(p.to_string());
        }
        let resolved = crate::assets::resolve(DEFAULT_TOKENIZER_PATH);
        if std::path::Path::new(&resolved).exists() {
            return Ok(resolved);
        }
        Err(format!(
            "the hybrid chunker needs a HuggingFace tokenizer.json: none passed and \
             {DEFAULT_TOKENIZER_PATH} does not exist — run \
             scripts/install/download_dependencies.sh (or pass an explicit path)"
        ))
    }

    /// The sequence length of docling's default embedding model
    /// (`sentence-transformers/all-MiniLM-L6-v2`'s `max_seq_length`), the
    /// base of [`HuggingFaceTokenizer::from_file_auto`]'s budget.
    pub const DEFAULT_MAX_SEQ_LENGTH: usize = 256;

    /// [`ChunkTokenizer`] backed by a HuggingFace `tokenizer.json` — the Rust
    /// analogue of docling's `HuggingFaceTokenizer` (whose default is
    /// `sentence-transformers/all-MiniLM-L6-v2` with `max_tokens` 256).
    pub struct HuggingFaceTokenizer {
        /// Shared with every other `HuggingFaceTokenizer` loaded from the
        /// same file — see [`load_cached`].
        tok: Arc<tokenizers::Tokenizer>,
        id: u64,
        splits_on_newline: bool,
        max_tokens: usize,
    }

    struct CachedTokenizer {
        tok: Arc<tokenizers::Tokenizer>,
        id: u64,
        splits_on_newline: bool,
    }

    /// How many distinct `tokenizer.json` files [`load_cached`] keeps
    /// parsed. A process chunks with one or two tokenizers in practice; the
    /// bound only keeps a caller cycling through many from holding them all
    /// (a large vocabulary — Qwen3's 151k entries — is tens of MB parsed).
    const TOKENIZER_CACHE_CAP: usize = 4;

    /// The cache key: the canonical path plus the file's length and mtime,
    /// so a `tokenizer.json` replaced on disk is parsed again rather than
    /// served stale.
    type CacheKey = (PathBuf, u64, Option<SystemTime>);

    type TokenizerCache = Mutex<Vec<(CacheKey, CachedTokenizer)>>;

    const LINE_CACHE_SLOTS: usize = 256;
    const LINE_CACHE_MAX_BYTES: usize = 4096;
    const MAX_HEAD_LINES: usize = 8;
    const MAX_TAIL_NEWLINES: usize = 8;

    struct LineCacheEntry {
        tok_id: u64,
        hash: u64,
        text: String,
        count: usize,
    }

    thread_local! {
        static LINE_CACHE: RefCell<Vec<Option<LineCacheEntry>>> = const { RefCell::new(Vec::new()) };
    }

    fn fnv1a_tok_line(tok_id: u64, bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in tok_id.to_le_bytes().iter().chain(bytes.iter()) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    fn normalizer_preserves_newline_boundary(n: &tokenizers::NormalizerWrapper) -> bool {
        use tokenizers::NormalizerWrapper;
        match n {
            NormalizerWrapper::BertNormalizer(_)
            | NormalizerWrapper::StripAccents(_)
            | NormalizerWrapper::NFC(_)
            | NormalizerWrapper::NFD(_)
            | NormalizerWrapper::NFKC(_)
            | NormalizerWrapper::NFKD(_)
            | NormalizerWrapper::Lowercase(_) => true,
            NormalizerWrapper::Sequence(seq) => seq
                .get_normalizers()
                .iter()
                .all(normalizer_preserves_newline_boundary),
            _ => false,
        }
    }

    /// True when encoding `a + "\n" + b` produces the exact same token count
    /// as `count(a) + count(b)` (no cross-newline merging, stripping, or
    /// whitespace-bearing added tokens).
    fn is_newline_independent(tok: &tokenizers::Tokenizer) -> bool {
        use tokenizers::PreTokenizerWrapper;
        let pre_ok = matches!(
            tok.get_pre_tokenizer(),
            Some(
                PreTokenizerWrapper::BertPreTokenizer(_)
                    | PreTokenizerWrapper::Whitespace(_)
                    | PreTokenizerWrapper::WhitespaceSplit(_)
            )
        );
        if !pre_ok {
            return false;
        }
        let norm_ok = tok
            .get_normalizer()
            .is_none_or(normalizer_preserves_newline_boundary);
        if !norm_ok {
            return false;
        }
        tok.get_added_tokens_decoder().values().all(|at| {
            !at.content.is_empty()
                && !at.lstrip
                && !at.rstrip
                && !at.content.chars().any(char::is_whitespace)
        })
    }

    /// Parse `path` once per process (#1355). The bindings' `chunk()` builds
    /// a fresh [`HuggingFaceTokenizer`] for every document — the Python and
    /// Node chunker objects only keep the path — and parsing dominates the
    /// chunking itself for a modern tokenizer (Qwen3-Embedding's 11 MB
    /// `tokenizer.json` takes ~100 ms against a few ms of chunking).
    /// docling's Python `HybridChunker` holds its loaded tokenizer for the
    /// chunker's lifetime; this cache gives every caller of
    /// [`HuggingFaceTokenizer::from_file`] the same, without an API change.
    /// The cached tokenizer is already configured for counting (no
    /// truncation, no padding), which is all a `HuggingFaceTokenizer` uses
    /// it for, so sharing it is safe.
    fn load_cached(path: &Path) -> Result<CachedTokenizer, String> {
        static CACHE: OnceLock<TokenizerCache> = OnceLock::new();
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let key: Option<CacheKey> = std::fs::metadata(path).ok().map(|m| {
            let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            (canon, m.len(), m.modified().ok())
        });
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        if let Some(key) = &key {
            let entries = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, entry)) = entries.iter().find(|(k, _)| k == key) {
                return Ok(CachedTokenizer {
                    tok: Arc::clone(&entry.tok),
                    id: entry.id,
                    splits_on_newline: entry.splits_on_newline,
                });
            }
        }
        // Parse outside the lock: a slow load must not block chunkers
        // that use another, already cached tokenizer.
        let mut tok = tokenizers::Tokenizer::from_file(path)
            .map_err(|e| format!("failed to load tokenizer: {e}"))?;
        // Counting must see the full text (docling tokenizes without
        // truncation, padding, or special tokens — MiniLM's tokenizer.json
        // ships with fixed-length padding enabled, which would make every
        // short string count as the padded length).
        let _ = tok.with_truncation(None);
        tok.with_padding(None);
        let splits_on_newline = is_newline_independent(&tok);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let tok = Arc::new(tok);
        if let Some(key) = key {
            let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
            // Same file, older version: drop it.
            entries.retain(|(k, _)| k.0 != key.0);
            if entries.len() >= TOKENIZER_CACHE_CAP {
                entries.remove(0);
            }
            entries.push((
                key,
                CachedTokenizer {
                    tok: Arc::clone(&tok),
                    id,
                    splits_on_newline,
                },
            ));
        }
        Ok(CachedTokenizer {
            tok,
            id,
            splits_on_newline,
        })
    }

    impl HuggingFaceTokenizer {
        /// Load the tokenizer from an explicit path, or from
        /// [`DEFAULT_TOKENIZER_PATH`] when `path` is `None` (see
        /// [`resolve_tokenizer_path`]).
        pub fn resolve(path: Option<&str>, max_tokens: usize) -> Result<Self, String> {
            Self::from_file(resolve_tokenizer_path(path)?, max_tokens)
        }

        /// Load a `tokenizer.json`. `max_tokens` is the chunk budget (docling
        /// resolves it from the model's `sentence_bert_config.json`; for the
        /// default MiniLM model that is 256). The parsed file is cached for
        /// the process (keyed by path, length and mtime), so building one
        /// per document costs the parse once.
        pub fn from_file(
            path: impl AsRef<std::path::Path>,
            max_tokens: usize,
        ) -> Result<Self, String> {
            let cached = load_cached(path.as_ref())?;
            Ok(Self {
                tok: cached.tok,
                id: cached.id,
                splits_on_newline: cached.splits_on_newline,
                max_tokens,
            })
        }

        /// Load a `tokenizer.json` with docling's auto-detected budget:
        /// the model's [`DEFAULT_MAX_SEQ_LENGTH`] less the special tokens
        /// the model adds to every sequence (docling-core 2.109,
        /// docling-core#1084: `max_seq_length − num_special_tokens_to_add()`,
        /// so a chunk still fits once `[CLS]`/`[SEP]` are added — MiniLM's
        /// 256 → 254). An explicit budget goes through [`Self::from_file`].
        pub fn from_file_auto(path: impl AsRef<std::path::Path>) -> Result<Self, String> {
            let mut tok = Self::from_file(path, DEFAULT_MAX_SEQ_LENGTH)?;
            tok.max_tokens = DEFAULT_MAX_SEQ_LENGTH.saturating_sub(tok.num_special_tokens());
            Ok(tok)
        }

        /// The tokens the post-processor adds to a single sequence —
        /// `transformers`' `num_special_tokens_to_add()`; 0 without one.
        pub fn num_special_tokens(&self) -> usize {
            use tokenizers::PostProcessor;
            self.tok
                .get_post_processor()
                .map_or(0, |p| p.added_tokens(false))
        }

        fn encode_len(&self, text: &str) -> usize {
            self.tok
                .encode(text, false)
                .map(|e| e.get_tokens().len())
                .unwrap_or(0)
        }

        fn count_line_cached(&self, line: &str) -> usize {
            if line.is_empty() {
                return 0;
            }
            if line.len() > LINE_CACHE_MAX_BYTES {
                return self.encode_len(line);
            }
            let hash = fnv1a_tok_line(self.id, line.as_bytes());
            let idx = (hash as usize) & (LINE_CACHE_SLOTS - 1);
            let hit = LINE_CACHE.with(|cell| {
                let slots = cell.borrow();
                slots
                    .get(idx)
                    .and_then(Option::as_ref)
                    .filter(|e| e.tok_id == self.id && e.hash == hash && e.text == line)
                    .map(|e| e.count)
            });
            if let Some(count) = hit {
                return count;
            }
            let count = self.encode_len(line);
            LINE_CACHE.with(|cell| {
                let mut slots = cell.borrow_mut();
                if slots.is_empty() {
                    slots.resize_with(LINE_CACHE_SLOTS, || None);
                }
                if let Some(slot) = slots.get_mut(idx) {
                    *slot = Some(LineCacheEntry {
                        tok_id: self.id,
                        hash,
                        text: line.to_string(),
                        count,
                    });
                }
            });
            count
        }
    }

    impl ChunkTokenizer for HuggingFaceTokenizer {
        fn count_tokens(&self, text: &str) -> usize {
            if text.is_empty() {
                return 0;
            }
            if !self.splits_on_newline || !text.contains('\n') {
                return self.count_line_cached(text);
            }
            let mut total = 0usize;
            let mut rest = text;
            let mut peeled = 0usize;
            while let Some((line, after)) = rest.split_once('\n') {
                if !line.is_empty() {
                    total += self.count_line_cached(line);
                }
                rest = after;
                peeled += 1;
                if peeled >= MAX_HEAD_LINES
                    && rest
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .take(MAX_TAIL_NEWLINES + 1)
                        .count()
                        > MAX_TAIL_NEWLINES
                {
                    return total + self.encode_len(rest);
                }
            }
            if !rest.is_empty() {
                total += self.count_line_cached(rest);
            }
            total
        }
        fn max_tokens(&self) -> usize {
            self.max_tokens
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A word-level `tokenizer.json`, with MiniLM's `[CLS] $A [SEP]`
        /// template when `template` is set.
        fn tokenizer_json(template: bool) -> String {
            let post = if template {
                r#"{"type":"TemplateProcessing",
                    "single":[{"SpecialToken":{"id":"[CLS]","type_id":0}},{"Sequence":{"id":"A","type_id":0}},{"SpecialToken":{"id":"[SEP]","type_id":0}}],
                    "pair":[{"SpecialToken":{"id":"[CLS]","type_id":0}},{"Sequence":{"id":"A","type_id":0}},{"SpecialToken":{"id":"[SEP]","type_id":0}},{"Sequence":{"id":"B","type_id":1}},{"SpecialToken":{"id":"[SEP]","type_id":1}}],
                    "special_tokens":{"[CLS]":{"id":"[CLS]","ids":[1],"tokens":["[CLS]"]},"[SEP]":{"id":"[SEP]","ids":[2],"tokens":["[SEP]"]}}}"#
            } else {
                "null"
            };
            format!(
                r#"{{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],
                    "normalizer":null,"pre_tokenizer":{{"type":"Whitespace"}},"post_processor":{post},
                    "decoder":null,"model":{{"type":"WordLevel","vocab":{{"[UNK]":0,"[CLS]":1,"[SEP]":2,"a":3}},"unk_token":"[UNK]"}}}}"#
            )
        }

        /// #1289 K12 (docling-core#1084, 2.109): the auto budget leaves room
        /// for the special tokens — MiniLM's 256 → 254; a tokenizer without
        /// a post-processor keeps the whole sequence length, and an explicit
        /// budget is used as given. Counting itself never adds them.
        #[test]
        fn auto_budget_leaves_room_for_special_tokens() {
            let dir = std::env::temp_dir().join(format!("docling-tok-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            for (template, expected) in [(true, 254), (false, 256)] {
                let path = dir.join(format!("tokenizer-{template}.json"));
                std::fs::write(&path, tokenizer_json(template)).unwrap();
                let tok = HuggingFaceTokenizer::from_file_auto(&path).unwrap();
                assert_eq!(tok.max_tokens(), expected, "template {template}");
                assert_eq!(tok.count_tokens("a a a"), 3);
                let explicit = HuggingFaceTokenizer::from_file(&path, 256).unwrap();
                assert_eq!(explicit.max_tokens(), 256);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// #1355: loading the same `tokenizer.json` again reuses the parsed
        /// tokenizer (each binding `chunk()` call builds a fresh
        /// `HuggingFaceTokenizer`), keeps each caller's own budget, and a
        /// file rewritten on disk is parsed again.
        #[test]
        fn same_file_reuses_parsed_tokenizer() {
            let dir =
                std::env::temp_dir().join(format!("docling-tok-cache-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("tokenizer.json");
            std::fs::write(&path, tokenizer_json(true)).unwrap();
            let a = HuggingFaceTokenizer::from_file(&path, 512).unwrap();
            let b = HuggingFaceTokenizer::from_file_auto(&path).unwrap();
            assert!(
                Arc::ptr_eq(&a.tok, &b.tok),
                "second load re-parsed the file"
            );
            assert_eq!((a.max_tokens(), b.max_tokens()), (512, 254));
            assert_eq!(b.count_tokens("a a a"), 3);
            // Rewritten (different length → different key): parsed afresh,
            // and the new template is what counts.
            std::fs::write(&path, tokenizer_json(false)).unwrap();
            let c = HuggingFaceTokenizer::from_file_auto(&path).unwrap();
            assert!(!Arc::ptr_eq(&a.tok, &c.tok), "stale tokenizer served");
            assert_eq!(c.max_tokens(), 256);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn line_cache_matches_raw_encode_on_tricky_inputs() {
            let tok_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/data/chunks/tokenizer.json");
            let tok = HuggingFaceTokenizer::from_file_auto(&tok_path).expect("load tokenizer.json");
            assert!(tok.splits_on_newline, "MiniLM should split on newlines");

            let long_heading = format!("Title {}", "äöüß".repeat(40));
            let many_lines = (0..35)
                .map(|i| format!("line {i} hello world"))
                .collect::<Vec<_>>()
                .join("\n");
            let samples = [
                "",
                "\n",
                "\n\n",
                "hello world",
                "hello\nworld",
                "\nleading newline",
                "trailing newline\n",
                "a\n\nb\n\n\nc",
                "Hello [CLS] [SEP] test\nbody line",
                "CJK 你好世界\naccented café naïve",
                long_heading.as_str(),
                many_lines.as_str(),
            ];
            let multi_with_heading = format!("{long_heading}\nhello");
            let multi_with_many = format!("{long_heading}\n{many_lines}");
            for text in samples
                .into_iter()
                .chain([multi_with_heading.as_str(), multi_with_many.as_str()])
            {
                let expected = tok.encode_len(text);
                // Check both cold miss and warm hit.
                assert_eq!(tok.count_tokens(text), expected, "cold mismatch: {text:?}");
                assert_eq!(tok.count_tokens(text), expected, "warm mismatch: {text:?}");
            }
        }

        #[test]
        fn non_newline_independent_tokenizers_bypass_line_split() {
            let dir =
                std::env::temp_dir().join(format!("docling-tok-non-nl-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();

            let byte_level = r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],
                "normalizer":null,"pre_tokenizer":{"type":"ByteLevel","add_prefix_space":false,"trim_offsets":true,"use_regex":true},
                "post_processor":null,"decoder":null,
                "model":{"type":"BPE","vocab":{"a":0,"\u010a":1,"b":2},"merges":[]}}"#;
            let bl_path = dir.join("bytelevel.json");
            std::fs::write(&bl_path, byte_level).unwrap();
            let bl_tok = HuggingFaceTokenizer::from_file(&bl_path, 256).unwrap();
            assert!(!bl_tok.splits_on_newline);
            assert_eq!(bl_tok.count_tokens("a\nb"), bl_tok.encode_len("a\nb"));

            let lstrip_added = r#"{"version":"1.0","truncation":null,"padding":null,
                "added_tokens":[{"id":4,"content":"<sep>","single_word":false,"lstrip":true,"rstrip":false,"normalized":false,"special":true}],
                "normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,
                "decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0,"a":1,"b":2},"unk_token":"[UNK]"}}"#;
            let ls_path = dir.join("lstrip.json");
            std::fs::write(&ls_path, lstrip_added).unwrap();
            let ls_tok = HuggingFaceTokenizer::from_file(&ls_path, 256).unwrap();
            assert!(!ls_tok.splits_on_newline);
            assert_eq!(
                ls_tok.count_tokens("a\n<sep>\nb"),
                ls_tok.encode_len("a\n<sep>\nb")
            );

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(feature = "chunking")]
pub use hf::{
    resolve_tokenizer_path, HuggingFaceTokenizer, DEFAULT_MAX_SEQ_LENGTH, DEFAULT_TOKENIZER_PATH,
};

// ---------------------------------------------------------------------------
// Window chunker (feature `chunking`) — docling-rag's Markdown window chunker
// ---------------------------------------------------------------------------

#[cfg(feature = "chunking")]
mod window {
    use super::DocChunk;
    use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

    /// A contiguous run of body text under a heading path.
    #[derive(Debug, Clone, Default)]
    pub struct Section {
        /// The heading stack in effect for this section, outermost first
        /// (e.g. `["Guide", "Setup"]`). Empty for pre-heading / body-only text.
        pub heading_path: Vec<String>,
        /// The plain words of the section body, markup stripped.
        pub words: Vec<String>,
    }

    impl Section {
        /// The heading path rendered as a single context line, e.g.
        /// `# Guide > Setup`. Empty string when there is no heading.
        pub fn heading_context(&self) -> String {
            if self.heading_path.is_empty() {
                String::new()
            } else {
                format!("# {}", self.heading_path.join(" > "))
            }
        }
    }

    fn level_index(level: HeadingLevel) -> usize {
        match level {
            HeadingLevel::H1 => 1,
            HeadingLevel::H2 => 2,
            HeadingLevel::H3 => 3,
            HeadingLevel::H4 => 4,
            HeadingLevel::H5 => 5,
            HeadingLevel::H6 => 6,
        }
    }

    /// Parse Markdown into heading-bounded sections. A new section starts at
    /// every heading; the heading path is maintained as a stack keyed by
    /// heading level.
    pub fn parse_sections(markdown: &str) -> Vec<Section> {
        parse_sections_with_stack(markdown, Vec::new()).0
    }

    /// [`parse_sections`] with an explicit initial heading stack, returning the
    /// final stack — lets a streaming caller carry heading context across
    /// pieces. `heading_stack[i]` holds the current heading text at level `i+1`
    /// (may be empty when a level was skipped).
    pub fn parse_sections_with_stack(
        markdown: &str,
        initial_stack: Vec<String>,
    ) -> (Vec<Section>, Vec<String>) {
        let mut heading_stack: Vec<String> = initial_stack;
        let mut sections: Vec<Section> = Vec::new();
        // Text before the first heading of this piece continues the carried-over
        // section, so it keeps the heading path in effect at the split point.
        let mut current = Section {
            heading_path: heading_stack
                .iter()
                .filter(|h| !h.is_empty())
                .cloned()
                .collect(),
            words: Vec::new(),
        };

        let mut in_heading = false;
        let mut heading_level = 0usize;
        let mut heading_buf = String::new();

        let push_words = |section: &mut Section, text: &str| {
            for w in text.split_whitespace() {
                section.words.push(w.to_string());
            }
        };

        let flush = |sections: &mut Vec<Section>, section: &mut Section| {
            if !section.words.is_empty() {
                sections.push(std::mem::take(section));
            } else {
                *section = Section::default();
            }
        };

        for event in Parser::new(markdown) {
            match event {
                Event::Start(Tag::Heading { level, .. }) => {
                    in_heading = true;
                    heading_level = level_index(level);
                    heading_buf.clear();
                }
                Event::End(TagEnd::Heading(_)) => {
                    in_heading = false;
                    // Update the heading stack: set this level, drop anything deeper.
                    let idx = heading_level.saturating_sub(1);
                    if heading_stack.len() <= idx {
                        heading_stack.resize(idx + 1, String::new());
                    } else {
                        heading_stack.truncate(idx + 1);
                    }
                    heading_stack[idx] = heading_buf.trim().to_string();
                    // A heading begins a new section.
                    flush(&mut sections, &mut current);
                    current.heading_path = heading_stack
                        .iter()
                        .filter(|h| !h.is_empty())
                        .cloned()
                        .collect();
                }
                Event::Text(t) | Event::Code(t) => {
                    if in_heading {
                        if !heading_buf.is_empty() {
                            heading_buf.push(' ');
                        }
                        heading_buf.push_str(&t);
                    } else {
                        push_words(&mut current, &t);
                    }
                }
                // Treat hard/soft breaks and rules as whitespace (words already split).
                Event::SoftBreak | Event::HardBreak | Event::Rule => {}
                _ => {}
            }
        }
        flush(&mut sections, &mut current);
        (sections, heading_stack)
    }

    /// docling-rag's Markdown **window chunker**: the document is split into
    /// heading-bounded [`Section`]s of plain words (markup stripped), and a
    /// fixed-size window of [`Self::max_words`] words slides over each section
    /// with [`Self::overlap`] fractional overlap. A chunk never crosses a
    /// heading boundary; [`Self::contextualize`] prefixes the heading path.
    #[derive(Debug, Clone)]
    pub struct WindowChunker {
        /// Window size in words (docling-rag's default 300).
        pub max_words: usize,
        /// Fractional overlap between consecutive windows (default 0.05 = 5%).
        pub overlap: f32,
    }

    impl Default for WindowChunker {
        fn default() -> Self {
            WindowChunker {
                max_words: 300,
                overlap: 0.05,
            }
        }
    }

    impl WindowChunker {
        pub fn new(max_words: usize, overlap: f32) -> Self {
            WindowChunker { max_words, overlap }
        }

        /// The window size, kept ≥ 1.
        fn word_budget(&self) -> usize {
            self.max_words.max(1)
        }

        /// Number of words carried from one window into the next; capped so
        /// the window always advances.
        fn overlap_words(&self, budget: usize) -> usize {
            let o = (budget as f32 * self.overlap).round() as usize;
            o.min(budget.saturating_sub(1))
        }

        /// Chunk a Markdown document.
        pub fn chunk(&self, markdown: &str) -> Vec<DocChunk> {
            let mut chunks = Vec::new();
            self.chunk_with(markdown, &mut |c| {
                chunks.push(c);
                true
            });
            chunks
        }

        /// Stream the chunks: `sink` receives each window as it is cut, and a
        /// `false` return cancels. [`Self::chunk`] is this with a collecting
        /// sink — the chunks and their order are identical.
        pub fn chunk_with(&self, markdown: &str, sink: &mut dyn FnMut(DocChunk) -> bool) {
            let (sections, _) = parse_sections_with_stack(markdown, Vec::new());
            for section in &sections {
                if !self.pack_section(section, sink) {
                    return;
                }
            }
        }

        /// Slide the window over one completed section, feeding each chunk to
        /// `sink`. Returns `false` once the sink cancels — exposed so a
        /// streaming caller (docling-rag) can pack sections as they complete.
        pub fn pack_section(
            &self,
            section: &Section,
            sink: &mut dyn FnMut(DocChunk) -> bool,
        ) -> bool {
            let words = &section.words;
            if words.is_empty() {
                return true;
            }
            let budget = self.word_budget();
            let step = budget - self.overlap_words(budget); // ≥ 1 by construction
            let mut start = 0;
            loop {
                let end = (start + budget).min(words.len());
                let chunk = DocChunk {
                    text: words[start..end].join(" "),
                    headings: (!section.heading_path.is_empty())
                        .then(|| section.heading_path.clone()),
                    doc_items: Vec::new(),
                };
                if !sink(chunk) {
                    return false;
                }
                if end >= words.len() {
                    return true;
                }
                start += step;
            }
        }

        /// Render a window chunk for embedding — docling-rag's rendering: the
        /// heading path as a `# Outer > Inner` context line, a blank line,
        /// then the body (just the body above any heading). Note this differs
        /// from the docling chunkers' [`contextualize`](super::contextualize),
        /// matching docling-rag instead.
        pub fn contextualize(chunk: &DocChunk) -> String {
            match &chunk.headings {
                Some(h) if !h.is_empty() => format!("# {}\n\n{}", h.join(" > "), chunk.text),
                _ => chunk.text.clone(),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn splits_on_headings_and_tracks_path() {
            let md = "\
intro words
# Chapter 1
para one
## Section 1.1
para two
# Chapter 2
para three";
            let secs = parse_sections(md);
            // pre-heading intro, Chapter 1, Section 1.1, Chapter 2.
            assert_eq!(secs.len(), 4);
            assert!(secs[0].heading_path.is_empty());
            assert_eq!(secs[1].heading_path, vec!["Chapter 1"]);
            assert_eq!(secs[2].heading_path, vec!["Chapter 1", "Section 1.1"]);
            // A deeper heading is dropped when we return to H1.
            assert_eq!(secs[3].heading_path, vec!["Chapter 2"]);
        }

        #[test]
        fn strips_markup_to_plain_words() {
            let md = "# T\n\nSome **bold** and `code` and [a link](http://x).";
            let secs = parse_sections(md);
            let words = &secs[0].words;
            assert!(words.contains(&"bold".to_string()));
            assert!(words.contains(&"code".to_string()));
            assert!(words.contains(&"link".to_string()));
            // No markdown punctuation survives as its own token.
            assert!(!words.iter().any(|w| w.contains('*') || w.contains('`')));
        }

        #[test]
        fn windows_overlap_and_never_cross_headings() {
            let body: Vec<String> = (0..25).map(|i| format!("w{i}")).collect();
            let md = format!("# A\n\n{}\n\n# B\n\nshort tail\n", body.join(" "));
            let chunker = WindowChunker::new(10, 0.2); // step 8, overlap 2
            let chunks = chunker.chunk(&md);
            // Section A: 25 words → windows [0..10), [8..18), [16..25).
            let a: Vec<_> = chunks
                .iter()
                .filter(|c| c.headings.as_deref() == Some(&["A".to_string()][..]))
                .collect();
            assert_eq!(a.len(), 3);
            assert!(a[0].text.starts_with("w0 ") && a[0].text.ends_with(" w9"));
            assert!(a[1].text.starts_with("w8 "), "overlap carries 2 words");
            assert!(a[2].text.ends_with(" w24"));
            // Section B stays its own chunk; nothing crosses the heading.
            let b: Vec<_> = chunks
                .iter()
                .filter(|c| c.headings.as_deref() == Some(&["B".to_string()][..]))
                .collect();
            assert_eq!(b.len(), 1);
            assert_eq!(b[0].text, "short tail");
            assert_eq!(WindowChunker::contextualize(b[0]), "# B\n\nshort tail");
        }

        #[test]
        fn sink_false_cancels_the_window_walk() {
            let md = format!(
                "# A\n\n{}\n",
                (0..50)
                    .map(|i| format!("w{i}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let chunker = WindowChunker::new(10, 0.0);
            let mut n = 0;
            chunker.chunk_with(&md, &mut |_| {
                n += 1;
                false
            });
            assert_eq!(n, 1);
        }
    }
}

#[cfg(feature = "chunking")]
pub use window::{parse_sections, parse_sections_with_stack, Section, WindowChunker};

#[cfg(test)]
mod tests {
    use super::*;

    /// The inline splitter is linear in the paragraph (#1447): it used to
    /// rebuild the rest of the text as a `String` at every character, so a
    /// patent's sequence listing (`ipg07997973.xml`, one 100 000-character
    /// paragraph) took minutes to chunk. Pinned here on the shapes that
    /// search furthest: a long run without a marker, and openers that never
    /// close.
    #[test]
    fn a_long_paragraph_splits_in_linear_time() {
        let started = std::time::Instant::now();
        let long = "acgt tgca ".repeat(40_000);
        let segs = inline_segments_tagged(&long, &[]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0.len(), long.len());
        // Openers without a closer: brackets, emphasis and dollar signs.
        for opener in ["[", "*", "**", "~~", "$x "] {
            let text = opener.repeat(60_000);
            let segs = inline_segments_tagged(&text, &[]);
            let joined: String = segs.iter().map(|s| s.0.as_str()).collect();
            assert_eq!(joined.len(), text.len(), "{opener:?} lost text");
        }
        // The spans are still found, at any distance.
        let spaced = format!(
            "**bold** {}[a](https://e.org) $x$ tail",
            "word ".repeat(20_000)
        );
        let segs = inline_segments_tagged(&spaced, &[]);
        let marked: Vec<&str> = segs.iter().filter(|s| !s.1).map(|s| s.0.as_str()).collect();
        assert_eq!(marked, ["**bold**", "[a](https://e.org)", "$$x$$"]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }

    /// A whitespace "tokenizer" for algorithm tests.
    struct WordTok(usize);
    impl ChunkTokenizer for WordTok {
        fn count_tokens(&self, text: &str) -> usize {
            text.split_whitespace().count()
        }
        fn max_tokens(&self) -> usize {
            self.0
        }
    }

    fn doc_with(nodes: Vec<Node>) -> DoclingDocument {
        let mut d = DoclingDocument::new("t");
        for n in nodes {
            d.push(n);
        }
        d
    }

    #[test]
    fn hierarchical_headings_and_items() {
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "Title".into(),
            },
            Node::Paragraph {
                text: "Intro".into(),
            },
            Node::Heading {
                level: 2,
                text: "Sec".into(),
            },
            Node::Paragraph {
                text: "Body".into(),
            },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "Intro");
        assert_eq!(chunks[0].headings.as_deref(), Some(&["Title".into()][..]));
        assert_eq!(chunks[0].doc_items[0].self_ref, "#/texts/1");
        assert_eq!(
            chunks[1].headings.as_deref(),
            Some(&["Title".into(), "Sec".into()][..])
        );
        assert_eq!(contextualize(&chunks[1]), "Title\nSec\nBody");
    }

    /// A page footer is a JSON text item (furniture layer) the chunker never
    /// chunks; the refs of the items after it still match the JSON.
    #[test]
    fn page_furniture_keeps_refs_aligned_with_json() {
        let doc = doc_with(vec![
            Node::Paragraph {
                text: "Before".into(),
            },
            Node::PageFurniture {
                footer: true,
                location: [0, 490, 100, 512],
                text: "1.10.2".into(),
            },
            Node::Paragraph {
                text: "After".into(),
            },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1].text, "After");
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(json["texts"][2]["text"], "After");
        assert_eq!(chunks[1].doc_items[0].self_ref, "#/texts/2");
    }

    /// #1041: a table's caption is the `#/texts/N` item the JSON writes
    /// ahead of the table — it opens the table's chunk (docling's
    /// `TripletTableSerializer`), and the text refs after it stay aligned.
    #[test]
    fn captioned_table_keeps_the_text_refs_aligned() {
        let table = Table {
            rows: vec![
                vec!["Year".into(), "Revenue".into()],
                vec!["2024".into(), "10".into()],
            ],
            caption: Some("Table 1: Revenue".into()),
            ..Table::default()
        };
        let doc = doc_with(vec![
            Node::Table(table.clone()),
            Node::Paragraph {
                text: "Revenue grew in 2024.".into(),
            },
            Node::Table(table),
            Node::Paragraph {
                text: "Costs were flat.".into(),
            },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks[0].text, "Table 1: Revenue\n\n2024, Revenue = 10");
        let refs: Vec<Vec<&str>> = chunks
            .iter()
            .map(|c| c.doc_items.iter().map(|i| i.self_ref.as_str()).collect())
            .collect();
        assert_eq!(
            refs,
            [
                vec!["#/texts/0", "#/tables/0"],
                vec!["#/texts/1"],
                vec!["#/texts/2", "#/tables/1"],
                vec!["#/texts/3"],
            ]
        );
        let json = doc.export_to_json_value();
        assert_eq!(json["texts"][1]["text"], "Revenue grew in 2024.");
        assert_eq!(json["texts"][3]["text"], "Costs were flat.");
    }

    /// #1041: an item tree numbers the export by its own structure (a
    /// furniture title first, an inline paragraph as runs); the refs are
    /// mapped onto it, so each names the item its chunk was built from.
    #[test]
    fn refs_follow_an_item_tree() {
        use crate::tree::{ItemTree, TreeKind};
        let text = |label: &str, t: &str| TreeKind::Text {
            label: label.into(),
            text: t.into(),
            orig: None,
            formatting: None,
            hyperlink: None,
            level: None,
            list: None,
        };
        let mut doc = doc_with(vec![
            Node::Paragraph {
                text: "Lead **bold** tail".into(),
            },
            Node::Paragraph {
                text: "Second.".into(),
            },
        ]);
        let mut t = ItemTree {
            inline_whitespace: true,
            ..Default::default()
        };
        t.add(
            None,
            Some(crate::ContentLayer::Furniture),
            text("title", "Page"),
        );
        let g = t.add(
            None,
            None,
            TreeKind::Group {
                label: "inline".into(),
                name: "group".into(),
            },
        );
        t.add(Some(g), None, text("text", "Lead "));
        t.add(Some(g), None, text("text", "bold"));
        t.add(Some(g), None, text("text", " tail"));
        t.add(None, None, text("text", "Second."));
        doc.tree = Some(t);
        let refs: Vec<Vec<String>> = HierarchicalChunker
            .chunk(&doc)
            .iter()
            .map(|c| c.doc_items.iter().map(|i| i.self_ref.clone()).collect())
            .collect();
        assert_eq!(
            refs,
            [
                vec![
                    "#/texts/1".to_string(),
                    "#/texts/2".into(),
                    "#/texts/3".into()
                ],
                vec!["#/texts/4".to_string()],
            ]
        );
    }

    /// #1400's document: six pages repeating the caption, the footnotes
    /// and the table layout, the two footnotes on one line on page 1 only.
    fn repeated_pages() -> Vec<Node> {
        let footnote = |t: &str| Node::LabeledText {
            label: "footnote".into(),
            text: t.into(),
            href: None,
            level: None,
        };
        let mut nodes = Vec::new();
        for p in 1..=6 {
            if p > 1 {
                nodes.push(Node::PageBreak);
            }
            nodes.push(Node::Heading {
                level: 2,
                text: format!("Section {p}"),
            });
            nodes.push(Node::Paragraph {
                text: format!("Unique paragraph of page {p} about topic number {p}."),
            });
            nodes.push(Node::Table(Table {
                rows: vec![
                    vec!["Col 1".into(), "Col 2".into()],
                    vec![".".into(), format!("delta {p}")],
                    vec![".".into(), format!("tau {p}")],
                ],
                caption: Some("Table: quarterly figures (synthetic)".into()),
                ..Table::default()
            }));
            if p == 1 {
                nodes.push(footnote(
                    "* Note A: values are rounded to one decimal place. * Note B: data is synthetic.",
                ));
            } else {
                nodes.push(footnote(
                    "* Note A: values are rounded to one decimal place.",
                ));
                nodes.push(footnote("* Note B: data is synthetic."));
            }
            nodes.push(Node::Paragraph {
                text: "Legend: a, b, c.".into(),
            });
        }
        nodes
    }

    /// Every chunk item names an export item that holds what the chunk took
    /// from it: a text the item's text contains, a table the item's cells.
    fn assert_items_are_their_sources(doc: &DoclingDocument, chunks: &[DocChunk]) {
        let json = doc.export_to_json_value();
        for (n, c) in chunks.iter().enumerate() {
            assert!(!c.doc_items.is_empty(), "chunk {n} has no doc_items: {c:?}");
            for it in &c.doc_items {
                let item = json
                    .pointer(it.self_ref.trim_start_matches('#'))
                    .unwrap_or_else(|| panic!("chunk {n}: no {}", it.self_ref));
                if it.kind == ChunkItemKind::Table {
                    let cells = item["data"]["table_cells"].to_string();
                    let delta = it.text.split("delta ").nth(1).unwrap_or("?");
                    let delta = &delta[..1];
                    assert!(
                        cells.contains(&format!("delta {delta}")),
                        "chunk {n}: {} is not the table of {:?}",
                        it.self_ref,
                        it.text
                    );
                } else {
                    let piece = plain(&norm(&it.text));
                    let own = norm(item["text"].as_str().unwrap_or(""));
                    assert!(
                        own.contains(piece.trim()),
                        "chunk {n}: {} ({own:?}) does not hold {:?}",
                        it.self_ref,
                        it.text
                    );
                }
            }
        }
    }

    /// #1400: a document without an item tree is exported from the nodes
    /// the walk numbers — the walk's own refs stand, so a caption, footnote
    /// or table repeated on every page maps to its own page's copy and no
    /// chunk loses its `doc_items`.
    #[test]
    fn repeated_page_content_keeps_the_walks_refs() {
        let doc = doc_with(repeated_pages());
        let mut walk = Vec::new();
        HierarchicalChunker::walk_nodes(&doc, TableFormat::Triplet, &mut |c| {
            walk.push(c);
            true
        });
        let refs = |cs: &[DocChunk]| -> Vec<Vec<String>> {
            cs.iter()
                .map(|c| {
                    let mut v: Vec<String> = Vec::new();
                    for i in &c.doc_items {
                        if !v.contains(&i.self_ref) {
                            v.push(i.self_ref.clone());
                        }
                    }
                    v
                })
                .collect()
        };
        let hier = HierarchicalChunker.chunk(&doc);
        assert_eq!(refs(&hier), refs(&walk));
        assert_items_are_their_sources(&doc, &hier);
        for budget in [12, 20, 40, 400] {
            let hybrid = HybridChunker::new(WordTok(budget)).chunk(&doc);
            assert_items_are_their_sources(&doc, &hybrid);
        }
    }

    /// #1400 with an item tree (the search alone maps the refs): the page-1
    /// footnote line the walk splits in two stays with its own item instead
    /// of matching page 2's copy, which pulled every later repeat a page
    /// ahead and stranded the last pages' items.
    #[test]
    fn repeated_page_content_maps_onto_an_item_tree() {
        use crate::tree::{ItemTree, TreeKind};
        let text = |label: &str, t: &str| TreeKind::Text {
            label: label.into(),
            text: t.into(),
            orig: None,
            formatting: None,
            hyperlink: None,
            level: None,
            list: None,
        };
        let nodes = repeated_pages();
        let mut t = ItemTree::default();
        // A furniture title first, so the walk's numbering is off by one.
        t.add(
            None,
            Some(crate::ContentLayer::Furniture),
            text("page_header", "Report"),
        );
        for n in &nodes {
            match n {
                Node::Heading { text: s, .. } => {
                    t.add(None, None, text("section_header", s));
                }
                Node::Paragraph { text: s } => {
                    t.add(None, None, text("text", s));
                }
                Node::LabeledText { text: s, .. } => {
                    t.add(None, None, text("footnote", s));
                }
                Node::Table(table) => {
                    let cap = t.add(
                        None,
                        None,
                        text("caption", table.caption.as_deref().unwrap_or("")),
                    );
                    t.add(
                        None,
                        None,
                        TreeKind::Table {
                            // The caption is the tree's item above.
                            table: Box::new(Table {
                                caption: None,
                                ..table.clone()
                            }),
                            rich_cells: Vec::new(),
                            captions: vec![cap],
                            footnotes: Vec::new(),
                        },
                    );
                }
                _ => {}
            }
        }
        let mut doc = doc_with(nodes);
        doc.tree = Some(t);
        assert_items_are_their_sources(&doc, &HierarchicalChunker.chunk(&doc));
        for budget in [12, 20, 40, 400] {
            let hybrid = HybridChunker::new(WordTok(budget)).chunk(&doc);
            assert_items_are_their_sources(&doc, &hybrid);
        }
    }

    /// A picture's children are never chunked, but they take `#/texts/N`
    /// (and list-group) slots in the JSON — the refs after them must still
    /// point at the right items.
    #[test]
    fn picture_children_are_not_chunked_but_keep_refs_aligned() {
        let doc = doc_with(vec![
            Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_parent: crate::CaptionParent::Item,
                caption_location: None,
            },
            Node::PictureChildren(vec![
                Node::Paragraph {
                    text: "axis label".into(),
                },
                Node::ListItem {
                    ordered: false,
                    number: 0,
                    first_in_list: true,
                    text: "callout".into(),
                    level: 0,
                    marker: None,
                    location: None,
                    split: None,
                    anchors: Vec::new(),
                    dclx: None,
                    href: None,
                    layer: None,
                },
            ]),
            Node::Paragraph {
                text: "Body".into(),
            },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Body");
        let json = doc.export_to_json_value();
        assert_eq!(json["texts"][2]["text"], "Body");
        assert_eq!(chunks[0].doc_items[0].self_ref, "#/texts/2");
    }

    #[test]
    fn heading_shadowing_prunes_deeper_levels() {
        let doc = doc_with(vec![
            Node::Heading {
                level: 2,
                text: "A".into(),
            },
            Node::Heading {
                level: 3,
                text: "A.1".into(),
            },
            Node::Heading {
                level: 2,
                text: "B".into(),
            },
            Node::Paragraph { text: "p".into() },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks[0].headings.as_deref(), Some(&["B".into()][..]));
    }

    /// #1012 (docling-core#924, `test_rich_heading_chunk_metadata`): a
    /// partially formatted heading — an empty heading over an inline group
    /// in docling — is the heading context of the body, not a chunk of its
    /// own under an empty heading.
    #[test]
    fn rich_heading_is_the_heading_context() {
        for body in [Some("Body."), None] {
            let mut nodes = vec![Node::Heading {
                level: 1,
                text: "Hello **bold** world".into(),
            }];
            if let Some(b) = body {
                nodes.push(Node::Paragraph { text: b.into() });
            }
            let doc = doc_with(nodes);
            for chunks in [
                HierarchicalChunker.chunk(&doc),
                HybridChunker::new(WordTok(64)).chunk(&doc),
            ] {
                let got: Vec<_> = chunks
                    .iter()
                    .map(|c| (c.text.as_str(), c.headings.clone()))
                    .collect();
                let want: Vec<_> = body
                    .map(|b| (b, Some(vec!["Hello **bold** world".to_string()])))
                    .into_iter()
                    .collect();
                assert_eq!(got, want);
            }
        }
    }

    /// #1012 (docling-core#924,
    /// `test_rich_heading_is_emitted_before_a_sibling_heading`): a rich
    /// heading shadowed by a sibling leaves no chunk, and the sibling's body
    /// carries only the sibling.
    #[test]
    fn rich_heading_shadowed_by_a_sibling() {
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "Energy *E* here".into(),
            },
            Node::Heading {
                level: 1,
                text: "Next".into(),
            },
            Node::Paragraph {
                text: "Body.".into(),
            },
        ]);
        let chunks = HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Body.");
        assert_eq!(chunks[0].headings.as_deref(), Some(&["Next".into()][..]));
        assert_eq!(chunks[0].doc_items[0].self_ref, "#/texts/2");
    }

    /// docling.rs#987 (docling-core#690): table pieces are budgeted at the
    /// window minus the heading path, so `contextualize()` stays in budget.
    #[test]
    fn split_table_pieces_fit_with_headings() {
        let rows: Vec<Vec<String>> = std::iter::once(vec!["".to_string(), "A".into(), "B".into()])
            .chain((0..40).map(|i| vec![format!("R{i}"), format!("{i}"), format!("v{i}")]))
            .collect();
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "one two three four five six".into(),
            },
            Node::Table(Table {
                rows,
                ..Default::default()
            }),
        ]);
        let h = HybridChunker::new(WordTok(20));
        let chunks = h.chunk(&doc);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(
                h.count_chunk_tokens(c) <= 20,
                "over budget: {}",
                h.count_chunk_tokens(c)
            );
        }
    }

    #[test]
    fn triplet_table() {
        let t = Table {
            rows: vec![
                vec!["".into(), "Col1".into()],
                vec!["Row1".into(), "v".into()],
            ],
            ..Default::default()
        };
        assert_eq!(triplet_table_text(&t), "Row1, Col1 = v");
        // Single-column: row 0 is the dataframe header, the first data row
        // becomes the column name, the rest the values.
        let single = Table {
            rows: vec![vec!["H".into()], vec!["a".into()], vec!["b".into()]],
            ..Default::default()
        };
        assert_eq!(triplet_table_text(&single), "a = b");
    }

    /// #1269: `TableFormat::Markdown` prints the table as docling's
    /// `MarkdownTableSerializer` does — the issue's `prices.md`, chunked by
    /// Python docling-serve 1.41.0 with `chunking_use_markdown_tables=true`.
    #[test]
    fn markdown_tables_match_docling_serve() {
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "Plans".into(),
            },
            Node::Table(Table {
                rows: vec![
                    vec!["Plan".into(), "Price".into(), "Seats".into()],
                    vec!["Pro".into(), "$49".into(), "5".into()],
                    vec!["Team".into(), "$99".into(), "20".into()],
                ],
                ..Default::default()
            }),
        ]);
        let want = "Plans\n| Plan   | Price   |   Seats |\n|--------|---------|---------|\n\
                    | Pro    | $49     |       5 |\n| Team   | $99     |      20 |";
        let md = HierarchicalChunker.chunk_as(&doc, TableFormat::Markdown);
        assert_eq!(md.len(), 1);
        assert_eq!(contextualize(&md[0]), want);
        assert_eq!(md[0].doc_items[0].kind, ChunkItemKind::Table);
        assert_eq!(md[0].doc_items[0].text.as_ref(), md[0].text);
        let hybrid = HybridChunker::new(WordTok(512)).with_table_format(TableFormat::Markdown);
        assert_eq!(contextualize(&hybrid.chunk(&doc)[0]), want);
        // The default stays docling's triplets, the hierarchical chunker's
        // `chunk` too.
        let triplets =
            "Plans\nPro, Price = $49. Pro, Seats = 5. Team, Price = $99. Team, Seats = 20";
        assert_eq!(
            contextualize(&HybridChunker::new(WordTok(512)).chunk(&doc)[0]),
            triplets
        );
        assert_eq!(contextualize(&HierarchicalChunker.chunk(&doc)[0]), triplets);
        assert_eq!(
            HierarchicalChunker.chunk_as(&doc, TableFormat::Triplet),
            HierarchicalChunker.chunk(&doc)
        );
    }

    /// #1269: an oversized Markdown table splits by rows with the header row
    /// and separator repeated atop every piece (docling's
    /// `repeat_table_header`), each piece within budget.
    #[test]
    fn markdown_table_split_repeats_the_header() {
        let mut rows = vec![vec!["Name".to_string(), "Score".to_string()]];
        for i in 0..20 {
            rows.push(vec![format!("n{i}"), format!("{i}")]);
        }
        let doc = doc_with(vec![Node::Table(Table {
            rows,
            ..Default::default()
        })]);
        let hybrid = HybridChunker::new(WordTok(40)).with_table_format(TableFormat::Markdown);
        let chunks = hybrid.chunk(&doc);
        assert!(chunks.len() > 1, "{chunks:?}");
        let mut seen = Vec::new();
        for c in &chunks {
            assert!(WordTok(40).count_tokens(&contextualize(c)) <= 40, "{c:?}");
            let lines: Vec<&str> = c.text.lines().collect();
            assert!(lines[0].starts_with("| Name"), "{c:?}");
            assert!(lines[1].starts_with("|---"), "{c:?}");
            for l in &lines[2..] {
                seen.push(l.split('|').nth(1).unwrap().trim().to_string());
            }
        }
        // Every row once, in order.
        let want: Vec<String> = (0..20).map(|i| format!("n{i}")).collect();
        assert_eq!(seen, want);
    }

    /// #1269: a row too wide to fit beside the header is not cut mid-cell —
    /// the table splits by columns into complete compact sub-tables
    /// (docling's `_split_table_by_columns`).
    #[test]
    fn markdown_table_too_wide_splits_by_columns() {
        let header: Vec<String> = (0..6).map(|c| format!("h{c}")).collect();
        let row: Vec<String> = (0..6).map(|c| format!("a{c} b{c} c{c}")).collect();
        let doc = doc_with(vec![Node::Table(Table {
            rows: vec![header, row],
            ..Default::default()
        })]);
        let hybrid = HybridChunker::new(WordTok(24))
            .with_table_format(TableFormat::Markdown)
            .with_merge_peers(false);
        let chunks = hybrid.chunk(&doc);
        assert!(chunks.len() > 1, "{chunks:?}");
        let mut cols = Vec::new();
        for c in &chunks {
            assert!(WordTok(24).count_tokens(&contextualize(c)) <= 24, "{c:?}");
            let lines: Vec<&str> = c.text.trim_end().lines().collect();
            assert_eq!(lines.len(), 3, "{c:?}");
            let heads: Vec<&str> = lines[0]
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            let cells: Vec<&str> = lines[2]
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            assert_eq!(heads.len(), cells.len());
            assert!(lines[1].starts_with("| - |"));
            for (h, v) in heads.iter().zip(&cells) {
                let i = &h[1..];
                assert_eq!(*v, format!("a{i} b{i} c{i}"));
                cols.push(i.to_string());
            }
        }
        assert_eq!(cols, (0..6).map(|c| c.to_string()).collect::<Vec<_>>());
    }

    /// #1269: a pipe in a cell is escaped (the grid stays valid) and the
    /// text is raw — the chunking serializer escapes no underscores.
    #[test]
    fn markdown_table_cells_escape_pipes() {
        let t = Table {
            rows: vec![
                vec!["k".into(), "v".into()],
                vec!["a|b".into(), "x_y".into()],
            ],
            ..Default::default()
        };
        assert_eq!(
            markdown_table_text(&t),
            "| k        | v   |\n|----------|-----|\n| a&#124;b | x_y |"
        );
    }

    /// The peer merge before docling-core#823 (#782): rebuild and re-count
    /// the whole window for every chunk. The linear merge must give the
    /// same chunks.
    fn quadratic_merge<T: ChunkTokenizer>(
        h: &HybridChunker<T>,
        chunks: Vec<DocChunk>,
    ) -> Vec<DocChunk> {
        let mut out = Vec::new();
        let mut window: Vec<DocChunk> = Vec::new();
        let flush = |window: &mut Vec<DocChunk>, out: &mut Vec<DocChunk>| match window.len() {
            0 => {}
            1 => out.push(window.pop().unwrap()),
            _ => {
                out.push(merged_chunk(window.iter()));
                window.clear();
            }
        };
        for chunk in chunks {
            if window.is_empty() {
                window.push(chunk);
                continue;
            }
            let candidate = merged_chunk(window.iter().chain([&chunk]));
            if chunk.headings == window[0].headings
                && h.count_chunk_tokens(&candidate) <= h.max_tokens()
            {
                window.push(chunk);
            } else {
                flush(&mut window, &mut out);
                window.push(chunk);
            }
        }
        flush(&mut window, &mut out);
        out
    }

    fn linear_merge<T: ChunkTokenizer>(
        h: &HybridChunker<T>,
        chunks: Vec<DocChunk>,
    ) -> Vec<DocChunk> {
        let mut out = Vec::new();
        let mut sink = |c| {
            out.push(c);
            true
        };
        let mut m = PeerMerger::default();
        for c in chunks {
            assert!(h.merge_push(&mut m, c, &mut sink));
        }
        assert!(h.merge_flush(&mut m, &mut sink));
        out
    }

    /// A non-additive "tokenizer": a token per started 4 characters, so the
    /// joined text counts differently from the sum of its parts and the
    /// delimiter's measured cost is negative — the running estimate is
    /// re-anchored and the final window shrunk back.
    struct QuadCharTok(usize);
    impl ChunkTokenizer for QuadCharTok {
        fn count_tokens(&self, text: &str) -> usize {
            text.chars().count().div_ceil(4)
        }
        fn max_tokens(&self) -> usize {
            self.0
        }
    }

    /// Pseudo-random chunks: short texts of 1–12 words under one of three
    /// heading paths (runs of equal headings, as the walk yields them).
    fn random_chunks(seed: u64, n: usize) -> Vec<DocChunk> {
        let mut state = seed;
        let mut next = move |m: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % m
        };
        let headings = [
            None,
            Some(vec!["A".to_string()]),
            Some(vec!["A".into(), "B".into()]),
        ];
        let mut current = 0;
        (0..n)
            .map(|i| {
                if next(4) == 0 {
                    current = next(3) as usize;
                }
                let words = 1 + next(12) as usize;
                let text = (0..words)
                    .map(|w| ["x", "lorem", "ipsum", "dolor", "sit"][(w + i) % 5])
                    .collect::<Vec<_>>()
                    .join(" ");
                DocChunk {
                    text,
                    headings: headings[current].clone(),
                    doc_items: vec![ChunkItem {
                        self_ref: format!("#/texts/{i}"),
                        kind: ChunkItemKind::Text,
                        text: Arc::from(""),
                    }],
                }
            })
            .collect()
    }

    /// #782 (docling-core#823): the linear peer merge gives exactly the
    /// chunks of the quadratic one, with an additive and a non-additive
    /// tokenizer, over many budgets.
    #[test]
    fn linear_peer_merge_matches_the_quadratic_one() {
        for seed in 0..40 {
            let chunks = random_chunks(seed, 60);
            for max in [3, 8, 16, 40, 200] {
                let h = HybridChunker::new(WordTok(max));
                assert_eq!(
                    linear_merge(&h, chunks.clone()),
                    quadratic_merge(&h, chunks.clone()),
                    "words, seed {seed}, max {max}"
                );
                let h = HybridChunker::new(QuadCharTok(max));
                assert_eq!(
                    linear_merge(&h, chunks.clone()),
                    quadratic_merge(&h, chunks.clone()),
                    "chars/4, seed {seed}, max {max}"
                );
            }
        }
    }

    /// 10k tiny paragraphs at an 8192-token budget — docling-core#823's
    /// benchmark. `cargo test -p docling-core --release -- --ignored
    /// peer_merge_bench --nocapture` prints both timings.
    #[test]
    #[ignore]
    fn peer_merge_bench() {
        let chunks: Vec<DocChunk> = (0..10_000)
            .map(|i| DocChunk {
                text: format!("Paragraph number {i} is short."),
                headings: Some(vec!["Section".into()]),
                doc_items: Vec::new(),
            })
            .collect();
        let h = HybridChunker::new(WordTok(8192));
        let t = std::time::Instant::now();
        let fast = linear_merge(&h, chunks.clone());
        let linear = t.elapsed();
        let t = std::time::Instant::now();
        let slow = quadratic_merge(&h, chunks);
        let quadratic = t.elapsed();
        assert_eq!(fast, slow);
        println!(
            "linear {linear:?}, quadratic {quadratic:?}, {} chunks",
            fast.len()
        );
    }

    /// A table from first-class cells `(text, row, col, row_span,
    /// column_header)`, its grid repeating a spanning cell's text.
    fn cell_table(
        num_rows: usize,
        num_cols: usize,
        cells: &[(&str, usize, usize, usize, bool)],
    ) -> Table {
        let mut rows = vec![vec![String::new(); num_cols]; num_rows];
        for &(text, r, c, span, _) in cells {
            for row in rows.iter_mut().skip(r).take(span) {
                row[c] = text.into();
            }
        }
        Table {
            rows,
            cells: Some(
                cells
                    .iter()
                    .map(|&(text, r, c, span, ched)| crate::TableCell {
                        text: text.into(),
                        bbox: None,
                        start_row: r,
                        start_col: c,
                        row_span: span,
                        col_span: 1,
                        column_header: ched,
                        row_header: false,
                        row_section: false,
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// #778 (docling-core#767, 2.102): the Markdown table and the triplet
    /// chunk agree on the header rows — upstream's parametrized
    /// `test_table_header_rows_in_markdown_and_dataframe`, plus the issue's
    /// two tables. Expected texts are docling-core 2.102.0's (compact
    /// Markdown, `HierarchicalChunker` chunk text).
    #[test]
    fn markdown_and_triplets_share_the_header_rows() {
        type Case<'a> = (
            &'a str,
            usize,
            usize,
            Vec<(&'a str, usize, usize, usize, bool)>,
            &'a str,
            &'a str,
        );
        let cases: Vec<Case> = vec![
            (
                "rows under a row-spanning header stay in the body",
                2,
                2,
                vec![("Price", 0, 0, 1, true), ("Category", 0, 1, 2, true), ("10.00", 1, 0, 1, false)],
                "| Price | Category |\n| - | - |\n| 10.00 | Category |",
                "10.00, Category = Category",
            ),
            (
                "a row header flagged as column header stays in the body",
                3,
                3,
                vec![
                    ("Year", 0, 0, 1, true),
                    ("Month", 0, 1, 1, true),
                    ("Revenue", 0, 2, 1, true),
                    ("2025", 1, 0, 2, true),
                    ("January", 1, 1, 1, false),
                    ("$134", 1, 2, 1, false),
                    ("February", 2, 1, 1, false),
                    ("$150", 2, 2, 1, false),
                ],
                "| Year | Month | Revenue |\n| - | - | - |\n| 2025 | January | $134 |\n| 2025 | February | $150 |",
                "2025, Month = January. 2025, Revenue = $134. 2025, Month = February. 2025, Revenue = $150",
            ),
            (
                "stacked header with an unmarked row label",
                3,
                3,
                vec![
                    ("", 0, 0, 1, true),
                    ("% of Total", 0, 1, 1, true),
                    ("% of Total", 0, 2, 1, true),
                    ("class label", 1, 0, 1, false),
                    ("Train", 1, 1, 1, true),
                    ("Test", 1, 2, 1, true),
                    ("Caption", 2, 0, 1, false),
                    ("2.5", 2, 1, 1, false),
                    ("2.4", 2, 2, 1, false),
                ],
                "| class label | % of Total - Train | % of Total - Test |\n| - | - | - |\n| Caption | 2.5 | 2.4 |",
                "Caption, % of Total.Train = 2.5. Caption, % of Total.Test = 2.4",
            ),
            (
                "a partially flagged first row stays the header",
                2,
                2,
                vec![("Name", 0, 0, 1, true), ("Value", 0, 1, 1, false), ("A", 1, 0, 1, false), ("1", 1, 1, 1, false)],
                "| Name | Value |\n| - | - |\n| A | 1 |",
                "A, Value = 1",
            ),
            (
                "no flags: Markdown promotes row 0, triplets do not",
                2,
                2,
                vec![("Name", 0, 0, 1, false), ("Value", 0, 1, 1, false), ("A", 1, 0, 1, false), ("1", 1, 1, 1, false)],
                "| Name | Value |\n| - | - |\n| A | 1 |",
                "Name, 1 = Value. A, 1 = 1",
            ),
            (
                "row headers flagged as column headers stay in the body",
                2,
                2,
                vec![("2025", 0, 0, 1, true), ("$134", 0, 1, 1, false), ("2026", 1, 0, 1, true), ("$150", 1, 1, 1, false)],
                "|  |  |\n| - | - |\n| 2025 | $134 |\n| 2026 | $150 |",
                "2025, 1 = $134. 2026, 1 = $150",
            ),
            (
                "a form with flagged first-column labels is all data",
                3,
                2,
                vec![
                    ("Name", 0, 0, 1, true),
                    ("Bob", 0, 1, 1, false),
                    ("Age", 1, 0, 1, true),
                    ("42", 1, 1, 1, false),
                    ("City", 2, 0, 1, true),
                    ("Paris", 2, 1, 1, false),
                ],
                "|  |  |\n| - | - |\n| Name | Bob |\n| Age | 42 |\n| City | Paris |",
                "Name, 1 = Bob. Age, 1 = 42. City, 1 = Paris",
            ),
            (
                "a partly flagged row 0 above a stacked header row",
                3,
                3,
                vec![
                    ("Region", 0, 0, 1, true),
                    ("2025", 0, 1, 1, false),
                    ("", 0, 2, 1, false),
                    ("", 1, 0, 1, false),
                    ("Q1", 1, 1, 1, true),
                    ("Q2", 1, 2, 1, true),
                    ("North", 2, 0, 1, false),
                    ("1", 2, 1, 1, false),
                    ("2", 2, 2, 1, false),
                ],
                "| Region | 2025 - Q1 | Q2 |\n| - | - | - |\n| North | 1 | 2 |",
                "North, 2025.Q1 = 1. North, Q2 = 2",
            ),
        ];
        for (name, rows, cols, cells, md, triplets) in cases {
            let t = cell_table(rows, cols, &cells);
            assert_eq!(
                crate::markdown::render_table(&t, true),
                md,
                "{name}: markdown"
            );
            assert_eq!(triplet_table_text(&t), triplets, "{name}: triplets");
        }
    }

    /// #1289 K12 (docling-core#1050, 2.109): a header cell spanning both
    /// header rows names its column once — upstream's `Caption, Count =
    /// 22524`, which 2.108 printed as `Caption, Count.Count = 22524`.
    #[test]
    fn row_spanning_header_names_its_column_once() {
        let t = cell_table(
            3,
            3,
            &[
                ("class label", 0, 0, 2, true),
                ("Count", 0, 1, 2, true),
                ("% of Total", 0, 2, 1, true),
                ("Train", 1, 2, 1, true),
                ("Caption", 2, 0, 1, false),
                ("22524", 2, 1, 1, false),
                ("2.5", 2, 2, 1, false),
            ],
        );
        assert_eq!(
            triplet_table_text(&t),
            "Caption, Count = 22524. Caption, % of Total.Train = 2.5"
        );
    }

    /// #777 (docling-core#857, 2.102): a rich header cell spanning two
    /// columns repeats in both — upstream's `col_span_rich_table_doc`. Its
    /// blocks sit on the anchor only and the covered position's flat text is
    /// blank, so LaTeX and the triplets must resolve the anchor themselves.
    #[test]
    fn a_column_spanning_rich_cell_repeats_in_every_column() {
        let mut t = cell_table(
            2,
            3,
            &[
                ("", 0, 0, 1, true),
                ("Partner", 0, 1, 1, true),
                ("Status", 1, 0, 1, false),
                ("Done", 1, 1, 1, false),
                ("Open", 1, 2, 1, false),
            ],
        );
        if let Some(cells) = t.cells.as_mut() {
            cells[1].col_span = 2;
        }
        let mut blocks = vec![vec![Vec::new(); 3]; 2];
        blocks[0][1] = vec![Node::Paragraph {
            text: "Partner".into(),
        }];
        t.cell_blocks = Some(blocks);
        assert_eq!(
            t.rows[0][2], "",
            "the covered position carries no text of its own"
        );
        assert_eq!(
            triplet_table_text(&t),
            "Status, Partner = Done. Status, Partner = Open"
        );
        let latex = crate::latex::render_table(&t);
        assert!(
            latex.contains(" & Partner & Partner \\\\ \\hline\nStatus & Done & Open \\\\ \\hline"),
            "{latex}"
        );
        // Markdown reads the flat text, which the backends now fill.
        t.rows[0][2] = "Partner".into();
        assert_eq!(
            crate::markdown::render_table(&t, true),
            "|  | Partner | Partner |\n| - | - | - |\n| Status | Done | Open |"
        );
    }

    #[test]
    fn hybrid_merges_small_peers_and_splits_large() {
        let doc = doc_with(vec![
            Node::Heading {
                level: 2,
                text: "S".into(),
            },
            Node::Paragraph { text: "a b".into() },
            Node::Paragraph { text: "c d".into() },
        ]);
        let chunks = HybridChunker::new(WordTok(16)).chunk(&doc);
        assert_eq!(chunks.len(), 1, "peers under one heading merge");
        assert_eq!(chunks[0].text, "a b\nc d");

        let long = "w ".repeat(40).trim().to_string();
        let doc = doc_with(vec![Node::Paragraph { text: long }]);
        let chunks = HybridChunker::new(WordTok(16)).chunk(&doc);
        assert!(chunks.len() > 1, "oversized paragraph splits");
        for c in &chunks {
            assert!(WordTok(16).count_tokens(&contextualize(c)) <= 16);
        }
    }

    #[test]
    fn semchunk_prefers_newlines_then_sentences() {
        let tok = WordTok(4);
        let out = semchunk("one two three. four five six\nseven eight", 4, &tok);
        assert!(out.iter().all(|c| tok.count_tokens(c) <= 4), "{out:?}");
    }

    /// #1065: a literal `$` in running text (prices) is not an inline-formula
    /// delimiter — the paragraph stays one item, its text verbatim.
    #[test]
    fn dollar_amounts_are_not_inline_formulas() {
        for text in [
            "costs $5 and $0.25",
            "a bet of $5 riding on the game. The player has just won $6 on the game.",
            "pay $10, get $ 3 back",
        ] {
            assert_eq!(
                inline_segments(text),
                vec![text.to_string()],
                "{text:?} was split"
            );
            let doc = doc_with(vec![Node::Paragraph { text: text.into() }]);
            let chunks = HierarchicalChunker.chunk(&doc);
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].text, text);
            assert_eq!(chunks[0].doc_items.len(), 1);
            assert_eq!(chunks[0].doc_items[0].text.as_ref(), text);
        }
    }

    /// Real inline formulas keep their own item, re-wrapped as `$$…$$`.
    #[test]
    fn dollar_math_inline_formulas_still_split() {
        assert_eq!(
            inline_segments("where $E=mc^2$ holds"),
            vec!["where", "$$E=mc^2$$", "holds"]
        );
        assert_eq!(inline_segments("$x$"), vec!["$$x$$"]);
    }

    /// With structured runs, only a `formula` run's LaTeX is a formula — a
    /// price next to a real equation stays plain text.
    #[test]
    fn formula_runs_decide_inline_formulas() {
        let runs = vec![
            crate::InlineRun {
                text: "costs $5, and".into(),
                ..Default::default()
            },
            crate::InlineRun {
                text: "x + 1".into(),
                formula: true,
                ..Default::default()
            },
            crate::InlineRun {
                text: "is $6".into(),
                ..Default::default()
            },
        ];
        let segs: Vec<String> = inline_segments_tagged("costs $5, and $x + 1$ is $6", &runs)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(segs, vec!["costs $5, and", "$$x + 1$$", "is $6"]);
    }

    #[test]
    fn inline_segments_edge_cases() {
        // Links: nested balanced brackets, unbalanced leading bracket, balanced
        // parens in URL, empty label, empty URL, unsafe scheme, multi-byte UTF-8.
        assert_eq!(
            inline_segments("see [[ 1 ]](#ref) here"),
            vec!["see", "[[ 1 ]](#ref)", "here"]
        );
        assert_eq!(
            inline_segments("[ [*note*](https://example.com) ]"),
            vec!["[", "[*note*](https://example.com)", "]"]
        );
        assert_eq!(
            inline_segments("[a]b](https://example.com)"),
            vec!["[a]b](https://example.com)"]
        );
        assert_eq!(
            inline_segments("[Duck](https://en.wikipedia.org/wiki/Duck_(film))!"),
            vec!["[Duck](https://en.wikipedia.org/wiki/Duck_(film))", "!"]
        );
        assert_eq!(inline_segments("[a](x)[b](y)"), vec!["[a](x)", "[b](y)"]);
        assert_eq!(
            inline_segments("[a]((x[b](y))"),
            vec!["[a]((x", "[b](y)", ")"]
        );
        assert_eq!(inline_segments("[a]()"), vec!["[a]()"]);
        assert_eq!(
            inline_segments("[](https://x.test)"),
            vec!["[](https://x.test)"]
        );
        assert_eq!(
            inline_segments("click [here](javascript:alert(1)) now"),
            vec!["click here now"]
        );
        assert_eq!(
            inline_segments("café [naïve](https://example.com/ü) résumé"),
            vec!["café", "[naïve](https://example.com/ü)", "résumé"]
        );

        // Code spans: multi-backtick, space trimming, unmatched outer run
        // falling through to shorter inner run, whitespace-only span.
        assert_eq!(
            inline_segments("run ``a ` b`` end"),
            vec!["run", "```\na ` b\n```", "end"]
        );
        assert_eq!(inline_segments("` a `"), vec!["```\na\n```"]);
        assert_eq!(inline_segments("`  `"), vec!["`  `"]);
        assert_eq!(inline_segments("```a``"), vec!["`", "```\na\n```"]);

        // Formatted spans: longest-first, whitespace-only literal, adjacent
        // spans with space stripping, multi-byte UTF-8.
        assert_eq!(
            inline_segments("***hi*** and **bold** and *it* and ~~old~~"),
            vec!["***hi***", "and", "**bold**", "and", "*it*", "and", "~~old~~"]
        );
        assert_eq!(inline_segments("* * ok"), vec!["* * ok"]);
        assert_eq!(inline_segments("*αβ* **γδ**"), vec!["*αβ*", "**γδ**"]);

        // Formulas: literal $$, multi-byte UTF-8 around $.
        assert_eq!(inline_segments("a $$ b"), vec!["a $$ b"]);
        assert_eq!(
            inline_segments("über $λ+1$ Ende"),
            vec!["über", "$$λ+1$$", "Ende"]
        );
    }

    /// Exercises large plain-text and repeated-marker inputs that used to be
    /// quadratic in `inline_segments_tagged`. Asserts exact output without a
    /// wall-clock threshold so the test stays deterministic on slow CI and
    /// emulated architectures (such as s390x).
    #[test]
    fn inline_segments_linear_time_regression() {
        let cases = [
            "a".repeat(100_000),
            format!("{}{}", "[".repeat(50_000), "](".repeat(10)),
            "[a](b".repeat(10_000),
            "](".repeat(25_000),
            format!("{}{}", "[a]((".repeat(10_000), ")"),
            "`".repeat(50_000),
            "* ".repeat(25_000),
            "~~ ".repeat(20_000),
            "$a ".repeat(20_000),
        ];
        for text in cases {
            assert_eq!(inline_segments(&text), vec![text]);
        }
    }

    fn naive_split_by_token_limit<T: ChunkTokenizer>(
        text: &[char],
        token_limit: usize,
        tok: &T,
    ) -> (String, Vec<char>) {
        if token_limit == 0 || text.is_empty() {
            return (String::new(), text.to_vec());
        }
        let full: String = text.iter().collect();
        if tok.count_tokens(&full) <= token_limit {
            return (full, Vec::new());
        }
        let (mut lo, mut hi) = (0usize, text.len());
        let mut best: Option<usize> = None;
        while lo <= hi {
            let mid = (lo + hi) / 2;
            let head: String = text[..mid].iter().collect();
            if tok.count_tokens(&head) <= token_limit {
                best = Some(mid);
                lo = mid + 1;
            } else {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
        let mut best_idx = match best {
            Some(b) if b > 0 => b,
            _ => return (String::new(), text.to_vec()),
        };
        if let Some(pos) = text[..best_idx].iter().rposition(|c| *c == ' ') {
            if pos > 0 {
                best_idx = pos;
            }
        }
        (text[..best_idx].iter().collect(), text[best_idx..].to_vec())
    }

    fn naive_line_chunk_text<T: ChunkTokenizer>(
        lines: &[&str],
        tok: &T,
        max_tokens: usize,
    ) -> Vec<String> {
        let mut chunks: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut current_len = 0usize;
        for &line in lines {
            let mut remaining: Vec<char> = line.chars().collect();
            loop {
                let rem_str: String = remaining.iter().collect();
                let line_tokens = tok.count_tokens(&rem_str);
                let available = max_tokens.saturating_sub(current_len);
                if line_tokens <= available {
                    current.push_str(&rem_str);
                    current_len += line_tokens;
                    break;
                }
                if line_tokens <= max_tokens {
                    chunks.push(std::mem::take(&mut current));
                    current_len = 0;
                    continue;
                }
                let (mut take, mut rest) = naive_split_by_token_limit(&remaining, available, tok);
                if take.is_empty() {
                    if rest.is_empty() {
                        break;
                    }
                    take = rest[..1].iter().collect();
                    rest = rest[1..].to_vec();
                }
                current.push('\n');
                current.push_str(&take);
                chunks.push(std::mem::take(&mut current));
                current_len = 0;
                remaining = rest;
            }
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        chunks
    }

    #[test]
    fn line_chunk_text_matches_naive_reference() {
        let inputs: Vec<Vec<&str>> = vec![
            vec!["r0, col1 = v1. r0, col2 = v2. r1, col1 = v3. r1, col2 = v4. r2, col1 = v5"],
            vec!["café, naïve = 日本語. 🌍, αβγ = 🚀✨🎉. λ, μ = δ"],
            vec!["   leading   spaces   and    gaps   here   "],
            vec!["supercalifragilisticexpialidociouswithoutanyspaces"],
            vec!["", "short", ""],
            vec![
                "a b",
                "c0, h1 = v1. c0, h2 = v2. c0, h3 = v3. c0, h4 = v4. c0, h5 = v5",
                "tail word",
            ],
        ];
        for lines in &inputs {
            for max in [0, 1, 2, 3, 5, 16, 64] {
                assert_eq!(
                    line_chunk_text(lines, &WordTok(max), max),
                    naive_line_chunk_text(lines, &WordTok(max), max),
                    "WordTok({max}) on {lines:?}"
                );
                assert_eq!(
                    line_chunk_text(lines, &QuadCharTok(max), max),
                    naive_line_chunk_text(lines, &QuadCharTok(max), max),
                    "QuadCharTok({max}) on {lines:?}"
                );
            }
        }
    }

    struct CountingWordTok {
        max: usize,
        bytes_seen: std::cell::Cell<usize>,
    }

    impl CountingWordTok {
        fn new(max: usize) -> Self {
            Self {
                max,
                bytes_seen: std::cell::Cell::new(0),
            }
        }
    }

    impl ChunkTokenizer for CountingWordTok {
        fn count_tokens(&self, text: &str) -> usize {
            self.bytes_seen.set(self.bytes_seen.get() + text.len());
            text.split_whitespace().count()
        }

        fn max_tokens(&self) -> usize {
            self.max
        }
    }

    #[test]
    fn line_chunk_text_linear_token_work() {
        let mut line = String::new();
        for i in 0..2_000 {
            if i > 0 {
                line.push_str(". ");
            }
            line.push_str(&format!("row{i}, col{} = val{i}", i % 17));
        }
        let tok = CountingWordTok::new(64);
        let chunks = line_chunk_text(&[line.as_str()], &tok, 64);
        assert!(chunks.len() > 100);
        for c in &chunks {
            assert!(c.split_whitespace().count() <= 64);
        }
        assert!(
            tok.bytes_seen.get() <= line.len() * 32,
            "super-linear tokenization: {} bytes seen for {}-byte line",
            tok.bytes_seen.get(),
            line.len()
        );
    }

    #[test]
    fn hybrid_triplet_table_linear_scaling_and_refs() {
        let make_table = |rows: usize, cols: usize| -> Table {
            let mut grid = Vec::with_capacity(rows + 1);
            grid.push((0..cols).map(|c| format!("h{c}")).collect());
            for r in 0..rows {
                grid.push((0..cols).map(|c| format!("r{r}c{c}")).collect());
            }
            Table {
                rows: grid,
                ..Default::default()
            }
        };
        let t0 = make_table(40, 30);
        let t1 = make_table(40, 30);
        let t2 = make_table(2, 2);
        let total_triplet_bytes = triplet_table_text(&t0).len() + triplet_table_text(&t1).len();
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "Section 1".into(),
            },
            Node::Table(t0),
            Node::Heading {
                level: 1,
                text: "Section 2".into(),
            },
            Node::Table(t1),
            Node::Heading {
                level: 1,
                text: "Small".into(),
            },
            Node::Table(t2),
        ]);
        let tok = CountingWordTok::new(64);
        let h = HybridChunker::new(tok);
        let chunks = h.chunk(&doc);
        assert!(chunks.len() > 100);
        let mut seen_t0 = 0usize;
        let mut seen_t1 = 0usize;
        for c in &chunks {
            assert!(
                contextualize(c).split_whitespace().count() <= 64,
                "chunk over budget"
            );
            match c.headings.as_deref() {
                Some([s]) if s == "Section 1" => {
                    assert_eq!(c.doc_items.len(), 1);
                    assert_eq!(c.doc_items[0].self_ref, "#/tables/0");
                    assert_eq!(c.doc_items[0].kind, ChunkItemKind::Table);
                    assert!(!c.doc_items[0].text.is_empty());
                    seen_t0 += 1;
                }
                Some([s]) if s == "Section 2" => {
                    assert_eq!(c.doc_items.len(), 1);
                    assert_eq!(c.doc_items[0].self_ref, "#/tables/1");
                    assert_eq!(c.doc_items[0].kind, ChunkItemKind::Table);
                    assert!(!c.doc_items[0].text.is_empty());
                    seen_t1 += 1;
                }
                Some([s]) if s == "Small" => {
                    assert_eq!(c.doc_items.len(), 1);
                    assert_eq!(c.doc_items[0].self_ref, "#/tables/2");
                    assert_eq!(c.doc_items[0].kind, ChunkItemKind::Table);
                    assert_eq!(c.doc_items[0].text.as_ref(), c.text);
                }
                other => panic!("unexpected headings: {other:?}"),
            }
        }
        assert!(seen_t0 > 50 && seen_t1 > 50);
        assert!(
            h.tokenizer().bytes_seen.get() <= total_triplet_bytes * 32,
            "super-linear tokenization: {} bytes seen for {total_triplet_bytes} triplet bytes",
            h.tokenizer().bytes_seen.get()
        );
    }

    /// With a real non-monotone WordPiece tokenizer (`tests/data/chunks/tokenizer.json`),
    /// gallop-and-bisect may probe different mid-word prefixes than docling's
    /// full-remainder `len / 2` bisect. Assert the actual guarantees: every
    /// piece stays within budget, pieces reassemble losslessly, and splits
    /// happen on space boundaries when spaces are available.
    #[cfg(feature = "chunking")]
    #[test]
    fn line_chunk_text_and_hybrid_invariants_with_real_tokenizer() {
        let tok_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/data/chunks/tokenizer.json");
        if !tok_path.exists() {
            return;
        }
        let words = [
            "tokenization",
            "internationalization",
            "supercalifragilistic",
            "café",
            "naïve",
            "measurement",
            "configuration",
            "12345.67",
        ];
        let cols = 15usize;
        let rows = 40usize;
        let mut grid = Vec::with_capacity(rows + 1);
        grid.push(
            (0..cols)
                .map(|c| format!("header_{}", words[c % words.len()]))
                .collect(),
        );
        for r in 0..rows {
            grid.push(
                (0..cols)
                    .map(|c| format!("{}_{r}_{c}", words[(r + c) % words.len()]))
                    .collect(),
            );
        }
        let table = Table {
            rows: grid,
            ..Default::default()
        };
        let triplet = triplet_table_text(&table);
        let doc = doc_with(vec![
            Node::Heading {
                level: 1,
                text: "Oversized table".into(),
            },
            Node::Table(table),
        ]);

        for max in [32, 64, 128, 254] {
            let tok = HuggingFaceTokenizer::from_file(&tok_path, max).expect("load tokenizer.json");
            let pieces = line_chunk_text(&[triplet.as_str()], &tok, max);
            assert!(pieces.len() > 1, "expected split at max={max}");
            for p in &pieces {
                let count = tok.count_tokens(p);
                assert!(count <= max, "piece over budget at max={max}: {count}");
            }
            let reassembled: String = pieces
                .iter()
                .map(|p| p.strip_prefix('\n').unwrap_or(p))
                .collect();
            assert_eq!(reassembled, triplet, "lossless reassembly at max={max}");
            for pair in pieces.windows(2) {
                let next = pair[1].strip_prefix('\n').unwrap_or(&pair[1]);
                let tail_start = ceil_char_boundary(&pair[0], pair[0].len().saturating_sub(24));
                let head_end = floor_char_boundary(next, next.len().min(24));
                assert!(
                    next.starts_with(' '),
                    "mid-word cut at max={max}: {:?} | {:?}",
                    pair[0].get(tail_start..).unwrap_or(&pair[0]),
                    next.get(..head_end).unwrap_or(next)
                );
            }

            let h = HybridChunker::new(tok);
            let chunks = h.chunk(&doc);
            assert!(chunks.len() > 1, "expected hybrid split at max={max}");
            for c in &chunks {
                let count = h.tokenizer().count_tokens(&contextualize(c));
                assert!(
                    count <= max,
                    "hybrid chunk over budget at max={max}: {count}"
                );
                assert_eq!(c.doc_items.len(), 1);
                assert_eq!(c.doc_items[0].self_ref, "#/tables/0");
                assert_eq!(c.doc_items[0].kind, ChunkItemKind::Table);
            }
        }
    }

    #[test]
    fn split_table_chunks_share_item_text_arc() {
        let mut rows = Vec::with_capacity(61);
        rows.push((0..5).map(|c| format!("h{c}")).collect());
        for r in 0..60 {
            rows.push((0..5).map(|c| format!("r{r}c{c}")).collect());
        }
        let doc = doc_with(vec![Node::Table(Table {
            rows,
            ..Default::default()
        })]);

        for table_format in [TableFormat::Triplet, TableFormat::Markdown] {
            for merge_peers in [true, false] {
                let h = HybridChunker::new(WordTok(40))
                    .with_table_format(table_format)
                    .with_merge_peers(merge_peers);
                let chunks = h.chunk(&doc);
                assert!(
                    chunks.len() > 20,
                    "expected >20 chunks for {table_format:?} merge_peers={merge_peers}, got {}",
                    chunks.len()
                );
                let first_text = &chunks[0].doc_items[0].text;
                for c in &chunks {
                    assert_eq!(c.doc_items.len(), 1);
                    assert!(
                        Arc::ptr_eq(first_text, &c.doc_items[0].text),
                        "split chunk deep-copied ChunkItem::text for {table_format:?} merge_peers={merge_peers}"
                    );
                }

                let mut streamed = Vec::new();
                h.chunk_with(&doc, &mut |c| {
                    streamed.push(c);
                    true
                });
                assert_eq!(streamed, chunks);
            }
        }
    }

    #[test]
    fn split_using_plain_text_honors_early_cancellation() {
        let mut rows = Vec::with_capacity(41);
        rows.push((0..6).map(|c| format!("h{c}")).collect());
        for r in 0..40 {
            rows.push((0..6).map(|c| format!("r{r}c{c}")).collect());
        }
        let doc = doc_with(vec![Node::Table(Table {
            rows,
            ..Default::default()
        })]);
        let h = HybridChunker::new(WordTok(32));
        let mut seen = 0usize;
        h.chunk_with(&doc, &mut |_| {
            seen += 1;
            seen < 3
        });
        assert_eq!(seen, 3);
    }

    #[test]
    fn deeply_nested_tables_stay_bounded() {
        let mut inner = Table {
            rows: vec![
                vec!["H0".into(), "H1".into(), "H2".into(), "H3".into()],
                vec!["deep_leaf".into(), "v1".into(), "v2".into(), "v3".into()],
            ],
            ..Default::default()
        };
        for level in 0..9 {
            let mut blocks = vec![vec![Vec::new(); 4]; 2];
            blocks[1][0] = vec![Node::Table(inner)];
            inner = Table {
                rows: vec![
                    vec!["A".into(), "B".into(), "C".into(), "D".into()],
                    vec![format!("lvl{level}"), "x".into(), "y".into(), "z".into()],
                ],
                cell_blocks: Some(blocks),
                ..Default::default()
            };
        }

        let triplet = triplet_table_text(&inner);
        assert!(
            triplet.len() < 64 * 1024,
            "triplet expanded unexpectedly: {} bytes",
            triplet.len()
        );
        assert!(triplet.contains("lvl6"), "expected lvl6 in {triplet:?}");

        let md = markdown_table_text(&inner);
        assert!(
            md.len() < 64 * 1024,
            "markdown expanded unexpectedly: {} bytes",
            md.len()
        );
        assert!(md.contains("lvl6"), "expected lvl6 in {md:?}");

        // Depth-1 nested table still serializes its inner structure normally.
        let leaf = Table {
            rows: vec![
                vec!["K".into(), "V".into()],
                vec!["r1".into(), "leaf_val".into()],
            ],
            structure: Some(crate::document::TableStructure {
                col_header: vec![vec![true, true], vec![false, false]],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut blocks = vec![vec![Vec::new(); 2]; 2];
        blocks[1][1] = vec![Node::Table(leaf)];
        let one_deep = Table {
            rows: vec![
                vec!["Outer".into(), "Inner".into()],
                vec!["row".into(), "ignored".into()],
            ],
            structure: Some(crate::document::TableStructure {
                col_header: vec![vec![true, true], vec![false, false]],
                ..Default::default()
            }),
            cell_blocks: Some(blocks),
            ..Default::default()
        };
        assert!(triplet_table_text(&one_deep).contains("r1, V = leaf_val"));
        let one_deep_md = markdown_table_text(&one_deep);
        assert!(
            one_deep_md.contains("&#124; r1  &#124; leaf_val &#124;"),
            "unexpected one-deep markdown: {one_deep_md:?}"
        );
    }

    #[test]
    fn wide_nested_table_and_spanned_rich_cell_stay_bounded() {
        let wide_inner = Table {
            rows: vec![
                (0..100).map(|c| format!("col{c}")).collect(),
                (0..100).map(|c| format!("val{c}_payload")).collect(),
            ],
            ..Default::default()
        };
        let mut blocks = vec![vec![Vec::new(); 100]; 2];
        blocks[1][0] = vec![Node::Table(wide_inner)];
        let wide_outer = Table {
            rows: vec![
                (0..100).map(|c| format!("h{c}")).collect(),
                (0..100).map(|c| format!("v{c}")).collect(),
            ],
            cell_blocks: Some(blocks),
            ..Default::default()
        };
        let triplet_nested = triplet_table_text_inner(&wide_outer, 1);
        assert!(
            triplet_nested.len() < MAX_NESTED_TABLE_BYTES,
            "nested triplet bypassed byte cap: {}",
            triplet_nested.len()
        );
        let md_nested = markdown_table_text_inner(&wide_outer, 1);
        assert!(
            md_nested.len() < MAX_NESTED_TABLE_BYTES,
            "nested markdown bypassed byte cap: {}",
            md_nested.len()
        );

        // A 20x20 spanning rich cell should render its anchor once and stay identical.
        let mut span_rows = vec![vec![String::new(); 20]; 20];
        span_rows[0][0] = "anchor".into();
        let mut span_blocks = vec![vec![Vec::new(); 20]; 20];
        span_blocks[0][0] = vec![Node::Paragraph {
            text: "Rich span text".into(),
        }];
        let mut col_cont = vec![vec![true; 20]; 20];
        let mut row_cont = vec![vec![true; 20]; 20];
        for row in &mut col_cont {
            row[0] = false;
        }
        row_cont[0].fill(false);
        let spanned = Table {
            rows: span_rows,
            structure: Some(crate::document::TableStructure {
                col_header: vec![vec![false; 20]; 20],
                row_header: vec![vec![false; 20]; 20],
                col_continuation: col_cont,
                row_continuation: row_cont,
                ..Default::default()
            }),
            cell_blocks: Some(span_blocks),
            ..Default::default()
        };
        let t_out = triplet_table_text(&spanned);
        assert!(t_out.contains("Rich span text"));
    }

    #[test]
    fn peer_merger_caches_heading_overhead_and_matches_quadratic() {
        use std::cell::Cell;

        struct CountingTok<'a> {
            max: usize,
            calls: &'a Cell<usize>,
            heading_calls: &'a Cell<usize>,
            needle: &'a str,
        }
        impl ChunkTokenizer for CountingTok<'_> {
            fn count_tokens(&self, text: &str) -> usize {
                self.calls.set(self.calls.get() + 1);
                if text.contains(self.needle) {
                    self.heading_calls.set(self.heading_calls.get() + 1);
                }
                text.split_whitespace().count()
            }
            fn max_tokens(&self) -> usize {
                self.max
            }
        }

        // Parity check against quadratic_merge on non-additive QuadCharTok.
        let h_quad = HybridChunker::new(QuadCharTok(20));
        let chunks = random_chunks(42, 120);
        assert_eq!(
            linear_merge(&h_quad, chunks.clone()),
            quadratic_merge(&h_quad, chunks)
        );

        // 200 single-token chunks sharing a long heading: empty-window overhead
        // should be computed once (overflow checks still count the heading).
        let calls = Cell::new(0);
        let heading_calls = Cell::new(0);
        let needle = "LONG_HEADING_SENTINEL";
        let heading = format!(
            "{needle} {}",
            (0..19)
                .map(|i| format!("h{i}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let max_tokens = heading.split_whitespace().count() + 1;
        let h = HybridChunker::new(CountingTok {
            max: max_tokens,
            calls: &calls,
            heading_calls: &heading_calls,
            needle,
        });
        let single_chunks: Vec<DocChunk> = (0..200)
            .map(|i| DocChunk {
                text: format!("w{i}"),
                headings: Some(vec![heading.clone()]),
                doc_items: Vec::new(),
            })
            .collect();
        let _ = linear_merge(&h, single_chunks);
        // Without caching overhead: ~400 heading calls (200 empty-window + 199 overflow).
        // With caching overhead: 200 heading calls (1 empty-window + 199 overflow).
        assert!(
            heading_calls.get() <= 205,
            "expected cached heading overhead, got {} heading calls",
            heading_calls.get()
        );

        // Chunks without headings should never trigger an empty-window overhead count.
        let no_h_calls = Cell::new(0);
        let no_h_dummy = Cell::new(0);
        let h_none = HybridChunker::new(CountingTok {
            max: 1,
            calls: &no_h_calls,
            heading_calls: &no_h_dummy,
            needle: "never",
        });
        let plain_chunks: Vec<DocChunk> = (0..10)
            .map(|i| DocChunk {
                text: format!("a{i}b"),
                headings: None,
                doc_items: Vec::new(),
            })
            .collect();
        let _ = linear_merge(&h_none, plain_chunks);
        // 10 token counts + 3 delim probes + 9 overflow checks = 22 (would be 32 without skip).
        assert_eq!(no_h_calls.get(), 22);
    }

    #[test]
    fn nested_table_col0_amplification_bounded_at_depth_zero() {
        // 3-level nested table in column 0 matching f2b3873125aa: outer (10 cols)
        // repeats inner (9 cols), which repeats leaf (~1.5 KB) — without a
        // depth-0 nested-triplet byte cap, this expands to >100 KB (or >6 MB
        // for a 100-column outer table).
        let payload = "leaf_sentinel ".repeat(110);
        let leaf = Table {
            rows: vec![
                vec!["a".into(), "b".into(), "c".into()],
                vec![payload.clone(), "v1".into(), "v2".into()],
            ],
            ..Default::default()
        };
        let mut inner_blocks = vec![vec![Vec::new(); 9]; 2];
        inner_blocks[1][0] = vec![Node::Table(leaf)];
        let inner = Table {
            rows: vec![
                (0..9).map(|c| format!("ih{c}")).collect(),
                std::iter::once(payload.clone())
                    .chain((1..9).map(|c| format!("iv{c}")))
                    .collect(),
            ],
            cell_blocks: Some(inner_blocks),
            ..Default::default()
        };
        let mut outer_blocks = vec![vec![Vec::new(); 10]; 2];
        outer_blocks[1][0] = vec![Node::Table(inner)];
        let outer = Table {
            rows: vec![
                (0..10).map(|c| format!("oh{c}")).collect(),
                std::iter::once(payload)
                    .chain((1..10).map(|c| format!("ov{c}")))
                    .collect(),
            ],
            cell_blocks: Some(outer_blocks),
            ..Default::default()
        };
        let out = triplet_table_text(&outer);
        assert!(
            out.len() < MAX_NESTED_TABLE_BYTES,
            "depth-0 triplet expanded unexpectedly: {} bytes",
            out.len()
        );
        assert!(out.contains("leaf_sentinel"));

        // Wide top-level table with a large nested table in column 0 stays bounded.
        let wide_inner = Table {
            rows: vec![
                (0..100).map(|c| format!("col{c}")).collect(),
                (0..100).map(|c| format!("val{c}_payload")).collect(),
            ],
            ..Default::default()
        };
        let mut wide_blocks = vec![vec![Vec::new(); 100]; 2];
        wide_blocks[1][0] = vec![Node::Table(wide_inner)];
        let wide_outer = Table {
            rows: vec![
                (0..100).map(|c| format!("h{c}")).collect(),
                (0..100).map(|c| format!("v{c}")).collect(),
            ],
            cell_blocks: Some(wide_blocks),
            ..Default::default()
        };
        let wide_out = triplet_table_text(&wide_outer);
        assert!(
            wide_out.len() < MAX_NESTED_TABLE_BYTES,
            "depth-0 wide triplet bypassed byte cap: {} bytes",
            wide_out.len()
        );

        // A large flat table (> 64 KiB) with a tiny nested table in a value cell
        // keeps its normal triplet serialization instead of flattening.
        let tiny_leaf = Table {
            rows: vec![
                vec!["K".into(), "V".into()],
                vec!["r1".into(), "leaf_val".into()],
            ],
            structure: Some(crate::document::TableStructure {
                col_header: vec![vec![true, true], vec![false, false]],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut big_rows = Vec::with_capacity(201);
        big_rows.push((0..5).map(|c| format!("Col{c}")).collect::<Vec<_>>());
        let pad = "cell_data_".repeat(8);
        for r in 0..200 {
            big_rows.push(vec![
                format!("Row{r}"),
                pad.clone(),
                pad.clone(),
                pad.clone(),
                pad.clone(),
            ]);
        }
        let mut big_blocks = vec![vec![Vec::new(); 5]; 201];
        big_blocks[200][4] = vec![Node::Table(tiny_leaf)];
        let big_table = Table {
            rows: big_rows,
            structure: Some(crate::document::TableStructure {
                col_header: std::iter::once(vec![true; 5])
                    .chain(std::iter::repeat_n(vec![false; 5], 200))
                    .collect(),
                ..Default::default()
            }),
            cell_blocks: Some(big_blocks),
            ..Default::default()
        };
        let big_out = triplet_table_text(&big_table);
        assert!(big_out.len() > MAX_NESTED_TABLE_BYTES);
        assert!(big_out.contains("r1, V = leaf_val"));
        assert!(big_out.contains("Row0, Col1 = cell_data_"));
    }

    /// A long row label is repeated once per column, and the first cell of a
    /// one-column table once per row: without a bound the text is the label
    /// times the table's size. Past the floor and 64× the table's own text
    /// the table is written flat; a wide matrix with sentence-long labels
    /// and a large ordinary table keep their triplets.
    #[test]
    fn a_long_label_is_not_repeated_without_bound() {
        let table = |rows: Vec<Vec<String>>| Table {
            rows,
            ..Default::default()
        };
        let label = "label_word ".repeat(2_000); // 22 KB
        let cols = 1_000;
        let wide = table(vec![
            (0..cols).map(|c| format!("h{c}")).collect(),
            std::iter::once(label.clone())
                .chain((1..cols).map(|c| format!("v{c}")))
                .collect(),
        ]);
        let out = triplet_table_text(&wide);
        assert!(out.len() < 2 * label.len(), "{} bytes", out.len());
        assert!(out.contains("label_word") && out.contains("v999") && out.contains("h999"));

        // One column: the first data row names it, on every later row.
        let mut rows = vec![vec!["h".to_string()], vec![label.clone()]];
        rows.extend((0..1_000).map(|r| vec![format!("x{r}")]));
        let out = triplet_table_text(&table(rows));
        assert!(out.len() < 2 * label.len(), "{} bytes", out.len());
        assert!(out.contains("label_word") && out.contains("x999"));

        // A requirements matrix — 50 columns, a 300-byte label per row, 200
        // rows: 3 MB of triplets, 45 times its cells, and still triplets.
        let req = "requirement ".repeat(25);
        let mut rows = vec![(0..50).map(|c| format!("T{c}")).collect::<Vec<_>>()];
        rows.extend((0..200).map(|r| {
            std::iter::once(format!("{req}{r}"))
                .chain((1..50).map(|_| "x".to_string()))
                .collect()
        }));
        let out = triplet_table_text(&table(rows));
        assert!(out.len() > 3_000_000, "{} bytes", out.len());
        assert!(out.contains(&format!("{req}199, T49 = x")));

        // Large and ordinary: 20,000 rows of five short cells.
        let mut rows = vec![(0..5).map(|c| format!("Col{c}")).collect::<Vec<_>>()];
        rows.extend((0..20_000).map(|r| {
            std::iter::once(format!("Row{r}"))
                .chain((1..5).map(|c| format!("value {r} {c}")))
                .collect()
        }));
        let out = triplet_table_text(&table(rows));
        assert!(out.len() > MAX_TRIPLET_FLOOR);
        assert!(out.ends_with("Row19999, Col4 = value 19999 4"));
    }

    #[test]
    fn line_chunk_text_cached_deduplicates_repeated_lines() {
        use std::cell::Cell;

        struct CountingTok<'a> {
            max: usize,
            calls: &'a Cell<usize>,
        }
        impl ChunkTokenizer for CountingTok<'_> {
            fn count_tokens(&self, text: &str) -> usize {
                self.calls.set(self.calls.get() + 1);
                text.split_whitespace().count()
            }
            fn max_tokens(&self) -> usize {
                self.max
            }
        }

        let long_line = (0..60)
            .map(|i| format!("tok{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let lines: Vec<&str> = std::iter::repeat_n(long_line.as_str(), 50).collect();

        let calls = Cell::new(0);
        let tok = CountingTok {
            max: 20,
            calls: &calls,
        };
        let mut cache: HashMap<&str, usize> = HashMap::new();
        let first = line_chunk_text_cached(&lines, &tok, 20, &mut cache);
        let after_first = calls.get();
        assert!(after_first > 0);
        let second = line_chunk_text_cached(&lines, &tok, 20, &mut cache);
        assert_eq!(first, second);
        assert_eq!(calls.get(), after_first, "second pass should hit cache");
    }
}
