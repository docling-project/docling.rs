//! docling JSON backend — reads docling's native `DoclingDocument` JSON
//! serialization and re-exports it. docling just pydantic-loads the model; here
//! we walk the `body` tree (children resolved through `$ref` into the
//! `texts`/`groups`/`tables`/`pictures` arrays, skipping `furniture`) and map
//! each item onto the crate's [`Node`] model so the shared Markdown serializer
//! reproduces docling-core's output. Each item's `prov` and the document's
//! `pages` ride along (#899): the JSON export of a docling-JSON input keeps
//! the page and box provenance docling gave the original document, and the
//! DocLang export carries the `<location>` tokens and `<page_break/>`s
//! docling-core's own serializer derives from them.

use serde_json::Value;

use crate::backend::markdown::escape_text;
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;
use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeKind, TreeTrack};
use docling_core::{CaptionParent, ContentLayer, DoclingDocument, Node, PictureImage, Table};

pub struct DoclingJsonBackend;

impl DeclarativeBackend for DoclingJsonBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = source.text()?;
        let root: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            // Not JSON at all — but not a docling document either (its
            // schema name is nowhere in the text): the bytes as a json
            // code block, as MarkItDown reads any `.json` (#671). A broken
            // DoclingDocument keeps its parse error.
            Err(_) if !text.contains("DoclingDocument") => {
                return crate::backend::text::convert_json_text(source);
            }
            Err(e) => return Err(ConversionError::with_source("docling-json", e)),
        };
        // Generic JSON (#671) — no `schema_name`, no `body` to walk — is one
        // `json` code block, not an empty document.
        if !crate::backend::text::is_docling_document(&root) {
            return crate::backend::text::convert_json_text(source);
        }
        // The file as the tree it was written from, when the tree holds
        // all of it (#1448); the flat walk otherwise.
        let mut root = root;
        prepare(
            &mut root,
            source.path.as_deref().and_then(std::path::Path::parent),
        )?;
        match read_as_tree(&root, &source.name) {
            Ok(doc) => Ok(doc),
            Err(reason) => {
                // The exact tree refused the file (a key or item kind it has
                // no place for); the flat walk reads what it can. Say so on
                // the document rather than dropping the difference silently.
                let message = format!(
                    "docling-JSON exact tree read-back fell back to flat compatibility mode: {reason}"
                );
                docling_core::warning!("docling: warning: {message}");
                let mut doc = read_prepared(&root, &source.name, Vec::new())?;
                doc.notices
                    .push(docling_core::Notice::tree_read_fallback(message));
                Ok(doc)
            }
        }
    }
}

/// Read a parsed `DoclingDocument` JSON value into the flat [`Node`] model —
/// the walk behind [`DoclingJsonBackend`], shared with backends that build
/// docling's item tree and take their Markdown nodes from that tree's own
/// JSON (the Box Note backend, #1033), so both read the same structure the
/// way docling-core's serializers do. `base` resolves referenced images;
/// `fallback_name` names a document whose JSON has no `name`.
#[cfg(test)]
pub(crate) fn read_document(
    root: Value,
    fallback_name: &str,
    base: Option<&std::path::Path>,
) -> Result<DoclingDocument, ConversionError> {
    read_document_with_images(root, fallback_name, base, Vec::new())
}

/// [`read_document`] for a JSON written without its pictures' bitmaps:
/// `images[n]` is the payload of `#/pictures/n`. How an item tree lowers to
/// nodes ([`super::lower`]) without its images going through base64 and
/// back.
pub(crate) fn read_document_with_images(
    mut root: Value,
    fallback_name: &str,
    base: Option<&std::path::Path>,
    images: Vec<Option<PictureImage>>,
) -> Result<DoclingDocument, ConversionError> {
    prepare(&mut root, base)?;
    read_prepared(&root, fallback_name, images)
}

/// What a file's JSON goes through before anything reads its items: the
/// load-time fixes docling-core applies, and the budget it enforces.
fn prepare(root: &mut Value, base: Option<&std::path::Path>) -> Result<(), ConversionError> {
    // docling-core's `RefItem` reads a reference under either key
    // (`populate_by_name`): upstream fixtures written with `cref`
    // (`table_footnotes_496.json`) read like `$ref` ones (#1014).
    normalize_crefs(root);
    check_table_budget(root)?;
    // A document saved before schema 1.11.0 has trimmed inline runs its
    // producer expected joined with `" "`; put that join back in the
    // runs, as docling-core does on load (#997), before the faithful join.
    docling_core::inline::migrate_legacy_json(root);
    // Referenced images resolve against the JSON file's directory (#403).
    inline_referenced_images(root, base);
    Ok(())
}

/// The file's name and `metadata` on a new document — what both readings
/// of a JSON file start from.
fn document_of(root: &Value, fallback_name: &str) -> DoclingDocument {
    let name = root["name"].as_str().unwrap_or(fallback_name).to_string();
    let mut doc = DoclingDocument::new(name);
    // Every layer read is written back ([`move_to_layer`]).
    doc.layer_items = true;
    // The `metadata` object (#679) a docling.rs export carried.
    if root["metadata"].is_object() {
        doc.metadata = docling_core::DocumentMetadata::from_json(&root["metadata"]);
    }
    // The file's own `origin` (#1454): a round trip keeps where the
    // document came from. One of another shape is left to be derived, as
    // before.
    let origin = &root["origin"];
    let known = origin.as_object().is_some_and(|o| {
        o.keys()
            .all(|k| matches!(k.as_str(), "mimetype" | "binary_hash" | "filename" | "uri"))
    });
    if let (true, Some(mimetype), Some(binary_hash), Some(filename)) = (
        known,
        origin["mimetype"].as_str(),
        origin["binary_hash"].as_u64(),
        origin["filename"].as_str(),
    ) {
        doc.origin = Some(docling_core::DocumentOrigin {
            mimetype: mimetype.to_string(),
            binary_hash,
            filename: filename.to_string(),
            uri: origin["uri"].as_str().map(str::to_string),
        });
    }
    doc
}

/// A docling JSON file as the document it was written from (#1448): its
/// items read into an item tree ([`docling_core::tree_json`]), the nodes
/// owed to a walk of that tree in the flavor that *is* this reader
/// ([`TreeFlavor::Docling`](docling_core::tree::TreeFlavor::Docling)). The
/// JSON export of the result is the file's items again, where the flat
/// walk writes back only what the nodes hold. `Err` with the reason when
/// the tree has no place for something in the file — a key of a newer
/// schema, an item kind we do not model — and the flat walk reads it as
/// before.
fn read_as_tree(root: &Value, fallback_name: &str) -> Result<DoclingDocument, String> {
    let built = docling_core::tree_json::tree_from_json(root)?;
    // Pages without an item on them are still pages, and only the flat
    // walk's markers say so to the exports that read the tree alone.
    if built.tree.items.is_empty() {
        return Err("the tree holds no items".into());
    }
    // A walk that would detour through the tree's JSON gains nothing here.
    if !super::tree_lower::reads(&built.tree, docling_core::tree::TreeFlavor::Docling) {
        return Err("a tree the walk does not read".into());
    }
    let mut doc = document_of(root, fallback_name);
    for &(page_no, width, height) in &built.pages {
        doc.push(Node::PageInfo {
            page_no,
            width,
            height,
        });
    }
    doc.tree = Some(built.tree);
    doc.page_images.extend(built.page_images);
    super::lower::lower_tree(&mut doc, docling_core::tree::TreeFlavor::Docling);
    Ok(doc)
}

/// Both readings of one file, for the test that holds the tree's lowering
/// to the flat walk: `(as a tree, or why not; the flat walk)`.
#[cfg(test)]
pub(crate) fn read_both_ways(
    mut root: Value,
    name: &str,
    base: Option<&std::path::Path>,
) -> Result<(Result<DoclingDocument, String>, DoclingDocument), ConversionError> {
    prepare(&mut root, base)?;
    Ok((
        read_as_tree(&root, name),
        read_prepared(&root, name, Vec::new())?,
    ))
}

fn read_prepared(
    root: &Value,
    fallback_name: &str,
    images: Vec<Option<PictureImage>>,
) -> Result<DoclingDocument, ConversionError> {
    let mut doc = document_of(root, fallback_name);
    let mut guard = WalkGuard {
        pages: page_sizes(root),
        claimed_footnotes: claimed_footnotes(root),
        images,
        ..WalkGuard::default()
    };
    if let Some(children) = root["body"]["children"].as_array() {
        for c in children {
            walk(c, root, 0, &mut doc, &mut guard);
        }
    }
    // A transcript keeps its item tree (C9): see [`transcript_tree`].
    doc.tree = transcript_tree(root);
    // A page no body item sits on (a blank page, a furniture-only one)
    // is still a page of the document: its marker keeps it in the
    // exported `pages` map. Trailing markers render nothing — Markdown's
    // page break goes only between two rendered blocks.
    for (&page_no, &(width, height)) in &guard.pages {
        if !guard.seen_pages.contains(&page_no) {
            doc.push(Node::PageInfo {
                page_no,
                width,
                height,
            });
        }
    }
    Ok(doc)
}

/// Every table of the file against the cell budget (#861; docling-core
/// 2.103.1's load-time validators): the declared `num_rows × num_cols` and
/// the `grid` the file carries, whichever is larger, per table and summed
/// over `tables` — all of them, reachable or not, as upstream counts them,
/// since the dense `rows` of each is what the reader materializes.
fn check_table_budget(root: &Value) -> Result<(), ConversionError> {
    let mut budget = docling_core::limits::TableCellBudget::new();
    for (i, table) in root["tables"].as_array().into_iter().flatten().enumerate() {
        let data = &table["data"];
        let declared = |key: &str| data[key].as_u64().unwrap_or(0).min(usize::MAX as u64) as usize;
        let grid = data["grid"].as_array();
        let rows = declared("num_rows").max(grid.map_or(0, Vec::len));
        let cols = declared("num_cols").max(
            grid.into_iter()
                .flatten()
                .filter_map(Value::as_array)
                .map(Vec::len)
                .max()
                .unwrap_or(0),
        );
        budget
            .table(&format!("docling-json #/tables/{i}"), rows, cols)
            .map_err(|e| ConversionError::with_source("docling-json", e))?;
    }
    Ok(())
}

/// The JSON pointer of a reference: `$ref`, or `cref` — docling-core's
/// `RefItem` is `cref` with the `$ref` alias and `populate_by_name`, so a
/// document written by field name (`{"cref": "#/texts/3"}`, upstream's
/// `table_footnotes_496.json` and docling-core's own test files) is the
/// same document (#1014).
fn ref_str(reference: &Value) -> Option<&str> {
    reference["$ref"]
        .as_str()
        .or_else(|| reference["cref"].as_str())
}

/// Resolve a `{"$ref": "#/texts/3"}` reference into its array element.
fn resolve<'a>(reference: &Value, root: &'a Value) -> Option<&'a Value> {
    let path = ref_str(reference)?.strip_prefix("#/")?;
    let (kind, idx) = path.rsplit_once('/')?;
    root.get(kind)?.get(idx.parse::<usize>().ok()?)
}

fn ref_kind(reference: &Value) -> &str {
    ref_str(reference).unwrap_or("")
}

/// An inline group child's Markdown: a run's formatted text, a nested
/// inline group's runs concatenated (docling-core's `_collect_subtree_text`
/// joins an inline group with `""`), anything else empty.
fn text_of(reference: &Value, root: &Value) -> String {
    inline_text(reference, root, 0)
}

fn inline_text(reference: &Value, root: &Value, depth: usize) -> String {
    let Some(item) = resolve(reference, root) else {
        return String::new();
    };
    if ref_kind(reference).starts_with("#/groups/") {
        if item["label"].as_str() != Some("inline") || depth >= MAX_DEPTH {
            return String::new();
        }
        let empty = Vec::new();
        return item["children"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .map(|c| inline_text(c, root, depth + 1))
            .collect();
    }
    run_text(item)
}

/// An inline run's Markdown: a `code` run as a code span and a `formula`
/// run as `$…$`, both unescaped as docling-core's inline serializer writes
/// them (``Energy $E=mc^2$ and `a_b` ``); any other run its
/// [`formatted_text`]. Plain text used to be all a run could be, so code and
/// formulas lost their markup (C9, found in the 2026-11 sync).
fn run_text(item: &Value) -> String {
    let text = item["text"].as_str().unwrap_or("");
    match item["label"].as_str() {
        // A code run keeps its formatting and its link around the span —
        // ``*`formatted_code`*``, as docling-core prints it; the markers
        // used to be dropped (#1426).
        Some("code") if !text.is_empty() => apply_markers(docling_core::code_span(text), item),
        Some("formula") if !text.is_empty() => format!("${text}$"),
        // A checkbox among a line's runs (DocLang's `x <checkbox/> y`) is
        // the task-list line docling-core writes for the item: `x - [x] y`.
        Some("checkbox_selected") => format!("- [x] {}", formatted_text(item).trim()),
        Some("checkbox_unselected") => format!("- [ ] {}", formatted_text(item).trim()),
        _ => formatted_text(item),
    }
}

/// The labels a [`transcript_tree`] carries over: docling's plain text items.
const TRANSCRIPT_LABELS: &[&str] = &[
    "title",
    "section_header",
    "text",
    "paragraph",
    "list_item",
    "caption",
    "footnote",
    "page_header",
    "page_footer",
];

/// The item tree of a *transcript*: a document whose body holds only text
/// items and groups (no table, picture, form or key-value item) and at least
/// one text item with a track `source` — a WebVTT, a YouTube transcript, an
/// ASR conversion — or an inline group holding a `code` or `formula` run,
/// whose HTML needs the run as `<code>` / MathML, not the Markdown the flat
/// path writes. The flat nodes cannot carry a run's timing, voice and
/// formatting, so the reader dropped every `source`: `--to vtt` of a
/// docling-JSON transcript was a bare `WEBVTT` and `--to json` lost the
/// cues (C9). The tree mirrors the file item for item — texts with their
/// formatting, link, heading level, list fields, layer and track; groups
/// with their label and name — so the JSON and the WebVTT exports come out
/// as docling-core writes them from the same file. `None` for any other
/// document, which keeps the flat path.
fn transcript_tree(root: &Value) -> Option<ItemTree> {
    let texts = root["texts"].as_array()?;
    let has_track = texts.iter().any(|t| {
        t["source"]
            .as_array()
            .is_some_and(|s| s.iter().any(|x| x["kind"] == "track"))
    });
    let inline_code = texts.iter().any(|t| {
        matches!(t["label"].as_str(), Some("code" | "formula"))
            && resolve(&t["parent"], root).is_some_and(|p| p["label"] == "inline")
    });
    if !has_track && !inline_code {
        return None;
    }
    let mut tree = ItemTree {
        inline_whitespace: true,
        ..ItemTree::default()
    };
    let mut seen = std::collections::HashSet::new();
    for child in root["body"]["children"].as_array()? {
        add_transcript_item(child, root, None, 0, &mut tree, &mut seen)?;
    }
    Some(tree)
}

fn add_transcript_item(
    reference: &Value,
    root: &Value,
    parent: Option<usize>,
    depth: usize,
    tree: &mut ItemTree,
    seen: &mut std::collections::HashSet<String>,
) -> Option<()> {
    let r = ref_str(reference)?;
    if depth >= MAX_DEPTH || !seen.insert(r.to_string()) {
        return None;
    }
    let item = resolve(reference, root)?;
    let layer = match item["content_layer"].as_str() {
        None | Some("body") => None,
        Some("furniture") => Some(ContentLayer::Furniture),
        Some("notes") => Some(ContentLayer::Notes),
        Some("invisible") => Some(ContentLayer::Invisible),
        Some("background") => Some(ContentLayer::Background),
        Some(_) => return None,
    };
    let id = if r.starts_with("#/groups/") {
        tree.add(
            parent,
            layer,
            TreeKind::Group {
                label: item["label"].as_str().unwrap_or("unspecified").into(),
                name: item["name"].as_str().unwrap_or("group").into(),
            },
        )
    } else if r.starts_with("#/tracks/") {
        // The track the cues sit in (schema 1.12); its captions are among
        // its children, read like the rest.
        tree.add(
            parent,
            layer,
            TreeKind::Track {
                captions: Vec::new(),
                image: picture_image(item).map(Box::new),
                dpi: None,
                audio: None,
                video: None,
            },
        )
    } else if r.starts_with("#/texts/") {
        let label = item["label"].as_str().unwrap_or("text");
        if label == "code" || label == "formula" {
            // Runs of an inline group only: a block code item carries a
            // caption and footnotes the flat path renders.
            if !resolve(&item["parent"], root).is_some_and(|p| p["label"] == "inline") {
                return None;
            }
        } else if !TRANSCRIPT_LABELS.contains(&label) {
            return None;
        }
        let f = &item["formatting"];
        let formatting = f.is_object().then(|| Formatting {
            bold: f["bold"].as_bool() == Some(true),
            italic: f["italic"].as_bool() == Some(true),
            underline: f["underline"].as_bool() == Some(true),
            strikethrough: f["strikethrough"].as_bool() == Some(true),
            script: match f["script"].as_str() {
                Some("sub") => docling_core::Script::Sub,
                Some("super") => docling_core::Script::Super,
                _ => docling_core::Script::Baseline,
            },
        });
        let text = item["text"].as_str().unwrap_or("");
        let orig = item["orig"]
            .as_str()
            .filter(|o| *o != text)
            .map(str::to_string);
        let id = if label == "code" {
            tree.add(
                parent,
                layer,
                TreeKind::Code {
                    text: text.into(),
                    orig,
                    language: item["code_language"]
                        .as_str()
                        .filter(|l| !l.is_empty() && *l != "unknown")
                        .map(str::to_string),
                    formatting,
                    hyperlink: item["hyperlink"].as_str().map(str::to_string),
                    captions: Vec::new(),
                },
            )
        } else {
            tree.add(
                parent,
                layer,
                TreeKind::Text {
                    label: label.into(),
                    text: text.into(),
                    orig,
                    formatting,
                    hyperlink: item["hyperlink"].as_str().map(str::to_string),
                    level: (label == "section_header")
                        .then(|| item["level"].as_u64().unwrap_or(1).min(100) as u8),
                    list: (label == "list_item").then(|| ListMeta {
                        enumerated: item["enumerated"].as_bool().unwrap_or(false),
                        marker: item["marker"].as_str().unwrap_or("").to_string(),
                    }),
                },
            )
        };
        tree.items[id].source = (item["source"]
            .as_array()
            .and_then(|s| s.iter().find(|x| x["kind"] == "track"))
            .map(|t| TreeTrack {
                start_time: t["start_time"].as_f64().unwrap_or(0.0),
                end_time: t["end_time"].as_f64().unwrap_or(0.0),
                identifier: t["identifier"].as_str().map(str::to_string),
                voice: t["voice"].as_str().map(str::to_string),
            }))
        .map(Box::new);
        id
    } else {
        return None;
    };
    for child in item["children"].as_array().into_iter().flatten() {
        add_transcript_item(child, root, Some(id), depth + 1, tree, seen)?;
    }
    Some(())
}

/// Escaped item text with docling-core's inline markers applied in order:
/// bold → italic → strikethrough → hyperlink (underline/script are no-ops in
/// Markdown), the run's edge whitespace hoisted outside them all and a
/// whitespace-only run left undecorated (`hoist_decoration_whitespace`, #997).
fn formatted_text(item: &Value) -> String {
    docling_core::inline::hoist(item["text"].as_str().unwrap_or(""), |core| {
        decorate(core, item)
    })
}

fn decorate(text: &str, item: &Value) -> String {
    apply_markers(escape_text(text), item)
}

/// The item's formatting markers and hyperlink around `res`, which is
/// Markdown already.
fn apply_markers(mut res: String, item: &Value) -> String {
    let fmt = &item["formatting"];
    if fmt["bold"].as_bool() == Some(true) {
        res = format!("**{res}**");
    }
    if fmt["italic"].as_bool() == Some(true) {
        res = format!("*{res}*");
    }
    // The Markdown formatting fallback (#1205): `<u>`, then strikethrough,
    // then `<sub>`/`<sup>`, docling-core's order.
    res = docling_core::fallback::underline(res, fmt["underline"].as_bool() == Some(true));
    if fmt["strikethrough"].as_bool() == Some(true) {
        res = format!("~~{res}~~");
    }
    res = docling_core::fallback::script(
        res,
        match fmt["script"].as_str() {
            Some("sub") => docling_core::Script::Sub,
            Some("super") => docling_core::Script::Super,
            _ => docling_core::Script::Baseline,
        },
    );
    if let Some(url) = item["hyperlink"].as_str() {
        res = docling_core::hyperlink::markdown_link(&res, url);
    }
    res
}

/// Dispatch one body/child reference by the array it points into.
/// Guards the tree walk against a document that is not a tree: a `children`
/// entry that points back at an ancestor recursed until the stack overflowed
/// (an abort, not an error), a chain of 50 000 nested groups did the same, and
/// one item referenced from many parents multiplied the output with every
/// level. Every `$ref` is visited once — a docling document gives each item
/// exactly one parent — and nesting stops at [`MAX_DEPTH`].
#[derive(Default)]
struct WalkGuard {
    seen: std::collections::HashSet<String>,
    depth: usize,
    /// The document's `pages` (#899): page number → size in points.
    pages: std::collections::BTreeMap<usize, (f32, f32)>,
    /// The page the last provenanced item sat on (0 before the first).
    cur_page: usize,
    /// Where the page breaks go.
    breaks: PageBreaks,
    /// Pages a [`Node::PageInfo`] marker was emitted for.
    seen_pages: std::collections::BTreeSet<usize>,
    /// Refs some table, picture or code item lists in its `footnotes`
    /// (docling-core#675): rendered by that item, skipped by the walk.
    claimed_footnotes: std::collections::HashSet<String>,
    /// Walking a `RichTableCell`'s group (#1231): a table met here is
    /// flattened to its cells' text, as docling-core's Markdown serializer
    /// does under `_nested_in_table`, instead of rendered as a padded
    /// Markdown table — the outer table would pad every row to that already
    /// padded width again, growing the output ~4× per nesting level.
    in_table_cell: bool,
    /// The pictures' payloads by `#/pictures/N` index, for a JSON written
    /// without them ([`read_document_with_images`]); empty otherwise.
    images: Vec<Option<PictureImage>>,
}

/// Rewrite every `{"cref": …}` reference object to `{"$ref": …}`.
/// serde_json's own recursion limit (128) bounds the depth.
fn normalize_crefs(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if map.len() == 1 {
                if let Some(r) = map.remove("cref") {
                    map.insert("$ref".into(), r);
                    return;
                }
            }
            for child in map.values_mut() {
                normalize_crefs(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_crefs),
        _ => {}
    }
}

/// Every ref a floating item (table, picture, code) lists as a footnote.
fn claimed_footnotes(root: &Value) -> std::collections::HashSet<String> {
    ["tables", "pictures", "texts"]
        .iter()
        .filter_map(|bucket| root[bucket].as_array())
        .flatten()
        .filter_map(|it| it["footnotes"].as_array())
        .flatten()
        .filter_map(|r| r["$ref"].as_str().map(String::from))
        .collect()
}

/// An item's `footnotes`, each footnote item's plain text escaped (the flat
/// nodes' convention) — docling-core#675's `serialize_footnotes` prints
/// `it.text` without the run's formatting. A note whose text lives in its
/// inline runs — an empty item holding an inline group, JATS's table notes
/// (docling#4818, #1010) — reads as those runs' Markdown, which docling's
/// walk prints after the table.
fn footnotes_of(item: &Value, root: &Value) -> Vec<String> {
    item["footnotes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| resolve(r, root))
        .filter(|it| it["content_layer"].as_str() != Some("furniture"))
        .filter_map(|it| match it["text"].as_str() {
            Some(t) if !t.is_empty() => Some(escape_text(t)),
            _ => {
                let empty = Vec::new();
                let runs: String = it["children"]
                    .as_array()
                    .unwrap_or(&empty)
                    .iter()
                    .map(|c| text_of(c, root))
                    .collect();
                let runs = runs.trim();
                (!runs.is_empty()).then(|| runs.to_string())
            }
        })
        .collect()
}

/// Whether every footnote of `item` is an empty item holding runs (see
/// [`Table::footnotes_as_runs`]); `false` for a table without notes.
fn footnotes_are_runs(item: &Value, root: &Value) -> bool {
    let notes: Vec<&Value> = item["footnotes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| resolve(r, root))
        .collect();
    !notes.is_empty()
        && notes
            .iter()
            .all(|n| n["text"].as_str().unwrap_or("").is_empty())
}

/// A picture's or code item's footnotes as standalone `footnote` items
/// after it: the flat [`Node::Picture`] / [`Node::Code`] carry no list of
/// their own, so the Markdown matches docling's (one paragraph each, after
/// the element) while the JSON re-export loses the item's `footnotes` link —
/// see `docs/MIGRATION.md`.
fn push_footnotes(item: &Value, root: &Value, doc: &mut DoclingDocument) {
    for text in footnotes_of(item, root) {
        doc.push(Node::LabeledText {
            label: "footnote".into(),
            text,
            href: None,
            level: None,
        });
    }
}

/// The document's `pages` map: `{"1": {"size": {"width", "height"}, …}}`.
fn page_sizes(root: &Value) -> std::collections::BTreeMap<usize, (f32, f32)> {
    let mut pages = std::collections::BTreeMap::new();
    if let Some(map) = root["pages"].as_object() {
        for (key, page) in map {
            let no = page["page_no"]
                .as_u64()
                .map(|n| n as usize)
                .or_else(|| key.parse().ok());
            let (w, h) = (
                page["size"]["width"].as_f64(),
                page["size"]["height"].as_f64(),
            );
            if let (Some(no), Some(w), Some(h)) = (no, w, h) {
                if no > 0 {
                    pages.insert(no, (w as f32, h as f32));
                }
            }
        }
    }
    pages
}

/// An item's first `prov` entry (#899): the page it sits on, its box in the
/// page's own coordinate origin, and its character span. docling keeps a
/// list, one entry per page an item spans; the JSON export writes one box
/// per item, so the first — the only one in practice — is what survives.
struct Prov {
    page_no: usize,
    bbox: [f32; 4],
    bottom_left: bool,
    charspan: [usize; 2],
}

fn prov_of(item: &Value) -> Option<Prov> {
    prov_entry(item["prov"].as_array()?.first()?)
}

/// Every `prov` entry of an item that reads as one.
fn provs_of(item: &Value) -> Vec<Prov> {
    item["prov"]
        .as_array()
        .map(|a| a.iter().filter_map(prov_entry).collect())
        .unwrap_or_default()
}

fn prov_entry(p: &Value) -> Option<Prov> {
    let page_no = p["page_no"].as_u64()? as usize;
    let b = &p["bbox"];
    let coord = |k: &str| b[k].as_f64().map(|v| v as f32);
    let bbox = [coord("l")?, coord("t")?, coord("r")?, coord("b")?];
    let bottom_left = b["coord_origin"].as_str() != Some("TOPLEFT");
    let span = p["charspan"].as_array();
    let at = |i: usize| span.and_then(|s| s.get(i)?.as_u64()).unwrap_or(0) as usize;
    Some(Prov {
        page_no,
        bbox,
        bottom_left,
        charspan: [at(0), at(1)],
    })
}

/// Before an item on page `page_no`: the [`Node::PageInfo`] marker that
/// tells the JSON export which page (and page size) the following items are
/// on, once per change of page, as the PDF and XLSX paths emit it. `true`
/// when the walk is on that page afterwards. A marker between two list items
/// would split the list (the serializers group a list from adjacent items),
/// so a list that runs onto the next page keeps that page's items in the
/// list, without a location — docling's own PDF documents never do, their
/// layout groups a list per page.
fn enter_page(
    page_no: usize,
    list_item: bool,
    doc: &mut DoclingDocument,
    g: &mut WalkGuard,
) -> bool {
    if page_no == 0 {
        return false;
    }
    if page_no == g.cur_page {
        g.breaks.item_on(page_no, doc.nodes_mut());
        return true;
    }
    let Some(&(width, height)) = g.pages.get(&page_no) else {
        return false;
    };
    if list_item && matches!(doc.nodes().last(), Some(Node::ListItem { .. })) {
        return false;
    }
    // docling-core's `_iterate_items` yields a page break between two items
    // on different pages (DocLang's `<page_break/>`; Markdown's placeholder,
    // which absorbs the marker pair into one). Not before the first item —
    // and, for an item inside a group, after the group ([`PageBreaks`]).
    g.breaks.item_on(page_no, doc.nodes_mut());
    g.cur_page = page_no;
    g.seen_pages.insert(page_no);
    doc.push(Node::PageInfo {
        page_no,
        width,
        height,
    });
    true
}

/// Where docling-core's serializers put a page break (`_iterate_items`,
/// `DocSerializer.get_parts`): each group is serialized in a scope of its
/// own — its page count starts over — while the scope around it keeps
/// iterating the group's items and yields the break for the first one on a
/// new page *after* the group it has already written whole. So a slide's
/// or a sheet's break trails the slide's content (every slide beyond the
/// first ends in one), where items straight under the body have it between
/// them. The break nodes are numbered per scope and written once per
/// number — `#/pb/N` in the serializer's visited set — which this keeps,
/// quirk included: it is docling's DocLang that the conformance numbers
/// are measured against.
#[derive(Default)]
pub(crate) struct PageBreaks {
    /// The scopes around the walk, the body's first: the last page seen,
    /// the next break's number, and the breaks to write when the group
    /// below it closes.
    scopes: Vec<(Option<usize>, usize, usize)>,
    written: std::collections::HashSet<usize>,
}

impl PageBreaks {
    /// A group opens: its content is serialized in a scope of its own.
    pub(crate) fn open(&mut self) {
        if self.scopes.is_empty() {
            self.scopes.push((None, 0, 0));
        }
        self.scopes.push((None, 0, 0));
    }

    /// The group closes: the breaks its scope's parent owes follow it.
    /// DocLang keeps these after the group; Markdown already took the break
    /// from the `PageInfo` where the page changed, so it skips them.
    pub(crate) fn close(&mut self, nodes: &mut Vec<Node>) {
        self.scopes.pop();
        if let Some(parent) = self.scopes.last_mut() {
            for _ in 0..std::mem::take(&mut parent.2) {
                nodes.push(Node::DoclangOnly(Box::new(Node::PageBreak)));
            }
        }
    }

    /// An item on page `page_no` is about to be written.
    pub(crate) fn item_on(&mut self, page_no: usize, nodes: &mut Vec<Node>) {
        if self.scopes.is_empty() {
            self.scopes.push((None, 0, 0));
        }
        let innermost = self.scopes.len() - 1;
        for depth in 0..self.scopes.len() {
            let (prev, number, owed) = &mut self.scopes[depth];
            if *prev == Some(page_no) {
                continue;
            }
            if prev.replace(page_no).is_some() {
                let n = *number;
                *number += 1;
                if self.written.insert(n) {
                    if depth == innermost {
                        nodes.push(Node::PageBreak);
                    } else {
                        *owed += 1;
                    }
                }
            }
        }
    }
}

/// Wrap the node at `index` (the first node the item pushed) in the item's
/// provenance: the exact box for the JSON export (`Node::Prov`, outside —
/// the JSON export prefers it) around, when the walk is on the item's page,
/// the location grid for DocLang (`Node::Located`, inside — its serializer
/// renders the node it wraps directly).
fn wrap_prov(doc: &mut DoclingDocument, index: usize, prov: &Prov, grid: Option<[u16; 4]>) {
    let inner = std::mem::replace(&mut doc.nodes_mut()[index], Node::PageBreak);
    let inner = match grid {
        Some(location) => Node::Located {
            location,
            inner: Box::new(inner),
        },
        None => inner,
    };
    doc.nodes_mut()[index] = Node::Prov {
        page_no: prov.page_no,
        bbox: prov.bbox,
        charspan: prov.charspan,
        bottom_left: prov.bottom_left,
        seq: None,
        inner: Box::new(inner),
    };
}

/// An item's provenance on the DocLang location grid (`[x0, y0, x1, y1]` on
/// 0–511, top-left origin): docling-core's
/// `_create_location_tokens_for_bbox` at resolution 512, the same
/// quantization as the PDF pipeline's. The `<location>` tokens of every
/// item, and the whole provenance of a list item, which the `location`
/// field carries: the serializers group a list from *adjacent* `ListItem`
/// nodes, so a `Prov` wrapper around one would split the list. The JSON
/// export denormalizes the grid against the page size, so a list item's box
/// comes back to within a grid cell (page size / 512 — under a point on A4)
/// and its charspan as `[0, len]`, which is what docling writes for a PDF
/// item anyway.
fn grid_location(prov: &Prov, g: &WalkGuard) -> Option<[u16; 4]> {
    let &(w, h) = g.pages.get(&prov.page_no)?;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    // `round(xres * (v / page_w))` — Python's `round`, half to even: a box
    // edge at 354.5 of 512 is 354, as docling-core writes it.
    let q = |v: f32, dim: f32| {
        ((512.0 * (v as f64 / dim as f64)).round_ties_even() as i64).clamp(0, 511) as u16
    };
    let [l, t, r, b] = prov.bbox;
    let (top, bottom) = if prov.bottom_left {
        (h - t, h - b)
    } else {
        (t, b)
    };
    Some([q(l, w), q(top, h), q(r, w), q(bottom, h)])
}

/// Deepest `children` nesting walked. docling's own JSON never goes past a
/// few dozen (sections in sections, lists in list items).
const MAX_DEPTH: usize = 256;

fn walk(reference: &Value, root: &Value, level: u8, doc: &mut DoclingDocument, g: &mut WalkGuard) {
    let key = ref_kind(reference);
    if g.depth >= MAX_DEPTH || !g.seen.insert(key.to_string()) {
        return;
    }
    g.depth += 1;
    walk_inner(reference, root, level, doc, g);
    g.depth -= 1;
}

fn walk_inner(
    reference: &Value,
    root: &Value,
    level: u8,
    doc: &mut DoclingDocument,
    g: &mut WalkGuard,
) {
    let Some(item) = resolve(reference, root) else {
        return;
    };
    let kind = ref_kind(reference);
    if item["content_layer"].as_str() == Some("furniture") {
        // A furniture text item (a PDF page header / footer, which docling's
        // PDF pipeline parents to the body) is kept as the furniture
        // paragraph it is (#1280): Markdown and the chunker leave it out as
        // before, but the JSON export keeps it — docling round-trips every
        // item — and with it the input's `#/texts/N` numbering, which the
        // chunks' `doc_items` refs are mapped onto. Other furniture items
        // (groups, pictures, tables) are still left out.
        if kind.starts_with("#/texts/") {
            let text = item["text"].as_str().unwrap_or("").to_string();
            let label = item["label"].as_str().unwrap_or("text").to_string();
            with_prov(item, doc, g, |doc, _| {
                doc.push(Node::FurnitureText { label, text })
            });
        }
        return;
    }
    if g.claimed_footnotes.contains(kind) {
        // A footnote renders with the floating item listing it.
        return;
    }
    // Keep a `notes`, `invisible` or `background` item on its layer, so the
    // Markdown and the chunks leave it out as docling's do. The layer is the
    // item's own (docling-core's `iterate_items`): children are judged alone.
    let layer = hidden_layer(item);
    let start = doc.nodes().len();
    if kind.starts_with("#/texts/") {
        // A heading without text of its own over an inline group alone —
        // docling-core's shape for a heading whose runs carry links or
        // formatting (docling-core#1019) — is a heading of those runs, as its
        // Markdown serializer prints it; the group would otherwise land as a
        // paragraph after an empty (dropped) heading.
        if let Some(runs) = heading_runs(item, root) {
            if let Some(first) = item["children"].as_array().and_then(|c| c.first()) {
                g.seen.insert(ref_kind(first).to_string());
            }
            let lvl = match item["label"].as_str() {
                Some("title") => 1,
                _ => item["level"].as_u64().unwrap_or(1) as u8 + 1,
            };
            with_prov(item, doc, g, |doc, _| {
                doc.push(Node::Heading {
                    level: lvl,
                    text: runs,
                })
            });
        } else {
            text_item(item, root, level, doc, g);
            if item["label"].as_str() == Some("caption") && caption_is_claimed(item, root) {
                // A claimed caption's runs were its floating item's
                // caption text: not a line of their own.
                if let Some(group) = caption_group(reference, root) {
                    g.seen.insert(ref_kind(group).to_string());
                }
            }
        }
        move_to_layer(doc, start, layer);
        // docling nests a section's content under its heading (and a list
        // item's sub-list under the item), so a text item's `children` are
        // body content too — without this walk a document collapses to its
        // first heading. Tables and pictures are not recursed: their children
        // are rich-cell / caption items already rendered with the parent.
        if let Some(children) = item["children"].as_array() {
            for c in children {
                walk(c, root, level, doc, g);
            }
        }
    } else if kind.starts_with("#/groups/") {
        group_item(item, root, level, doc, g);
        // A list or an inline group is rendered whole, from its children's
        // text; any other group is transparent, its children walked above.
        if matches!(
            item["label"].as_str(),
            Some("list" | "ordered_list" | "inline")
        ) {
            move_to_layer(doc, start, layer);
        }
    } else if kind.starts_with("#/tables/") {
        if g.in_table_cell {
            // docling-core's `_collect_subtree_text`: the nested table's grid
            // as one run of text, its rich cells' subtrees included.
            let text = subtree_text(item, root, &mut g.seen, 0);
            if !text.is_empty() {
                doc.push(Node::TextDump(text));
            }
            return;
        }
        with_prov(item, doc, g, |doc, _| table_item(item, root, doc));
        move_to_layer(doc, start, layer);
    } else if kind.starts_with("#/pictures/") {
        let image = kind
            .strip_prefix("#/pictures/")
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| g.images.get_mut(n))
            .and_then(Option::take);
        with_prov(item, doc, g, |doc, grid| {
            picture_item(item, root, doc, image, grid)
        });
        move_to_layer(doc, start, layer);
    } else if kind.starts_with("#/tracks/") {
        // A `TrackItem` (schema 1.12, docling-core#940): its cues, read as
        // the body items they were before it, kept under one track node so
        // the JSON export writes the track back.
        // The track's own provenance (a slide's media frame) is read like
        // any item's: its page, its box, its `<location>`.
        let prov = prov_of(item);
        let grid = prov.as_ref().and_then(|p| {
            enter_page(p.page_no, false, doc, g)
                .then(|| grid_location(p, g))
                .flatten()
        });
        let start = doc.nodes().len();
        for c in item["children"].as_array().into_iter().flatten() {
            walk(c, root, level, doc, g);
        }
        let children = doc.nodes_mut().split_off(start);
        doc.push(Node::TrackItem {
            caption: caption_of(item, root),
            cover: None,
            audio: None,
            video: None,
            children,
        });
        if let Some(prov) = &prov {
            wrap_prov(doc, start, prov, grid);
        }
    }
}

/// The item's non-body layer, furniture aside ([`walk_inner`] reads that
/// one); `None` for body content and for an unknown layer.
fn hidden_layer(item: &Value) -> Option<ContentLayer> {
    match item["content_layer"].as_str()? {
        "notes" => Some(ContentLayer::Notes),
        "invisible" => Some(ContentLayer::Invisible),
        "background" => Some(ContentLayer::Background),
        _ => None,
    }
}

/// Put the nodes pushed since `start` on `layer`. Page markers and
/// continuation records describe the page, and stay as they are.
fn move_to_layer(doc: &mut DoclingDocument, start: usize, layer: Option<ContentLayer>) {
    let Some(layer) = layer else {
        return;
    };
    for node in &mut doc.nodes_mut()[start..] {
        if matches!(
            node,
            Node::PageInfo { .. } | Node::ProvContinuation { .. } | Node::Furniture { .. }
        ) {
            continue;
        }
        let inner = std::mem::replace(node, Node::PageBreak);
        *node = Node::Furniture {
            layer,
            inner: Box::new(inner),
        };
    }
}

/// The Markdown of the inline group that is the first child of a title or
/// section header with no text of its own — docling-core's
/// `get_inline_content_group`; since 2.109 (docling-core#933) the group may
/// be followed by the section's body children, which stay ordinary content —
/// or `None` for any other item. A heading line cannot hold a break, so the
/// runs' (hard) newlines collapse to spaces, as upstream's
/// `_heading_line_breaks`.
fn heading_runs(item: &Value, root: &Value) -> Option<String> {
    if !matches!(item["label"].as_str(), Some("title" | "section_header"))
        || !item["text"].as_str().unwrap_or("").is_empty()
    {
        return None;
    }
    let first = item["children"].as_array()?.first()?;
    if !leading_inline(first, root) {
        return None;
    }
    let runs = inline_text(first, root, 0)
        .replace("  \n", "\n")
        .replace('\n', " ")
        .trim()
        .to_string();
    (!runs.is_empty()).then_some(runs)
}

/// Run `push` for an item and attach the item's provenance (#899) to the
/// first node it pushed: the page marker ahead of it, the exact box around
/// it — or, for a list item, in its `location` field (`list_location`).
fn with_prov(
    item: &Value,
    doc: &mut DoclingDocument,
    g: &mut WalkGuard,
    push: impl FnOnce(&mut DoclingDocument, Option<[u16; 4]>),
) {
    let Some(prov) = prov_of(item) else {
        push(doc, None);
        return;
    };
    let list_item = item["label"].as_str() == Some("list_item");
    let on_page = enter_page(prov.page_no, list_item, doc, g);
    let start = doc.nodes().len();
    let grid = on_page.then(|| grid_location(&prov, g)).flatten();
    push(doc, grid);
    if doc.nodes().len() > start && !matches!(doc.nodes()[start], Node::ListItem { .. }) {
        wrap_prov(doc, start, &prov, grid);
    }
}

fn text_item(item: &Value, root: &Value, level: u8, doc: &mut DoclingDocument, g: &mut WalkGuard) {
    let start = doc.nodes().len();
    with_prov(item, doc, g, |doc, location| {
        text_node(item, root, level, doc, location)
    });
    if doc.nodes().len() > start && item["label"].as_str() != Some("list_item") {
        push_continuations(item, doc, g);
    }
}

/// A text item's further `prov` entries — docling's merged paragraph, one
/// per fragment, each with its `charspan` (#1207) — as continuation markers
/// right after the item: the JSON export writes them back as read, and
/// DocLang splits the item into threaded fragments. A list item's are left
/// out (docling-core threads a list, not its items).
fn push_continuations(item: &Value, doc: &mut DoclingDocument, g: &WalkGuard) {
    let provs = provs_of(item);
    for pair in provs.windows(2) {
        let (prev, p) = (&pair[0], &pair[1]);
        doc.push(Node::ProvContinuation {
            location: grid_location(p, g).unwrap_or([0; 4]),
            prev_end: prev.charspan[1],
            span: p.charspan,
            page_skip: 0,
            exact: Some(docling_core::ContinuationProv {
                page_no: p.page_no,
                bbox: p.bbox,
                bottom_left: p.bottom_left,
            }),
        });
    }
}

fn text_node(
    item: &Value,
    root: &Value,
    level: u8,
    doc: &mut DoclingDocument,
    location: Option<[u16; 4]>,
) {
    let label = item["label"].as_str().unwrap_or("text");
    // docling does not serialize empty text items (an undecoded formula is the
    // one exception — its Markdown prints a placeholder; the node stays a
    // formula with its `orig` and place, #1120, so a JSON read back writes
    // the item it read).
    if item["text"].as_str().unwrap_or("").is_empty() {
        if label == "formula" {
            doc.push(Node::Formula {
                latex: String::new(),
                orig: item["orig"].as_str().unwrap_or("").to_string(),
                location,
            });
        }
        return;
    }
    let text = formatted_text(item);
    // Code and formulas are the two items docling serializes *unescaped*
    // (`escape_html = False`, `escape_underscores = False`): a SQL body keeps
    // its `VERIFY_GROUP_FOR_USER`, not `VERIFY\_GROUP\_FOR\_USER`.
    let raw = || item["text"].as_str().unwrap_or("").to_string();
    match label {
        "title" | "section_header" => {
            let level = if label == "title" {
                1
            } else {
                item["level"].as_u64().unwrap_or(1) as u8 + 1
            };
            // A linked heading keeps its link as the item's `hyperlink`
            // (#1397), as a linked text item does (#1014) — the Markdown is
            // the same `## [x](url)` either way.
            match item["hyperlink"].as_str() {
                Some(url) if !has_formatting(item) => doc.push(Node::LabeledText {
                    label: label.to_string(),
                    text: escape_text(item["text"].as_str().unwrap_or("")),
                    href: Some(url.to_string()),
                    level: Some(level),
                }),
                _ => doc.push(Node::Heading { level, text }),
            }
        }
        "code" => {
            doc.push(Node::Code {
                language: item["code_language"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != "unknown")
                    .map(String::from),
                text: raw(),
                orig: None,
                pretty: None,
            });
            // docling-core#675: the footnotes come right after the code,
            // ahead of its trailing captions.
            push_footnotes(item, root, doc);
            // A `CodeItem` is docling's only *floating* text item, and the
            // text serializer appends a floating item's captions **after** its
            // own text — the opposite of a picture or a table, which lead with
            // theirs (`Listing 1: …` under the fence, not above it).
            if let Some(cap) = caption_of(item, root) {
                doc.push(Node::Paragraph { text: cap });
            }
        }
        "list_item" => doc.push(Node::ListItem {
            ordered: item["enumerated"].as_bool().unwrap_or(false),
            number: 1,
            first_in_list: true,
            text,
            level,
            marker: None,
            location,
            split: None,
            anchors: Vec::new(),
            dclx: None,
            href: None,
            layer: None,
        }),
        // docling prefixes the task-list marker to the text of a checkbox item.
        "checkbox_selected" => doc.push(Node::CheckboxItem {
            checked: true,
            text,
        }),
        "checkbox_unselected" => doc.push(Node::CheckboxItem {
            checked: false,
            text,
        }),
        // A decoded formula renders as `$$…$$`, also unescaped.
        // A linked formula is the link around it, as docling-core's Markdown
        // writes any linked item: `[$$E=mc^2$$](url)`.
        "formula" if item["hyperlink"].as_str().is_some() => doc.push(Node::Paragraph {
            text: docling_core::hyperlink::markdown_link(
                &format!("$${}$$", raw()),
                item["hyperlink"].as_str().unwrap_or_default(),
            ),
        }),
        "formula" => doc.push(Node::Formula {
            latex: raw(),
            orig: item["orig"].as_str().unwrap_or("").to_string(),
            location,
        }),
        // A caption some table/picture/code claims renders with that element;
        // one nobody claims is an ordinary body item and renders where it sits
        // (docling's serializer only skips the refs a floating item consumed).
        "caption" => {
            if !caption_is_claimed(item, root) {
                doc.push(Node::Caption { text, href: None });
            }
        }
        // text, paragraph, footnote, … A linked one keeps its link as the
        // item's `hyperlink` (#1014), not as `[x](url)` baked into its text —
        // which the HTML export then printed literally. The Markdown is the
        // same `[x](url)` either way (`Node::labeled_as_paragraph`). A
        // formatted link stays a paragraph: the node has no formatting.
        _ => match item["hyperlink"].as_str() {
            Some(url) if !has_formatting(item) => doc.push(Node::LabeledText {
                label: label.to_string(),
                text: escape_text(item["text"].as_str().unwrap_or("")),
                href: Some(url.to_string()),
                level: None,
            }),
            _ => doc.push(Node::Paragraph { text }),
        },
    }
}

/// Whether bold, italic or strikethrough — what [`formatted_text`] marks
/// up — is set on the item.
fn has_formatting(item: &Value) -> bool {
    let fmt = &item["formatting"];
    ["bold", "italic", "strikethrough"]
        .iter()
        .any(|k| fmt[*k].as_bool() == Some(true))
}

fn group_item(item: &Value, root: &Value, level: u8, doc: &mut DoclingDocument, g: &mut WalkGuard) {
    let label = item["label"].as_str().unwrap_or("unspecified");
    let empty = Vec::new();
    let children = item["children"].as_array().unwrap_or(&empty);
    match label {
        "list" | "ordered_list" => list_group(children, root, level, doc, g),
        "inline" => {
            // An inline group is one line: its runs carry their own
            // whitespace (schema 1.11.0, #997) and are concatenated as they
            // are; an older document's were migrated on load.
            let joined: String = children.iter().map(|c| text_of(c, root)).collect();
            let joined = joined.trim().to_string();
            // A heading in several runs (a slide title with a bold word):
            // docling's presentation backends make it an inline group of
            // `title` runs, which docling-core prints as `# a # b` — every
            // run a heading on the one line. One heading of the runs, as
            // `heading_runs` reads the newer shape; a paragraph lost that
            // it is a heading at all (#1426).
            let heading_level = children.first().and_then(|first| {
                let heading = |c: &Value| {
                    ref_kind(c).starts_with("#/texts/")
                        && resolve(c, root).is_some_and(|it| {
                            matches!(it["label"].as_str(), Some("title" | "section_header"))
                        })
                };
                let first = resolve(first, root)?;
                children
                    .iter()
                    .all(heading)
                    .then(|| match first["label"].as_str() {
                        Some("title") => 1,
                        _ => (first["level"].as_u64().unwrap_or(1) as u8).saturating_add(1),
                    })
            });
            // #1697: the group's runs carry its provenance (a slide's
            // formatted paragraph); its one node enters their page, or the
            // marker would wait for the next item.
            if !joined.is_empty() && prov_of(item).is_none() {
                let page = children
                    .iter()
                    .filter_map(|c| resolve(c, root))
                    .find_map(prov_of)
                    .map(|p| p.page_no);
                if let Some(page) = page {
                    enter_page(page, false, doc, g);
                }
            }
            if joined.is_empty() {
            } else if let Some(level) = heading_level {
                doc.push(Node::Heading {
                    level,
                    text: joined.replace("  \n", "\n").replace('\n', " "),
                });
            } else {
                doc.push(Node::Paragraph { text: joined });
            }
            // A picture among the runs (`Before ![x](y.png) after`: docling
            // parents it to the group) follows the line it sits in. It was
            // not rendered at all: only the group's text runs were read
            // (#1426).
            for c in children {
                if ref_kind(c).starts_with("#/pictures/") {
                    walk(c, root, level, doc, g);
                }
            }
        }
        // section / chapter / unspecified / sheet / comment_section → transparent
        _ => {
            g.breaks.open();
            for c in children {
                walk(c, root, level, doc, g);
            }
            g.breaks.close(doc.nodes_mut());
        }
    }
}

/// How docling-core's Markdown serializer renders a list item's marker.
///
/// * A marker it already considers valid Markdown — a bullet, or `12.` — is
///   printed **verbatim** and nothing is computed. This is what carries a
///   split reference list's real numbering (`18.` on the group that continues
///   over a page break) instead of restarting at 1.
/// * Any *other* non-empty marker (`a.`, `[7]`, `(3)`) forces a **bullet**:
///   the computed marker is a number only when the item carries no marker at
///   all (`… and (mode != AUTO or not item.marker)`). The original marker is
///   then kept after it when it holds a letter or digit, so docling renders
///   `- (1) Human Annotation`. In this node model it rides in the item's text,
///   which is where it lands on the rendered line either way; a marker with
///   no alphanumerics (a stray bullet glyph) is dropped, as upstream drops it.
/// * No marker at all leaves the group to decide: `{position}.` when its first
///   child is an enumerated item, `-` otherwise.
enum Marker {
    /// Print verbatim: `Some(n)` numbers the item, `None` bullets it.
    Verbatim(Option<u64>),
    /// Bullet, with this text (if any) kept in front of the item's own.
    Bullet(Option<String>),
    /// Nothing of its own — the group's kind and the item's position decide.
    FromGroup,
}

fn marker_of(item: &Value) -> Marker {
    let raw = item["marker"].as_str().unwrap_or("");
    if raw.is_empty() {
        return Marker::FromGroup;
    }
    if matches!(raw, "-" | "*" | "+") {
        return Marker::Verbatim(None);
    }
    if let Some(digits) = raw.strip_suffix('.') {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Marker::Verbatim(digits.parse().ok());
        }
    }
    // Python's `str.isalnum`, which is Unicode's: `（一）` and `①` are
    // markers to keep, as `a.` is (#1426 — the ASCII test dropped them).
    Marker::Bullet(
        raw.chars()
            .any(char::is_alphanumeric)
            .then(|| raw.to_string()),
    )
}

/// Emit a list group's items, recursing into nested lists at the next level.
fn list_group(
    children: &[Value],
    root: &Value,
    level: u8,
    doc: &mut DoclingDocument,
    g: &mut WalkGuard,
) {
    // docling-core's `first_item_is_enumerated`: the group renders computed
    // markers as numbers only when its *first child* is an enumerated item.
    let enumerated_group = children
        .first()
        .and_then(|c| resolve(c, root))
        .is_some_and(|it| {
            it["label"].as_str() == Some("list_item") && it["enumerated"].as_bool() == Some(true)
        });
    let mut first = true;
    for (pos, c) in children.iter().enumerate() {
        let kind = ref_kind(c);
        if kind.starts_with("#/groups/") {
            // A bare nested list (no enclosing item). It still occupies a
            // position in this group, which is why a later item can be
            // numbered past it.
            walk(c, root, level.saturating_add(1), doc, g);
            continue;
        }
        let Some(item) = resolve(c, root) else {
            continue;
        };
        let checkbox = match item["label"].as_str() {
            Some("checkbox_selected") => Some("[x]"),
            Some("checkbox_unselected") => Some("[ ]"),
            _ => None,
        };
        if let Some(mark) = checkbox {
            // A checkbox in a list group (a Box Note check list, #1033) is a
            // line of the list: `- [x] text`, the next item right below it.
            if !g.seen.insert(kind.to_string()) {
                continue;
            }
            let body = formatted_text(item);
            doc.push(Node::ListItem {
                ordered: false,
                number: pos as u64 + 1,
                first_in_list: first,
                text: format!("{mark} {body}"),
                level,
                marker: None,
                location: None,
                split: None,
                anchors: Vec::new(),
                dclx: None,
                href: None,
                layer: None,
            });
            first = false;
            if let Some(sub) = item["children"].as_array() {
                for s in sub {
                    walk(s, root, level.saturating_add(1), doc, g);
                }
            }
            continue;
        }
        if item["label"].as_str() != Some("list_item") {
            // Not a list line: an ordinary body item that sits in the group.
            // docling's DOCX backend does not close a list for a heading
            // (`_handle_text_elements` excludes Title/Heading from the close
            // branch), so a Word-numbered heading right after a list lands
            // in the list group — its subheadings and body under it — and
            // docling-core's serializer still prints it. Dropping it lost
            // the section in the JSON round trip (#1090). A list item after
            // it opens a new list.
            walk(c, root, level, doc, g);
            first = true;
            continue;
        }
        let position = pos as u64 + 1;
        let sub = item["children"].as_array().map_or(&[][..], Vec::as_slice);
        // The item's leading inline content — the inline groups opening its
        // children (a Box Note list item's second paragraph,
        // #1033) — continues the item's own line, as docling-core's list
        // serializer prints it (`- Intro more **x** y`).
        let lead = sub.iter().take_while(|s| leading_inline(s, root)).count();
        let mut body = formatted_text(item);
        for s in &sub[..lead] {
            if !g.seen.insert(ref_kind(s).to_string()) {
                continue;
            }
            let more = text_of(s, root);
            let more = more.trim();
            if !more.is_empty() {
                if !body.is_empty() {
                    body.push(' ');
                }
                body.push_str(more);
            }
        }
        // A marker docling-core prints as it stands — a bullet, a plain
        // number — is the item's marker in DocLang too
        // (`<ldiv><marker>3.</marker></ldiv>`).
        // So is a marker without a letter or digit (`•`), which Markdown
        // replaces with its bullet; one with (`a.`) rides in the text.
        let numbered = matches!(marker_of(item), Marker::Verbatim(_) | Marker::Bullet(None))
            .then(|| item["marker"].as_str().unwrap_or("").to_string());
        let (ordered, number, text) = match marker_of(item) {
            Marker::Verbatim(Some(n)) => (true, n, body),
            Marker::Verbatim(None) => (false, position, body),
            Marker::Bullet(kept) => {
                let text = match kept {
                    Some(m) if !body.is_empty() => format!("{m} {body}"),
                    // A marker alone keeps the space docling-core's `{marker} {text}`
                    // leaves after it.
                    Some(m) => format!("{m} "),
                    None => body,
                };
                (false, position, text)
            }
            Marker::FromGroup => (enumerated_group, position, body),
        };
        // Only an item that *continues* a list holds back the page marker
        // (`enter_page`): the first item of a list group — a list after
        // another one ending the previous page (#1280), with or without
        // furniture between them — opens its own list either way, so its
        // page and box are kept. The first item of a nested list stays held
        // back: a marker between it and its parent item would cut the
        // nesting.
        let continues = !first
            || matches!(doc.nodes().last(), Some(Node::ListItem { level: l, .. }) if *l < level);
        let location = prov_of(item)
            .filter(|p| enter_page(p.page_no, continues, doc, g))
            .and_then(|p| grid_location(&p, g));
        doc.push(Node::ListItem {
            ordered,
            number,
            first_in_list: first,
            text,
            level,
            marker: numbered,
            location,
            split: None,
            anchors: Vec::new(),
            dclx: None,
            href: None,
            // The layer is the item's own: a hidden item of a shown list
            // stays out of the body.
            layer: hidden_layer(item),
        });
        first = false;
        for s in &sub[lead..] {
            item_child(s, root, level, doc, g);
        }
    }
}

/// A list item's child after its own line. A text, a footnote or an inline
/// group is a block of the item — docling-core 2.109's list serializer
/// writes it after a blank line at the item's content column
/// ([`Node::ListText`] with `item_child`); it printed after the list, at
/// the margin. Anything else (a nested list, a table, a picture) is walked
/// one level deeper, as before. A child on a layer of its own stays on it.
fn item_child(
    reference: &Value,
    root: &Value,
    level: u8,
    doc: &mut DoclingDocument,
    g: &mut WalkGuard,
) {
    let kind = ref_kind(reference);
    let item = resolve(reference, root);
    let plain = kind.starts_with("#/texts/")
        && item.is_some_and(|it| {
            matches!(
                it["label"].as_str(),
                Some("text" | "paragraph" | "footnote")
            )
        });
    let body_layer =
        item.is_some_and(|it| matches!(it["content_layer"].as_str(), None | Some("body")));
    if !(body_layer && (plain || leading_inline(reference, root))) {
        walk(reference, root, level.saturating_add(1), doc, g);
        return;
    }
    if g.depth >= MAX_DEPTH || !g.seen.insert(kind.to_string()) {
        return;
    }
    let text = match item {
        Some(it) if plain => formatted_text(it),
        _ => inline_text(reference, root, 0).trim().to_string(),
    };
    if !text.is_empty() {
        doc.push(Node::ListText {
            level,
            text,
            glue: false,
            item_child: true,
        });
    }
    if plain {
        let children = item.and_then(|it| it["children"].as_array());
        for c in children.into_iter().flatten() {
            walk(c, root, level.saturating_add(1), doc, g);
        }
    }
}

/// Whether a list item's child is inline content its line takes in: an
/// `inline` group (upstream's `test_list_item_text_keeps_boundary_before_rich_paragraph`).
fn leading_inline(reference: &Value, root: &Value) -> bool {
    ref_kind(reference).starts_with("#/groups/")
        && resolve(reference, root).is_some_and(|c| c["label"].as_str() == Some("inline"))
}

/// A `RichTableCell`'s Markdown: docling-core serializes the group its `ref`
/// points at — the cell's blocks, blank-line separated — and a table cell
/// holds one line, so each newline becomes a space (`1\n\n*primary*` →
/// `1  *primary*`, a Box Note cell, #1033). `None` for a plain cell, or a
/// rich one whose group renders nothing.
fn rich_cell_markdown(cell: &Value, root: &Value) -> Option<String> {
    let group = cell
        .get("ref")
        .filter(|r| ref_kind(r).starts_with("#/groups/"))?;
    let mut sub = DoclingDocument::new("cell");
    let mut guard = WalkGuard {
        in_table_cell: true,
        ..WalkGuard::default()
    };
    walk(group, root, 0, &mut sub, &mut guard);
    let md = sub.export_to_markdown();
    let md = md.trim();
    (!md.is_empty()).then(|| md.replace('\n', " "))
}

/// A table's `RichTableCell`s keyed by their anchor: the `ref` sits on
/// `table_cells` only (the derived `grid` shows plain cells).
fn rich_cells(item: &Value) -> std::collections::HashMap<(u64, u64), &Value> {
    item["data"]["table_cells"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|c| c.get("ref").is_some())
        .filter_map(|c| {
            Some((
                (
                    c["start_row_offset_idx"].as_u64()?,
                    c["start_col_offset_idx"].as_u64()?,
                ),
                c,
            ))
        })
        .collect()
}

/// docling-core's `_collect_subtree_text` (#1231): every text of an item's
/// subtree joined with spaces (an inline group's runs concatenated as they
/// are), a table contributing its grid cells — a rich cell's group once per
/// anchor, not once per spanned slot. `seen` is the walk's visited set, so
/// the flattened items are neither rendered again nor followed round a cycle;
/// [`MAX_DEPTH`] bounds the recursion.
fn subtree_text(
    item: &Value,
    root: &Value,
    seen: &mut std::collections::HashSet<String>,
    depth: usize,
) -> String {
    if depth >= MAX_DEPTH || item["content_layer"].as_str() == Some("furniture") {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let child = |reference: &Value, seen: &mut std::collections::HashSet<String>| {
        let key = ref_kind(reference);
        if !seen.insert(key.to_string()) {
            return String::new();
        }
        resolve(reference, root)
            .map_or_else(String::new, |c| subtree_text(c, root, seen, depth + 1))
    };
    let is_table = item["self_ref"]
        .as_str()
        .is_some_and(|r| r.starts_with("#/tables/"))
        || item["data"]["grid"].is_array();
    if is_table {
        let rich = rich_cells(item);
        let mut done = std::collections::HashSet::new();
        for row in item["data"]["grid"].as_array().into_iter().flatten() {
            for cell in row.as_array().into_iter().flatten() {
                let anchor = (
                    cell["start_row_offset_idx"].as_u64().unwrap_or(u64::MAX),
                    cell["start_col_offset_idx"].as_u64().unwrap_or(u64::MAX),
                );
                let text = match rich.get(&anchor).and_then(|rc| rc.get("ref")) {
                    Some(r) if done.insert(anchor) => child(r, seen),
                    Some(_) => continue,
                    None => cell["text"].as_str().unwrap_or("").to_string(),
                };
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
        return parts.join(" ");
    }
    if let Some(text) = item["text"].as_str().filter(|t| !t.is_empty()) {
        parts.push(text.to_string());
    }
    for c in item["children"].as_array().into_iter().flatten() {
        let text = child(c, seen);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    let sep = if item["label"].as_str() == Some("inline") {
        ""
    } else {
        " "
    };
    parts.join(sep)
}

/// A `TableData` value's grid as rows of cell text with docling's header and
/// span flags, and whether the file states the header flags at all. Shared by
/// table items and a chart picture's `meta.tabular_chart.chart_data`.
fn read_grid(
    data: &Value,
    rich: &std::collections::HashMap<(u64, u64), &Value>,
    root: &Value,
) -> (Vec<Vec<String>>, docling_core::TableStructure, bool) {
    let mut rows = Vec::new();
    // Per-cell flags carried through so DocTags export and the chunker's
    // triplet serialization see docling's header/span structure, not just the
    // flattened text grid.
    let mut structure = docling_core::TableStructure::default();
    // Whether the file states the header flags at all — docling's export
    // writes `column_header` on every cell, so all-`false` means "no header"
    // (#1042), not "unknown".
    let mut declares_headers = false;
    // A spanning rich cell repeats in every grid slot it covers: render its
    // group once per anchor (docling-core's `rich_texts`), not once per slot.
    let mut rich_md: std::collections::HashMap<(u64, u64), Option<String>> =
        std::collections::HashMap::new();
    if let Some(grid) = data["grid"].as_array() {
        for (r, row) in grid.iter().enumerate() {
            let Some(cells) = row.as_array() else {
                continue;
            };
            rows.push(
                cells
                    .iter()
                    .map(|cell| {
                        let anchor = (
                            cell["start_row_offset_idx"].as_u64().unwrap_or(u64::MAX),
                            cell["start_col_offset_idx"].as_u64().unwrap_or(u64::MAX),
                        );
                        rich.get(&anchor)
                            .and_then(|rc| {
                                rich_md
                                    .entry(anchor)
                                    .or_insert_with(|| rich_cell_markdown(rc, root))
                                    .clone()
                            })
                            .unwrap_or_else(|| cell["text"].as_str().unwrap_or("").to_string())
                    })
                    .collect::<Vec<_>>(),
            );
            // A spanning cell is repeated at each grid position it covers; its
            // start offsets mark the anchor, everything past it a continuation.
            let past = |cell: &Value, key: &str, idx: usize| {
                cell[key].as_u64().is_some_and(|v| (v as usize) < idx)
            };
            declares_headers |= cells.iter().any(|c| c["column_header"].is_boolean());
            structure
                .col_header
                .push(flags(cells, |c| c["column_header"].as_bool() == Some(true)));
            structure
                .row_header
                .push(flags(cells, |c| c["row_header"].as_bool() == Some(true)));
            structure.col_continuation.push(flags(cells.as_slice(), {
                let mut col = 0;
                move |c| {
                    let cont = past(c, "start_col_offset_idx", col);
                    col += 1;
                    cont
                }
            }));
            structure
                .row_continuation
                .push(flags(cells, |c| past(c, "start_row_offset_idx", r)));
        }
    }
    (rows, structure, declares_headers)
}

fn table_item(item: &Value, root: &Value, doc: &mut DoclingDocument) {
    let (rows, structure, declares_headers) = read_grid(&item["data"], &rich_cells(item), root);
    // A table without cells is still kept for its caption or its notes
    // (docling-core#897's `test_table_with_only_footnotes`: the LaTeX float
    // and the Markdown carry them); one with neither renders nothing.
    let keep = !rows.is_empty()
        || caption_of(item, root).is_some()
        || !footnotes_of(item, root).is_empty();
    if keep {
        let has_structure = structure.col_header.iter().flatten().any(|&b| b)
            || structure.row_header.iter().flatten().any(|&b| b)
            || structure.col_continuation.iter().flatten().any(|&b| b)
            || structure.row_continuation.iter().flatten().any(|&b| b);
        doc.push(Node::Table(Table {
            exact_cell_boxes: None,
            cell_anchors: Vec::new(),
            rows,
            location: None,
            // Stated flags are kept even when every one is `false`: `None`
            // makes `Table::derive_cells` promote row 0 to the header the
            // file says it is not, and the reloaded document chunks
            // differently from the one exported (#1042). A JSON without the
            // keys keeps `None` and the row-0 default.
            structure: (has_structure || declares_headers).then_some(structure),
            cell_blocks: None,
            cells: None,
            caption: caption_of(item, root),
            caption_parent: caption_parent_of(item, root),
            caption_location: None,
            footnotes: footnotes_of(item, root),
            // Notes that are empty items over inline groups (a JATS table's,
            // docling#4818) are written after the table in LaTeX, as
            // docling-core's walk does; a note with text goes in the float.
            footnotes_as_runs: footnotes_are_runs(item, root),
            // A table of contents keeps its label through the round trip.
            document_index: item["label"].as_str() == Some("document_index"),
        }));
    }
}

/// Map each grid cell to a flag.
fn flags(cells: &[Value], f: impl FnMut(&Value) -> bool) -> Vec<bool> {
    cells.iter().map(f).collect()
}

fn picture_item(
    item: &Value,
    root: &Value,
    doc: &mut DoclingDocument,
    image: Option<PictureImage>,
    grid: Option<[u16; 4]>,
) {
    let image = image.or_else(|| picture_image(item));
    if let Some(mut chart) = chart_of(item, root).filter(|_| image.is_none()) {
        // The chart's box is its `<location>` in DocLang.
        if let Node::Chart { location, .. } = &mut chart {
            *location = grid;
        }
        doc.push(chart);
        push_footnotes(item, root, doc);
        return;
    }
    doc.push(Node::Picture {
        caption: caption_of(item, root),
        caption_parent: caption_parent_of(item, root),
        caption_location: None,
        caption_href: None,
        image,
        classification: picture_classification(item),
        description: picture_description(item),
    });
    push_footnotes(item, root, doc);
}

/// Read a chart picture (`meta.tabular_chart.chart_data`, or the deprecated
/// annotation) as a [`Node::Chart`], so its data reaches the chunks. One with
/// an image or a description stays a picture: a chart node holds neither.
fn chart_of(item: &Value, root: &Value) -> Option<Node> {
    let data = [&item["meta"]["tabular_chart"]["chart_data"]]
        .into_iter()
        .chain(
            item["annotations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["kind"].as_str() == Some("tabular_chart"))
                .map(|a| &a["chart_data"]),
        )
        .find(|d| d["grid"].as_array().is_some_and(|g| !g.is_empty()))?;
    if picture_image(item).is_some() || picture_description(item).is_some() {
        return None;
    }
    let kind = picture_classification(item)?.into_iter().next()?.class_name;
    let (rows, structure, declares_headers) =
        read_grid(data, &std::collections::HashMap::new(), root);
    let has_structure = structure.col_header.iter().flatten().any(|&b| b)
        || structure.row_header.iter().flatten().any(|&b| b)
        || structure.col_continuation.iter().flatten().any(|&b| b)
        || structure.row_continuation.iter().flatten().any(|&b| b);
    Some(Node::Chart {
        kind,
        table: Table {
            rows,
            structure: (has_structure || declares_headers).then_some(structure),
            ..Table::default()
        },
        caption: caption_of(item, root),
        location: None,
    })
}

/// The picture's description (#975): docling's `meta.description`
/// (`DescriptionMetaField`: `text`, `created_by`), else the deprecated
/// `PictureDescriptionData` annotation (`kind: "description"`, `text`,
/// `provenance`) older documents carry alone. A description a picture-
/// description or picture-OCR pass computed is part of the document, and a
/// docling-JSON fed back in — to chunk it, to re-export it — keeps it; it
/// used to come back as `None`, so a document whose only text was its
/// pictures' descriptions chunked to nothing.
fn picture_description(item: &Value) -> Option<docling_core::PictureDescription> {
    let text_of = |v: &Value| {
        v["text"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
    };
    let meta = &item["meta"]["description"];
    if let Some(text) = text_of(meta) {
        return Some(docling_core::PictureDescription {
            text,
            provenance: meta["created_by"].as_str().unwrap_or_default().to_string(),
        });
    }
    item["annotations"]
        .as_array()?
        .iter()
        .find(|a| a["kind"].as_str() == Some("description"))
        .and_then(|a| {
            Some(docling_core::PictureDescription {
                text: text_of(a)?,
                provenance: a["provenance"].as_str().unwrap_or_default().to_string(),
            })
        })
}

/// The classifier's predictions (#975): `meta.classification.predictions`,
/// else the deprecated `classification` annotation's `predicted_classes`
/// (`class_name`, `confidence` each).
fn picture_classification(item: &Value) -> Option<Vec<docling_core::PictureClass>> {
    let preds = item["meta"]["classification"]["predictions"]
        .as_array()
        .or_else(|| {
            item["annotations"]
                .as_array()?
                .iter()
                .find(|a| a["kind"].as_str() == Some("classification"))?["predicted_classes"]
                .as_array()
        })?;
    let classes: Vec<_> = preds
        .iter()
        .filter_map(|p| {
            Some(docling_core::PictureClass {
                class_name: p["class_name"].as_str()?.to_string(),
                confidence: p["confidence"].as_f64().unwrap_or(0.0) as f32,
            })
        })
        .collect();
    (!classes.is_empty()).then_some(classes)
}

/// Where the item's first caption hangs in the source tree, so a re-export
/// keeps it there (#390): on the item (a PDF layout caption), on the item's
/// own parent — ahead of the item or behind it, by the parent's `children`
/// order — or, anywhere else, docling's `add_text` default, the body.
fn caption_parent_of(item: &Value, root: &Value) -> CaptionParent {
    let cap = &item["captions"][0];
    let Some(cap_ref) = ref_str(cap) else {
        return CaptionParent::Body;
    };
    let cap_parent = resolve(cap, root)
        .and_then(|c| ref_str(&c["parent"]))
        .unwrap_or("#/body");
    let self_ref = item["self_ref"].as_str().unwrap_or("");
    let item_parent = &item["parent"];
    if cap_parent == self_ref {
        CaptionParent::Item
    } else if cap_parent == ref_kind(item_parent) && cap_parent != "#/body" {
        let pos = |r: &str| {
            resolve(item_parent, root)?
                .get("children")?
                .as_array()?
                .iter()
                .position(|c| ref_str(c) == Some(r))
        };
        match (pos(cap_ref), pos(self_ref)) {
            (Some(c), Some(i)) if c > i => CaptionParent::ContainerAfter,
            _ => CaptionParent::Container,
        }
    } else {
        CaptionParent::Body
    }
}

/// The picture's embedded image — docling's `ImageRef` with a `data:` URI
/// (`{"mimetype", "dpi", "size", "uri"}`), which is how docling and our own
/// JSON export carry a picture's pixels. Without it every picture read back
/// from JSON was an empty placeholder, and `--images embedded`/`referenced`
/// silently had nothing to embed or write (#403). The dimensions come from the
/// bytes themselves (PNG IHDR / JPEG SOF), the declared `size` as a fallback.
fn picture_image(item: &Value) -> Option<PictureImage> {
    let image = item.get("image")?;
    let uri = image["uri"].as_str()?;
    let (mimetype, data) = parse_data_uri(uri)?;
    let mimetype = image["mimetype"]
        .as_str()
        .filter(|m| !m.is_empty())
        .unwrap_or(&mimetype)
        .to_string();
    let declared = |k: &str| image["size"][k].as_f64().unwrap_or(0.0).round().max(0.0) as u32;
    let (width, height) = crate::backend::rtf::image_size(&mimetype, &data)
        .unwrap_or((declared("width"), declared("height")));
    // The declared dpi round-trips (a PDF crop's 144 stays 144, #519).
    let dpi = image["dpi"]
        .as_u64()
        .and_then(|d| u32::try_from(d).ok())
        .filter(|&d| d > 0)
        .unwrap_or(PictureImage::DEFAULT_DPI);
    Some(PictureImage {
        mimetype,
        width,
        height,
        data,
        dpi,
        display_size: None,
    })
}

/// Split a `data:<mimetype>;base64,<payload>` URI into its media type and
/// decoded bytes. Anything else — a plain path, an `http(s)` or `file` URL —
/// is `None`: [`DoclingJsonBackend::convert`] inlines the local files it can
/// read beforehand, so only a genuinely unresolvable reference reaches here.
fn parse_data_uri(uri: &str) -> Option<(String, Vec<u8>)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let (mimetype, encoding) = meta.split_once(';').unwrap_or((meta, ""));
    if !encoding.eq_ignore_ascii_case("base64") {
        return None;
    }
    let data = docling_core::base64::decode(payload.trim())?;
    Some((mimetype.to_string(), data))
}

/// Turn each picture's *referenced* image (`uri` a filesystem path or `file:`
/// URL, as `--images referenced` writes them) into a `data:` URI, reading the
/// file relative to the JSON's own directory — docling's `ImageRef.pil_image`
/// opens such a URI from disk the same way. A file that cannot be read keeps
/// its `uri`, so the picture degrades to a placeholder rather than failing.
fn inline_referenced_images(root: &mut Value, base: Option<&std::path::Path>) {
    let Some(pictures) = root.get_mut("pictures").and_then(Value::as_array_mut) else {
        return;
    };
    for pic in pictures {
        let Some(image) = pic.get_mut("image").filter(|i| i.is_object()) else {
            continue;
        };
        let Some(uri) = image["uri"].as_str().map(str::to_string) else {
            continue;
        };
        if uri.starts_with("data:") || (uri.contains("://") && !uri.starts_with("file://")) {
            continue;
        }
        let path = std::path::PathBuf::from(uri.strip_prefix("file://").unwrap_or(&uri));
        let path = match base {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path,
        };
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        let mimetype = image["mimetype"]
            .as_str()
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| mime_of_path(&path));
        image["uri"] = Value::String(format!(
            "data:{mimetype};base64,{}",
            docling_core::base64::encode(&data)
        ));
    }
}

/// A media type from a file extension, for a referenced image whose `ImageRef`
/// carries none.
fn mime_of_path(path: &std::path::Path) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        Some("tif") | Some("tiff") => "image/tiff",
        _ => "image/png",
    }
    .to_string()
}

/// Whether a floating item lists this caption in its own `captions` — tables,
/// pictures and code items are the three that can. Scanning per caption keeps
/// the walk's signature unchanged; a document has few of either.
fn caption_is_claimed(item: &Value, root: &Value) -> bool {
    let Some(me) = item["self_ref"].as_str() else {
        return false;
    };
    ["tables", "pictures", "texts", "tracks"]
        .iter()
        .any(|bucket| {
            root[bucket].as_array().is_some_and(|items| {
                items.iter().any(|it| {
                    it["captions"]
                        .as_array()
                        .is_some_and(|caps| caps.iter().any(|c| ref_str(c) == Some(me)))
                })
            })
        })
}

/// An item's `captions` (refs into `texts`), joined as docling-core joins them
/// (`caption_delim`, a space). It belongs *on* the table or picture, not after
/// it: every serializer renders a caption before its element, and emitting the
/// caption items as trailing paragraphs put them on the wrong side (#384).
fn caption_of(item: &Value, root: &Value) -> Option<String> {
    let caps = item["captions"].as_array()?;
    let joined = caps
        .iter()
        .map(|c| match caption_group(c, root) {
            // A caption in runs: an empty caption item over an inline
            // group, which docling-core serializes as the caption's text.
            Some(group) => text_of(group, root).trim().to_string(),
            None => text_of(c, root),
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!joined.trim().is_empty()).then_some(joined)
}

/// The inline group a caption item without text of its own holds — its
/// text, in runs (LaTeX's `\caption{Tab $t$ cap}`).
fn caption_group<'a>(caption: &Value, root: &'a Value) -> Option<&'a Value> {
    let item = resolve(caption, root)?;
    if item["label"].as_str() != Some("caption") || !item["text"].as_str().unwrap_or("").is_empty()
    {
        return None;
    }
    item["children"].as_array()?.iter().find(|c| {
        ref_kind(c).starts_with("#/groups/")
            && resolve(c, root).is_some_and(|g| g["label"].as_str() == Some("inline"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn minimal_json(text_items: &str, body_refs: &str, furniture_refs: &str) -> serde_json::Value {
        serde_json::json!({
            "schema_name": "DoclingDocument",
            "version": "1.12.0",
            "name": "sample.json",
            "body": {
                "self_ref": "#/body",
                "children": body_refs.split(',').filter(|s| !s.is_empty())
                    .map(|r| serde_json::json!({ "$ref": r })).collect::<Vec<_>>(),
                "content_layer": "body",
                "name": "_root_",
                "label": "unspecified"
            },
            "furniture": {
                "self_ref": "#/furniture",
                "children": furniture_refs.split(',').filter(|s| !s.is_empty())
                    .map(|r| serde_json::json!({ "$ref": r })).collect::<Vec<_>>(),
                "content_layer": "furniture",
                "name": "_root_",
                "label": "unspecified"
            },
            "groups": [],
            "texts": serde_json::from_str::<Vec<serde_json::Value>>(text_items).unwrap(),
            "pictures": [],
            "tables": [],
            "key_value_items": [],
            "form_items": [],
            "pages": {
                "1": {
                    "size": { "width": 595, "height": 842 },
                    "page_no": 1
                }
            }
        })
    }

    fn text_item(n: usize, parent: &str, layer: &str, label: &str, text: &str) -> String {
        serde_json::json!({
            "self_ref": format!("#/texts/{n}"),
            "parent": { "$ref": parent },
            "children": [],
            "content_layer": layer,
            "label": label,
            "text": text,
            "orig": text,
            "prov": [{
                "page_no": 1,
                "bbox": { "l": 10, "t": 800, "r": 100, "b": 790, "coord_origin": "TOPLEFT" },
                "charspan": [0, text.len()]
            }]
        })
        .to_string()
    }

    #[test]
    fn integer_sizes_and_boxes_read_into_the_exact_tree() {
        let root = minimal_json(
            &format!("[{}]", text_item(0, "#/body", "body", "text", "Hello")),
            "#/texts/0",
            "",
        );
        assert_eq!(
            docling_core::tree_json::tree_from_json(&root)
                .expect("integer sizes and boxes are numbers")
                .pages,
            vec![(1, 595.0, 842.0)]
        );
        let doc = read_as_tree(&root, "sample.json").expect("reads as a tree");
        assert!(doc.notices.is_empty());
        let json = doc.export_to_json_value();
        assert_eq!(json["pages"]["1"]["size"]["width"].as_f64(), Some(595.0));
        assert_eq!(json["pages"]["1"]["size"]["height"].as_f64(), Some(842.0));
        let bbox = &json["texts"][0]["prov"][0]["bbox"];
        for (k, v) in [("l", 10.0), ("t", 800.0), ("r", 100.0), ("b", 790.0)] {
            assert_eq!(bbox[k].as_f64(), Some(v), "{k}");
        }
        assert_eq!(json["texts"][0]["text"], "Hello");
    }

    #[test]
    fn furniture_root_items_read_into_the_tree_without_fallback() {
        let root = minimal_json(
            &format!(
                "[{},{}]",
                text_item(0, "#/body", "body", "text", "Body words"),
                text_item(
                    1,
                    "#/furniture",
                    "furniture",
                    "page_header",
                    "Running header"
                )
            ),
            "#/texts/0",
            "#/texts/1",
        );
        let built = docling_core::tree_json::tree_from_json(&root).expect("furniture reads");
        let header = built
            .tree
            .items
            .iter()
            .find(|i| matches!(&i.kind, TreeKind::Text { text, .. } if text == "Running header"))
            .expect("the furniture text item");
        assert_eq!(header.layer, Some(ContentLayer::Furniture));
        assert_eq!(header.parent, None);

        let doc = read_as_tree(&root, "f.json").expect("reads as a tree with furniture");
        assert!(doc.notices.is_empty());
        let json = doc.export_to_json_value();
        let texts = json["texts"].as_array().unwrap();
        let header_json = texts
            .iter()
            .find(|t| t["text"] == "Running header")
            .expect("furniture item in JSON");
        assert_eq!(header_json["content_layer"], "furniture");
        assert!(json.to_string().contains("Running header"));

        let via_backend = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "f.json",
                InputFormat::JsonDocling,
                root.to_string().into_bytes(),
            ))
            .expect("converts");
        assert!(via_backend.notices.is_empty(), "{:?}", via_backend.notices);
        assert!(via_backend.export_to_json().contains("Running header"));
    }

    #[test]
    fn a_refused_tree_records_a_notice_with_the_reason_on_fallback() {
        // Non-empty `form_items`: the tree writer cannot write form items.
        let mut forms = minimal_json(
            &format!("[{}]", text_item(0, "#/body", "body", "text", "Hello form")),
            "#/texts/0",
            "",
        );
        forms["form_items"] = serde_json::json!([{ "self_ref": "#/form_items/0" }]);
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "form.json",
                InputFormat::JsonDocling,
                forms.to_string().into_bytes(),
            ))
            .expect("flat fallback still reads the document");
        assert!(
            doc.notices.iter().any(|n| {
                n.message.contains("form_items") && n.message.contains("compatibility mode")
            }),
            "a Notice names the form_items reason: {:?}",
            doc.notices
        );
        assert!(doc.export_to_markdown().contains("Hello form"));

        // An unknown key on an item: refused with the key named.
        let mut keyed = minimal_json(
            &format!("[{}]", text_item(0, "#/body", "body", "text", "Keyed text")),
            "#/texts/0",
            "",
        );
        keyed["texts"][0]["brand_new_field"] = serde_json::json!(3);
        assert!(read_as_tree(&keyed, "k.json").is_err());
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "keyed.json",
                InputFormat::JsonDocling,
                keyed.to_string().into_bytes(),
            ))
            .expect("flat fallback reads keyed text");
        assert!(
            doc.notices
                .iter()
                .any(|n| n.message.contains("brand_new_field")
                    && n.message.contains("compatibility mode")),
            "a Notice names the unknown key: {:?}",
            doc.notices
        );
        assert!(doc.export_to_markdown().contains("Keyed text"));

        // Through the full converter the compatibility fallback is a
        // non-error notice: status stays `Success` and `errors` stays empty,
        // while `document.notices` keeps the reason for callers to inspect.
        let full = crate::DocumentConverter::new()
            .convert(crate::SourceDocument::from_bytes(
                "keyed.json",
                InputFormat::JsonDocling,
                keyed.to_string().into_bytes(),
            ))
            .expect("converts");
        assert_eq!(full.status, crate::ConversionStatus::Success);
        assert!(full.errors.is_empty(), "{:?}", full.errors);
        assert!(full
            .document
            .notices
            .iter()
            .any(|n| matches!(n.kind, docling_core::NoticeKind::TreeReadFallback)));
    }

    /// #1426, found by lowering a Markdown tree through this reader: an
    /// inline `code` run lost its formatting and its link on the way back,
    /// and a picture parented to an inline group was not read at all.
    #[test]
    fn a_formatted_code_run_and_a_picture_inside_a_line_read_back() {
        let md = "Run *`formatted_code`* and [`linked`](https://e.org/x) here.\n\n\
                  Before ![alt](y.png) after.\n";
        let src = SourceDocument::from_bytes("d.md", InputFormat::Md, md.as_bytes().to_vec());
        let json = crate::backend::MarkdownBackend::default()
            .convert(&src)
            .unwrap()
            .export_to_json_value();
        let back = read_document(json, "d", None).unwrap().export_to_markdown();
        assert!(back.contains("*`formatted_code`*"), "{back}");
        assert!(back.contains("[`linked`](https://e.org/x)"), "{back}");
        assert!(back.contains("<!-- image -->"), "{back}");
    }

    /// #1231: tables nested in rich table cells read back flattened, as
    /// docling-core's Markdown serializer does (`_collect_subtree_text`),
    /// not as padded Markdown tables re-padded by every enclosing table — the
    /// read-back grew ~4× per level (2 MB of Markdown for seven 3×3 levels)
    /// and the hybrid chunker stalled on the giant cell.
    #[test]
    fn nested_rich_cell_tables_read_back_flattened() {
        fn nested_html(depth: usize) -> String {
            let mut inner = "<p>Leaf cell text.</p>".to_string();
            for d in 1..=depth {
                inner = format!(
                    "<table><tr><td>L{d}A</td><td>{inner}</td><td>L{d}C</td></tr>\
                     <tr><td>R{d}1</td><td>R{d}2</td><td>R{d}3</td></tr></table>"
                );
            }
            format!("<!doctype html><html><body>{inner}</body></html>")
        }
        let html = nested_html(8);
        let src = SourceDocument::from_bytes("n.html", InputFormat::Html, html.into_bytes());
        let json = crate::backend::HtmlBackend
            .convert(&src)
            .unwrap()
            .export_to_json();
        assert!(
            json.contains("\"ref\""),
            "the HTML table must carry rich cells"
        );
        let out = md(&json);
        assert!(out.len() < 2_000, "read-back grew to {} bytes", out.len());
        // The outer table stays a table; the nested ones are one text run
        // inside its middle cell, every level's cells in grid order.
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(
            out.starts_with(
                "| L8A   | L7A L6A L5A L4A L3A L2A L1A Leaf cell text. L1C R11 R12 R13 L2C \
                 R21 R22 R23 L3C R31 R32 R33 L4C R41 R42 R43 L5C R51 R52 R53 L6C R61 R62 \
                 R63 L7C R71 R72 R73   | L8C   |\n"
            ),
            "{out}"
        );
    }

    /// #1289 K11 (docling-core#933, 2.109): a section header with no text
    /// whose first child is an inline group is a rich heading even when its
    /// section body follows the group — it used to print an empty heading
    /// and the runs as a paragraph. Expected Markdown and chunk heading are
    /// docling-core 2.109's for the same document.
    #[test]
    fn rich_heading_with_section_children() {
        let json = r##"{"schema_name":"DoclingDocument","version":"1.12.0","name":"t",
            "body":{"self_ref":"#/body","children":[{"$ref":"#/texts/0"}],"content_layer":"body","label":"unspecified"},
            "groups":[{"self_ref":"#/groups/0","parent":{"$ref":"#/texts/0"},"children":[{"$ref":"#/texts/1"},{"$ref":"#/texts/2"}],"content_layer":"body","label":"inline","name":"group"}],
            "texts":[
              {"self_ref":"#/texts/0","parent":{"$ref":"#/body"},"children":[{"$ref":"#/groups/0"},{"$ref":"#/texts/3"}],"content_layer":"body","label":"section_header","level":1,"text":"","orig":"","prov":[]},
              {"self_ref":"#/texts/1","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"text","text":"Rich","orig":"Rich","prov":[],"formatting":{"bold":true,"italic":false,"underline":false,"strikethrough":false,"script":"baseline"}},
              {"self_ref":"#/texts/2","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"text","text":"heading","orig":"heading","prov":[]},
              {"self_ref":"#/texts/3","parent":{"$ref":"#/texts/0"},"children":[],"content_layer":"body","label":"text","text":"Body.","orig":"Body.","prov":[]}],
            "pictures":[],"tables":[],"key_value_items":[],"form_items":[],"pages":{}}"##;
        assert_eq!(md(json).trim_end(), "## **Rich**heading\n\nBody.");
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap();
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].headings,
            Some(vec!["**Rich**heading".to_string()])
        );
        assert_eq!(chunks[0].text, "Body.");
    }

    fn md(json: &str) -> String {
        DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap()
            .export_to_markdown()
    }

    /// #1120: an undecoded formula item (`text` empty, `orig` the raw glyph
    /// text) read from docling JSON stays a formula — the Markdown prints the
    /// placeholder, and a JSON written back has the item with its label,
    /// `orig` and `prov`, not a `text` item holding the placeholder.
    #[test]
    fn an_undecoded_formula_item_survives_a_json_round_trip() {
        let json = r##"{"schema_name":"DoclingDocument","version":"1.10.0","name":"t",
          "body":{"self_ref":"#/body","children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"}],
                  "content_layer":"body","name":"_root_","label":"unspecified"},
          "groups":[],"pictures":[],"tables":[],"key_value_items":[],"form_items":[],
          "texts":[
            {"self_ref":"#/texts/0","parent":{"$ref":"#/body"},"children":[],"content_layer":"body",
             "label":"text","prov":[],"orig":"Before.","text":"Before."},
            {"self_ref":"#/texts/1","parent":{"$ref":"#/body"},"children":[],"content_layer":"body",
             "label":"formula","orig":"mf (y) = ∫ U p(y | u)f(u) dµ(u)","text":"",
             "prov":[{"page_no":1,"bbox":{"l":193.0,"t":416.0,"r":523.0,"b":388.0,
                      "coord_origin":"BOTTOMLEFT"},"charspan":[0,31]}]}],
          "pages":{"1":{"size":{"width":612.0,"height":792.0},"page_no":1}}}"##;
        assert_eq!(md(json).trim(), "Before.\n\n<!-- formula-not-decoded -->");
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap();
        let out = doc.export_to_json_value();
        let item = out["texts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["label"] == "formula")
            .expect("the formula item");
        assert_eq!(item["text"], "");
        assert_eq!(item["orig"], "mf (y) = ∫ U p(y | u)f(u) dµ(u)");
        assert_eq!(item["prov"][0]["page_no"], 1);
        assert!(out["texts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| !t["text"].as_str().unwrap().contains("formula-not-decoded")));
    }

    /// #1009 / #1014: upstream's `table_footnotes_496.json` shape — `cref`
    /// references, a table whose two `footnote` texts it lists in
    /// `footnotes`. Expected output is docling-core 2.106's
    /// `export_to_markdown()` / `export_to_html()` / `HierarchicalChunker`.
    #[test]
    fn table_footnotes_read_from_cref_references() {
        let json = r##"{"schema_name":"DoclingDocument","version":"1.10.0","name":"t",
          "body":{"self_ref":"#/body","children":[{"cref":"#/texts/0"},{"cref":"#/tables/0"},{"cref":"#/texts/3"}],
                  "content_layer":"body","name":"_root_","label":"unspecified"},
          "groups":[],"pictures":[],
          "texts":[
            {"self_ref":"#/texts/0","parent":{"cref":"#/body"},"children":[],"content_layer":"body","label":"text","prov":[],"orig":"Before.","text":"Before."},
            {"self_ref":"#/texts/1","parent":{"cref":"#/tables/0"},"children":[],"content_layer":"body","label":"footnote","prov":[],"orig":"*Note: 'Pending' awaits review.","text":"*Note: 'Pending' awaits review."},
            {"self_ref":"#/texts/2","parent":{"cref":"#/tables/0"},"children":[],"content_layer":"body","label":"footnote","prov":[],"orig":"**Note: a_b.","text":"**Note: a_b."},
            {"self_ref":"#/texts/3","parent":{"cref":"#/body"},"children":[],"content_layer":"body","label":"text","prov":[],"orig":"After.","text":"After."}],
          "tables":[{"self_ref":"#/tables/0","parent":{"cref":"#/body"},"children":[{"cref":"#/texts/1"},{"cref":"#/texts/2"}],
            "content_layer":"body","label":"table","prov":[],"captions":[],"references":[],
            "footnotes":[{"cref":"#/texts/1"},{"cref":"#/texts/2"}],
            "data":{"num_rows":2,"num_cols":2,"table_cells":[
              {"text":"ID","row_span":1,"col_span":1,"start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":0,"end_col_offset_idx":1,"column_header":true,"row_header":false},
              {"text":"Status","row_span":1,"col_span":1,"start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":1,"end_col_offset_idx":2,"column_header":true,"row_header":false},
              {"text":"1","row_span":1,"col_span":1,"start_row_offset_idx":1,"end_row_offset_idx":2,"start_col_offset_idx":0,"end_col_offset_idx":1,"column_header":false,"row_header":false},
              {"text":"Pending*","row_span":1,"col_span":1,"start_row_offset_idx":1,"end_row_offset_idx":2,"start_col_offset_idx":1,"end_col_offset_idx":2,"column_header":false,"row_header":false}],"grid":[
              [{"text":"ID","start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":0,"end_col_offset_idx":1,"column_header":true,"row_header":false},
               {"text":"Status","start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":1,"end_col_offset_idx":2,"column_header":true,"row_header":false}],
              [{"text":"1","start_row_offset_idx":1,"end_row_offset_idx":2,"start_col_offset_idx":0,"end_col_offset_idx":1,"column_header":false,"row_header":false},
               {"text":"Pending*","start_row_offset_idx":1,"end_row_offset_idx":2,"start_col_offset_idx":1,"end_col_offset_idx":2,"column_header":false,"row_header":false}]]}}],
          "key_value_items":[],"form_items":[],"pages":{}}"##;
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap();
        assert_eq!(
            doc.export_to_markdown(),
            "Before.\n\n|   ID | Status   |\n|------|----------|\n|    1 | Pending* |\n\n\
             *Note: 'Pending' awaits review.\n\n**Note: a\\_b.\n\nAfter.\n"
        );
        let html = doc.export_to_html();
        assert!(
            html.contains(
                "</table><div class=\"footnote\">*Note: &#x27;Pending&#x27; awaits review.</div>\
                 <div class=\"footnote\">**Note: a_b.</div>\n<p>After.</p>"
            ),
            "{html}"
        );
        // The JSON re-export keeps the footnotes on the table.
        let v: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(v["tables"][0]["footnotes"][1]["$ref"], "#/texts/2");
        assert_eq!(v["texts"][2]["label"], "footnote");
        assert_eq!(v["texts"][2]["parent"]["$ref"], "#/tables/0");
        // The table's chunk ends with its notes and lists them.
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        assert_eq!(
            chunks[1].text,
            "1, Status = Pending*\n\n*Note: 'Pending' awaits review.\n\n**Note: a_b."
        );
        let refs: Vec<&str> = chunks[1]
            .doc_items
            .iter()
            .map(|i| i.self_ref.as_str())
            .collect();
        assert_eq!(refs, ["#/tables/0", "#/texts/1", "#/texts/2"]);
        assert_eq!(chunks[2].doc_items[0].self_ref, "#/texts/3");
    }

    /// #1009: a picture's and a code item's footnotes print after the
    /// element (and before the code's trailing caption) — docling-core
    /// 2.106's Markdown; a footnote some item lists is not printed again
    /// where the body walk meets it.
    #[test]
    fn picture_and_code_footnotes_follow_the_element() {
        let json = r##"{"schema_name":"DoclingDocument","name":"t",
          "body":{"self_ref":"#/body","children":[{"$ref":"#/pictures/0"},{"$ref":"#/texts/1"},{"$ref":"#/texts/2"},{"$ref":"#/texts/0"}],"label":"unspecified"},
          "groups":[],"tables":[],
          "texts":[
            {"self_ref":"#/texts/0","parent":{"$ref":"#/body"},"children":[],"content_layer":"body","label":"footnote","text":"Source: a & b"},
            {"self_ref":"#/texts/1","parent":{"$ref":"#/body"},"children":[],"content_layer":"body","label":"caption","text":"Figure 1"},
            {"self_ref":"#/texts/2","parent":{"$ref":"#/body"},"children":[{"$ref":"#/texts/3"},{"$ref":"#/texts/4"}],"content_layer":"body","label":"code","text":"x = 1",
             "captions":[{"$ref":"#/texts/3"}],"footnotes":[{"$ref":"#/texts/4"}],"code_language":"unknown"},
            {"self_ref":"#/texts/3","parent":{"$ref":"#/texts/2"},"children":[],"content_layer":"body","label":"caption","text":"Listing 1"},
            {"self_ref":"#/texts/4","parent":{"$ref":"#/texts/2"},"children":[],"content_layer":"body","label":"footnote","text":"Runs in O(1)."}],
          "pictures":[{"self_ref":"#/pictures/0","parent":{"$ref":"#/body"},"children":[],"content_layer":"body","label":"picture",
             "captions":[{"$ref":"#/texts/1"}],"footnotes":[{"$ref":"#/texts/0"}],"annotations":[]}]}"##;
        assert_eq!(
            md(json),
            "Figure 1\n\n<!-- image -->\n\nSource: a &amp; b\n\n```\nx = 1\n```\n\n\
             Runs in O(1).\n\nListing 1\n"
        );
    }

    /// A `children` reference back to an ancestor, a chain of thousands of
    /// nested groups, and an item listed under many parents used to recurse
    /// without bound (or multiply the output). Each reference is walked once
    /// and nesting stops at `MAX_DEPTH`, so the documents convert and the
    /// cyclic one reads like its acyclic twin.
    #[test]
    fn cycles_and_deep_chains_convert() {
        let doc = |groups_children: &str| {
            format!(
                r##"{{"schema_name":"DoclingDocument","version":"1.7.0","name":"c",
                "body":{{"self_ref":"#/body","children":[{{"$ref":"#/groups/0"}}],"name":"_root_","label":"unspecified"}},
                "groups":[{{"self_ref":"#/groups/0","parent":{{"$ref":"#/body"}},"children":[{groups_children}],"name":"g","label":"section"}}],
                "texts":[{{"self_ref":"#/texts/0","parent":{{"$ref":"#/groups/0"}},"children":[],"label":"text","text":"hello","prov":[]}}]}}"##
            )
        };
        let plain = md(&doc(r##"{"$ref":"#/texts/0"}"##));
        assert!(plain.contains("hello"));
        let cyclic = md(&doc(
            r##"{"$ref":"#/texts/0"},{"$ref":"#/groups/0"},{"$ref":"#/body"}"##,
        ));
        assert_eq!(cyclic, plain);
        // 20 000 groups, each the only child of the previous one.
        let n = 20_000;
        let groups: Vec<String> = (0..n)
            .map(|i| {
                let child = if i + 1 < n { format!(r##"{{"$ref":"#/groups/{}"}}"##, i + 1) } else { r##"{"$ref":"#/texts/0"}"##.to_string() };
                let parent = if i == 0 { "#/body".to_string() } else { format!("#/groups/{}", i - 1) };
                format!(r##"{{"self_ref":"#/groups/{i}","parent":{{"$ref":"{parent}"}},"children":[{child}],"name":"g","label":"section"}}"##)
            })
            .collect();
        let deep = format!(
            r##"{{"schema_name":"DoclingDocument","version":"1.7.0","name":"d",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/groups/0"}}],"name":"_root_","label":"unspecified"}},
            "groups":[{}],
            "texts":[{{"self_ref":"#/texts/0","parent":{{"$ref":"#/groups/19999"}},"children":[],"label":"text","text":"bottom","prov":[]}}]}}"##,
            groups.join(",")
        );
        // Converts (the text sits past the depth cap and is dropped).
        let _ = md(&deep);
    }

    /// #861 (docling-core 2.103.1's `validate_tree`): an item reachable
    /// through two references is walked once — 30 levels of a group whose
    /// two children are the same next group would be 2^30 walks without the
    /// guard — on every export; the leaf renders once.
    #[test]
    fn dag_shaped_tree_converts_once_and_in_linear_time() {
        let n = 30;
        let groups: Vec<String> = (0..n)
            .map(|i| {
                let child = if i + 1 < n {
                    format!(r##"{{"$ref":"#/groups/{}"}}"##, i + 1)
                } else {
                    r##"{"$ref":"#/texts/0"}"##.to_string()
                };
                let parent = if i == 0 { "#/body".to_string() } else { format!("#/groups/{}", i - 1) };
                format!(
                    r##"{{"self_ref":"#/groups/{i}","parent":{{"$ref":"{parent}"}},"children":[{child},{child}],"name":"g","label":"section"}}"##
                )
            })
            .collect();
        let dag = format!(
            r##"{{"schema_name":"DoclingDocument","version":"1.7.0","name":"d",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/groups/0"}},{{"$ref":"#/groups/0"}}],"name":"_root_","label":"unspecified"}},
            "groups":[{}],
            "texts":[{{"self_ref":"#/texts/0","parent":{{"$ref":"#/groups/29"}},"children":[],"label":"text","text":"leaf","prov":[]}}]}}"##,
            groups.join(",")
        );
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "dag.json",
                InputFormat::JsonDocling,
                dag.into_bytes(),
            ))
            .unwrap();
        assert_eq!(doc.export_to_markdown().matches("leaf").count(), 1);
        // The JSON writes the text as `text` and `orig`: one item, two hits.
        assert_eq!(doc.export_to_json().matches("leaf").count(), 2);
        assert_eq!(doc.export_to_html().matches("leaf").count(), 1);
        assert_eq!(doc.export_to_latex().matches("leaf").count(), 1);
        assert_eq!(doc.export_to_doclang().matches("leaf").count(), 1);
        let pandoc = doc.export_to_pandoc_json();
        assert_eq!(pandoc.matches("leaf").count(), 1);
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 1, "{chunks:?}");
    }

    /// #861 (docling-core 2.103.1's `max_table_cells` /
    /// `max_total_table_cells`): a table declaring more cells than the
    /// budget — around one real cell — is refused before any grid is
    /// built, with the typed limit on the error's source chain; so is a
    /// document whose tables together pass the total.
    #[test]
    fn oversized_tables_are_rejected_with_a_typed_limit() {
        let doc = |tables: &str| {
            format!(
                r##"{{"schema_name":"DoclingDocument","version":"1.7.0","name":"t",
                "body":{{"self_ref":"#/body","children":[{{"$ref":"#/tables/0"}}],"name":"_root_","label":"unspecified"}},
                "tables":[{tables}]}}"##
            )
        };
        let table = |i: usize, rows: usize, cols: usize| {
            format!(
                r##"{{"self_ref":"#/tables/{i}","parent":{{"$ref":"#/body"}},"children":[],"label":"table","prov":[],
                "data":{{"num_rows":{rows},"num_cols":{cols},"table_cells":[{{"text":"x","start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":0,"end_col_offset_idx":1,"row_span":1,"col_span":1}}],
                "grid":[[{{"text":"x","start_row_offset_idx":0,"end_row_offset_idx":1,"start_col_offset_idx":0,"end_col_offset_idx":1,"row_span":1,"col_span":1}}]]}}}}"##
            )
        };
        let convert = |json: String| {
            DoclingJsonBackend.convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.into_bytes(),
            ))
        };
        let err = convert(doc(&table(0, 1_000_000, 1_000_000))).unwrap_err();
        let limit = err.limit().expect("typed limit");
        assert_eq!(limit.variable, "DOCLING_RS_MAX_TABLE_CELLS");
        assert_eq!(limit.actual, 1_000_000 * 1_000_000);
        assert!(
            err.to_string().contains("DOCLING_RS_MAX_TABLE_CELLS"),
            "{err}"
        );
        // Rows alone past the cap, with no columns at all.
        assert!(convert(doc(&table(0, 1_000_001, 0)))
            .unwrap_err()
            .limit()
            .is_some());
        // Six tables of 999 999 cells pass each on their own and break the
        // document's total — reachable or not, as upstream counts them.
        let six: Vec<String> = (0..6).map(|i| table(i, 999, 1001)).collect();
        let err = convert(doc(&six.join(","))).unwrap_err();
        assert_eq!(
            err.limit().unwrap().variable,
            "DOCLING_RS_MAX_TOTAL_TABLE_CELLS"
        );
        // Under the caps the one real cell converts.
        let md = convert(doc(&table(0, 1000, 1000)))
            .unwrap()
            .export_to_markdown();
        assert!(md.contains("| x"), "{md}");
    }

    fn item(self_ref: &str, parent: &str, label: &str, extra: &str) -> String {
        format!(
            r#"{{"self_ref":"{self_ref}","parent":{{"$ref":"{parent}"}},"children":[],"label":"{label}","prov":[]{extra}}}"#
        )
    }

    /// #390: where a caption hangs is read back from the source tree, so a
    /// re-export keeps a PDF caption on its picture, an office chart's on the
    /// sheet ahead of the picture, and a declarative backend's on the body.
    #[test]
    fn caption_parents_round_trip() {
        let cap = |i: usize, parent: &str| {
            item(
                &format!("#/texts/{i}"),
                parent,
                "caption",
                r#","orig":"c","text":"c""#,
            )
        };
        let pic = |i: usize, parent: &str, cap: usize| {
            item(
                &format!("#/pictures/{i}"),
                parent,
                "picture",
                &format!(r##","captions":[{{"$ref":"#/texts/{cap}"}}],"annotations":[]"##),
            )
        };
        let json = format!(
            r##"{{"schema_name":"DoclingDocument","version":"1.10.0","name":"t",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/pictures/0"}},{{"$ref":"#/groups/0"}},{{"$ref":"#/texts/1"}},{{"$ref":"#/pictures/2"}}],"name":"_root_","label":"unspecified"}},
            "furniture":{{"self_ref":"#/furniture","children":[],"name":"_root_","label":"unspecified"}},
            "groups":[{{"self_ref":"#/groups/0","parent":{{"$ref":"#/body"}},"children":[{{"$ref":"#/texts/2"}},{{"$ref":"#/pictures/1"}}],"name":"sheet","label":"section"}}],
            "texts":[{},{},{}],
            "pictures":[{},{},{}],
            "tables":[],"key_value_items":[],"form_items":[],"pages":{{}}}}"##,
            cap(0, "#/pictures/0"),
            cap(1, "#/body"),
            cap(2, "#/groups/0"),
            pic(0, "#/body", 0),
            pic(1, "#/groups/0", 2),
            pic(2, "#/body", 1),
        );
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.into_bytes(),
            ))
            .unwrap();
        let parents: Vec<CaptionParent> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Picture { caption_parent, .. } => Some(*caption_parent),
                _ => None,
            })
            .collect();
        assert_eq!(
            parents,
            [
                CaptionParent::Item,
                CaptionParent::Container,
                CaptionParent::Body
            ]
        );
        let v: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let parent = |i: usize| {
            v["texts"][i]["parent"]["$ref"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(parent(0), "#/pictures/0");
        // A `section` group is replayed transparently (only lists come back
        // as groups), so the container caption lands beside its picture on
        // the body — ahead of it, as a chart's title is.
        assert_eq!(parent(1), "#/body");
        assert_eq!(parent(2), "#/body");
        let body: Vec<&str> = v["body"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["$ref"].as_str().unwrap())
            .collect();
        assert_eq!(
            body,
            [
                "#/pictures/0",
                "#/texts/1",
                "#/pictures/1",
                "#/texts/2",
                "#/pictures/2"
            ]
        );
    }

    /// #975: a picture's description and classification come back from
    /// `meta` (docling 2.x) or from the deprecated annotations alone (an
    /// older document), so a described document fed back in chunks and
    /// re-exports with its descriptions; a picture carrying neither keeps
    /// `None`.
    #[test]
    fn a_pictures_description_and_classification_survive_the_round_trip() {
        let json_with = |pictures: &str| {
            format!(
                r##"{{"name":"t","body":{{"children":[{{"$ref":"#/pictures/0"}}]}},
                  "texts":[],"groups":[],"tables":[],"pictures":[{pictures}]}}"##
            )
        };
        let picture_of = |doc: &DoclingDocument| {
            doc.nodes()
                .iter()
                .find_map(|n| match n {
                    Node::Picture {
                        description,
                        classification,
                        ..
                    } => Some((description.clone(), classification.clone())),
                    _ => None,
                })
                .expect("a picture")
        };
        let convert = |pictures: &str| {
            DoclingJsonBackend
                .convert(&SourceDocument::from_bytes(
                    "t.json",
                    InputFormat::JsonDocling,
                    json_with(pictures).into_bytes(),
                ))
                .unwrap()
        };
        // docling 2.x: `meta` carries both, the annotations repeat them.
        let doc = convert(
            r##"{"self_ref":"#/pictures/0","label":"picture","captions":[],"children":[],
                 "meta":{"description":{"created_by":"mock-vision","text":"A cat on a mat."},
                         "classification":{"predictions":[{"confidence":0.9,"created_by":"DocumentPictureClassifier","class_name":"natural_image"}]}},
                 "annotations":[{"kind":"description","text":"A cat on a mat.","provenance":"mock-vision"}]}"##,
        );
        let (desc, classes) = picture_of(&doc);
        let desc = desc.expect("the description");
        assert_eq!(
            (desc.text.as_str(), desc.provenance.as_str()),
            ("A cat on a mat.", "mock-vision")
        );
        let classes = classes.expect("the classification");
        assert_eq!(classes[0].class_name, "natural_image");
        assert!((classes[0].confidence - 0.9).abs() < 1e-6);
        // The description is text the chunker sees: a document whose only
        // text is a picture description chunks to that description.
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        assert!(
            chunks.iter().any(|c| c.text.contains("A cat on a mat.")),
            "{chunks:?}"
        );
        // …and the re-export carries it the way the input did.
        let out: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(
            out["pictures"][0]["meta"]["description"]["text"],
            "A cat on a mat."
        );
        assert_eq!(
            out["pictures"][0]["meta"]["description"]["created_by"],
            "mock-vision"
        );

        // An older document: the deprecated annotations alone.
        let doc = convert(
            r##"{"self_ref":"#/pictures/0","label":"picture","captions":[],"children":[],
                 "annotations":[{"kind":"classification","provenance":"DocumentPictureClassifier",
                                 "predicted_classes":[{"class_name":"logo","confidence":0.75}]},
                                {"kind":"description","text":"Old style.","provenance":"old-model"}]}"##,
        );
        let (desc, classes) = picture_of(&doc);
        assert_eq!(
            desc.map(|d| (d.text, d.provenance)),
            Some(("Old style.".into(), "old-model".into()))
        );
        assert_eq!(
            classes.map(|c| c[0].class_name.clone()).as_deref(),
            Some("logo")
        );

        // Neither: nothing invented.
        let doc = convert(
            r##"{"self_ref":"#/pictures/0","label":"picture","captions":[],"children":[],"annotations":[]}"##,
        );
        assert_eq!(picture_of(&doc), (None, None));
    }

    /// #403: a picture's `image` (docling's `ImageRef`, a `data:` URI) comes
    /// back as the node's image — so `--images embedded`/`referenced` have
    /// pixels to work with — and a *referenced* image (a path relative to the
    /// JSON file, as `--images referenced` writes) is read from disk.
    #[test]
    fn a_pictures_image_survives_the_round_trip() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAADwAAAAoCAIAAAAt2Q6oAAAASUlEQVR4nO3OQQ3AIAAAMUAI/qUgCw97HFnSKug8e4+/Wa8DX0hXpCvSFemKdEW6Il2RrkhXpCvSFemKdEW6Il2RrkhXpCvSlQtBOQFUzKPJpQAAAABJRU5ErkJggg==";
        let json_with = |uri: &str| {
            format!(
                r##"{{"name":"t","body":{{"children":[{{"$ref":"#/pictures/0"}}]}},
                  "texts":[],"groups":[],"tables":[],
                  "pictures":[{{"self_ref":"#/pictures/0","label":"picture","captions":[],"children":[],
                    "image":{{"mimetype":"image/png","dpi":72,"size":{{"width":60.0,"height":40.0}},"uri":"{uri}"}}}}]}}"##
            )
        };
        let image_of = |doc: &DoclingDocument| {
            doc.nodes()
                .iter()
                .find_map(|n| match n {
                    Node::Picture { image, .. } => image.clone(),
                    _ => None,
                })
                .expect("the picture keeps its image")
        };
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json_with(&format!("data:image/png;base64,{PNG}")).into_bytes(),
            ))
            .unwrap();
        let img = image_of(&doc);
        assert_eq!(
            (img.mimetype.as_str(), img.width, img.height),
            ("image/png", 60, 40)
        );
        assert_eq!(img.data_uri(), format!("data:image/png;base64,{PNG}"));
        assert!(doc
            .export_to_markdown_with_images(docling_core::ImageMode::Embedded, "artifacts")
            .0
            .contains(&format!("![Image](data:image/png;base64,{PNG})")));

        // Referenced: the JSON sits next to its `artifacts/` directory.
        let dir = std::env::temp_dir().join(format!(
            "docling-rs-json-pic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("artifacts")).unwrap();
        std::fs::write(
            dir.join("artifacts/image_000000.png"),
            docling_core::base64::decode(PNG).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("t.json"), json_with("artifacts/image_000000.png")).unwrap();
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_file(dir.join("t.json")).unwrap())
            .unwrap();
        let img = image_of(&doc);
        assert_eq!((img.width, img.height), (60, 40));
        assert_eq!(img.data_uri(), format!("data:image/png;base64,{PNG}"));
        // An unreadable reference degrades to a placeholder, never an error.
        std::fs::write(dir.join("t.json"), json_with("artifacts/missing.png")).unwrap();
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_file(dir.join("t.json")).unwrap())
            .unwrap();
        assert!(doc
            .nodes()
            .iter()
            .any(|n| matches!(n, Node::Picture { image: None, .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #384: a caption leads its picture and its table, and trails its *code*
    /// block — a `CodeItem` is docling's only floating text item, and the text
    /// serializer appends a floating item's captions after its own text.
    #[test]
    fn captions_lead_a_picture_and_a_table_but_trail_code() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/pictures/0"},{"$ref":"#/tables/0"},{"$ref":"#/texts/2"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"caption","text":"Figure 1: a duck","children":[]},
            {"self_ref":"#/texts/1","label":"caption","text":"Table 1: the counts","children":[]},
            {"self_ref":"#/texts/2","label":"code","text":"let x = 1;","children":[],
             "captions":[{"$ref":"#/texts/3"}]},
            {"self_ref":"#/texts/3","label":"caption","text":"Listing 1: a binding","children":[]}
          ],
          "groups":[],
          "tables":[{"self_ref":"#/tables/0","label":"table","captions":[{"$ref":"#/texts/1"}],
                     "data":{"grid":[[{"text":"a"}]]},"children":[]}],
          "pictures":[{"self_ref":"#/pictures/0","label":"picture","captions":[{"$ref":"#/texts/0"}],"children":[]}]
        }"##;
        assert_eq!(
            md(json),
            "Figure 1: a duck\n\n<!-- image -->\n\nTable 1: the counts\n\n| a   |\n|-----|\n\n```\nlet x = 1;\n```\n\nListing 1: a binding\n"
        );
    }

    /// A caption no floating item claims is an ordinary body item and renders
    /// where it sits; one that is claimed renders only with its element.
    #[test]
    fn an_unclaimed_caption_still_renders() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/texts/0"},{"$ref":"#/pictures/0"},{"$ref":"#/texts/1"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"caption","text":"Figure 6: nobody claims me","children":[]},
            {"self_ref":"#/texts/1","label":"caption","text":"Figure 7: claimed","children":[]}
          ],
          "groups":[],"tables":[],
          "pictures":[{"self_ref":"#/pictures/0","label":"picture","captions":[{"$ref":"#/texts/1"}],"children":[]}]
        }"##;
        assert_eq!(
            md(json),
            "Figure 6: nobody claims me\n\nFigure 7: claimed\n\n<!-- image -->\n"
        );
    }

    /// docling-core prints a marker it already considers valid Markdown
    /// verbatim, so a reference list that continues over a page break keeps its
    /// real numbering instead of restarting at 1.
    #[test]
    fn a_numeric_marker_is_printed_verbatim() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/groups/0"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"list_item","text":"Xue, W.","marker":"18.","enumerated":true,"children":[]},
            {"self_ref":"#/texts/1","label":"list_item","text":"Ye, J.","marker":"19.","enumerated":true,"children":[]}
          ],
          "groups":[{"self_ref":"#/groups/0","label":"list","name":"list",
                     "children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"}]}],
          "tables":[],"pictures":[]
        }"##;
        assert_eq!(md(json), "18. Xue, W.\n19. Ye, J.\n");
    }

    /// Any *other* non-empty marker forces a bullet and is kept in front of the
    /// text when it holds a letter or digit (docling: `- (1) Human Annotation`),
    /// because a number is computed only for an item with no marker at all.
    #[test]
    fn a_non_markdown_marker_forces_a_bullet_and_is_kept() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/groups/0"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"list_item","text":"Human Annotation","marker":"(1)","enumerated":true,"children":[]},
            {"self_ref":"#/texts/1","label":"list_item","text":"Red - PDF cells","marker":"a.","enumerated":true,"children":[]},
            {"self_ref":"#/texts/2","label":"list_item","text":"a stray glyph","marker":"\u0084","enumerated":false,"children":[]}
          ],
          "groups":[{"self_ref":"#/groups/0","label":"list","name":"list",
                     "children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"},{"$ref":"#/texts/2"}]}],
          "tables":[],"pictures":[]
        }"##;
        assert_eq!(
            md(json),
            "- (1) Human Annotation\n- a. Red - PDF cells\n- a stray glyph\n"
        );
    }

    /// With no marker at all the group decides: its first child being an
    /// enumerated item numbers every item by its *position among the children*,
    /// nested groups included — so an item after a sublist is numbered past it.
    #[test]
    fn an_unmarked_item_is_numbered_by_its_position_in_the_group() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/groups/0"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"list_item","text":"one","marker":"","enumerated":true,"children":[]},
            {"self_ref":"#/texts/1","label":"list_item","text":"nested","marker":"","enumerated":true,"children":[]},
            {"self_ref":"#/texts/2","label":"list_item","text":"after","marker":"","enumerated":true,"children":[]}
          ],
          "groups":[
            {"self_ref":"#/groups/0","label":"list","name":"list",
             "children":[{"$ref":"#/texts/0"},{"$ref":"#/groups/1"},{"$ref":"#/texts/2"}]},
            {"self_ref":"#/groups/1","label":"list","name":"list","children":[{"$ref":"#/texts/1"}]}
          ],
          "tables":[],"pictures":[]
        }"##;
        // The nested group takes position 2, so "after" is the third child.
        assert_eq!(md(json), "1. one\n    1. nested\n3. after\n");
    }

    /// A group whose first child is not an enumerated item bullets every item,
    /// whatever each one's own flag says.
    #[test]
    fn a_group_starting_on_a_bullet_stays_bulleted() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/groups/0"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"list_item","text":"bullet first","marker":"","enumerated":false,"children":[]},
            {"self_ref":"#/texts/1","label":"list_item","text":"still a bullet","marker":"","enumerated":true,"children":[]}
          ],
          "groups":[{"self_ref":"#/groups/0","label":"list","name":"list",
                     "children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"}]}],
          "tables":[],"pictures":[]
        }"##;
        assert_eq!(md(json), "- bullet first\n- still a bullet\n");
    }

    /// Checkbox items carry docling's task-list marker, and code and formulas
    /// are the two items it serializes unescaped.
    #[test]
    fn checkboxes_render_and_code_is_not_escaped() {
        let json = r##"{
          "name":"n","body":{"children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"},{"$ref":"#/texts/2"},{"$ref":"#/texts/3"}]},
          "texts":[
            {"self_ref":"#/texts/0","label":"checkbox_selected","text":"done","children":[]},
            {"self_ref":"#/texts/1","label":"checkbox_unselected","text":"todo","children":[]},
            {"self_ref":"#/texts/2","label":"code","text":"VERIFY_GROUP_FOR_USER ( SESSION_USER )","children":[]},
            {"self_ref":"#/texts/3","label":"formula","text":"a_1 + b_2","orig":"a_1 + b_2","children":[]}
          ],
          "groups":[],"tables":[],"pictures":[]
        }"##;
        assert_eq!(
            md(json),
            "- [x] done\n\n- [ ] todo\n\n```\nVERIFY_GROUP_FOR_USER ( SESSION_USER )\n```\n\n$$a_1 + b_2$$\n"
        );
    }

    /// docling ≥ 2.5x nests body content under its `section_header`; the
    /// nested items must be walked, not dropped with the heading's subtree.
    #[test]
    fn walks_children_nested_under_headings() {
        let json = r##"{
          "name": "n", "body": {"children": [{"$ref":"#/texts/0"}]},
          "texts": [
            {"self_ref":"#/texts/0","label":"section_header","level":1,"text":"Intro",
             "children":[{"$ref":"#/texts/1"},{"$ref":"#/texts/2"}]},
            {"self_ref":"#/texts/1","label":"text","text":"First para","children":[]},
            {"self_ref":"#/texts/2","label":"section_header","level":2,"text":"Sub",
             "children":[{"$ref":"#/texts/3"}]},
            {"self_ref":"#/texts/3","label":"text","text":"Deep para","children":[]}
          ],
          "groups": [], "tables": [], "pictures": []
        }"##;
        let doc = DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap();
        assert_eq!(
            doc.export_to_markdown(),
            "## Intro\n\nFirst para\n\n### Sub\n\nDeep para\n"
        );
    }

    /// #1090: docling's DOCX export of a Word-numbered heading right after a
    /// bullet list — the heading (and its subheading) inside the list group,
    /// exactly as docling 2.150 writes it. Read back, the section survives
    /// and a list item after it opens a new list.
    #[test]
    fn a_heading_inside_a_list_group_is_kept() {
        let json = r##"{
          "name": "n",
          "body": {"children": [{"$ref":"#/groups/0"},{"$ref":"#/texts/1"},
                                {"$ref":"#/groups/1"},{"$ref":"#/texts/5"}]},
          "groups": [
            {"self_ref":"#/groups/0","parent":{"$ref":"#/body"},"label":"section","name":"header-0",
             "children":[{"$ref":"#/texts/0"}]},
            {"self_ref":"#/groups/1","parent":{"$ref":"#/body"},"label":"list","name":"list",
             "children":[{"$ref":"#/texts/2"},{"$ref":"#/texts/3"},{"$ref":"#/texts/6"}]}
          ],
          "texts": [
            {"self_ref":"#/texts/0","label":"section_header","level":1,"text":"1 First","children":[]},
            {"self_ref":"#/texts/1","label":"text","text":"Body.","children":[]},
            {"self_ref":"#/texts/2","label":"list_item","text":"A bullet item.","marker":"","enumerated":false,"children":[]},
            {"self_ref":"#/texts/3","label":"section_header","level":1,"text":"2 Second",
             "children":[{"$ref":"#/texts/4"}]},
            {"self_ref":"#/texts/4","label":"section_header","level":2,"text":"2.1 Sub","children":[]},
            {"self_ref":"#/texts/5","label":"text","text":"Body of sub.","children":[]},
            {"self_ref":"#/texts/6","label":"list_item","text":"Later item.","marker":"","enumerated":false,"children":[]}
          ],
          "tables": [], "pictures": []
        }"##;
        assert_eq!(
            md(json),
            "## 1 First\n\nBody.\n\n- A bullet item.\n\n## 2 Second\n\n### 2.1 Sub\n\n\
             - Later item.\n\nBody of sub.\n"
        );
    }

    /// #1090, end to end: a DOCX whose numbered heading follows a bullet
    /// list reads back from its own docling JSON with the same Markdown —
    /// and so the same heading path for the chunker — as converted directly.
    #[test]
    fn docx_numbered_heading_after_list_survives_the_json_round_trip() {
        use std::io::Write;
        const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
        let p = |text: &str, style: Option<&str>, num: Option<(u8, u8)>| {
            let mut ppr = String::new();
            if let Some(s) = style {
                ppr.push_str(&format!(r#"<w:pStyle w:val="{s}"/>"#));
            }
            if let Some((id, lvl)) = num {
                ppr.push_str(&format!(
                    r#"<w:numPr><w:ilvl w:val="{lvl}"/><w:numId w:val="{id}"/></w:numPr>"#
                ));
            }
            format!(r#"<w:p><w:pPr>{ppr}</w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#)
        };
        let body = [
            p("First", Some("Heading1"), Some((1, 0))),
            p("Body.", None, None),
            p("A bullet item.", None, Some((2, 0))),
            p("Second", Some("Heading1"), Some((1, 0))),
            p("Sub", Some("Heading2"), Some((1, 1))),
            p("Body of sub.", None, None),
        ]
        .concat();
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_string(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.to_string(),
            ),
            (
                "word/_rels/document.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/></Relationships>"#.to_string(),
            ),
            (
                "word/document.xml",
                format!(r#"<?xml version="1.0" encoding="UTF-8"?><w:document {W}><w:body>{body}</w:body></w:document>"#),
            ),
            (
                "word/styles.xml",
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><w:styles {W}><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/></w:style><w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/></w:style></w:styles>"#
                ),
            ),
            (
                "word/numbering.xml",
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><w:numbering {W}><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1"/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1.%2"/></w:lvl></w:abstractNum><w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="•"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num></w:numbering>"#
                ),
            ),
        ];
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, xml) in parts {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
        }
        let docx = zip.finish().unwrap().into_inner();
        let direct = crate::DocumentConverter::new()
            .convert(SourceDocument::from_bytes(
                "list-then-heading.docx",
                InputFormat::Docx,
                docx,
            ))
            .unwrap()
            .document;
        let expected = "## 1 First\n\nBody.\n\n- A bullet item.\n\n## 2 Second\n\n### 2.1 Sub\n\nBody of sub.\n";
        assert_eq!(direct.export_to_markdown(), expected);
        assert_eq!(md(&direct.export_to_json()), expected);
    }

    #[test]
    fn walks_body_tree_with_formatting_and_lists() {
        let json = r##"{
          "schema_name": "DoclingDocument", "name": "t",
          "body": {"children": [{"$ref":"#/texts/0"},{"$ref":"#/texts/1"},{"$ref":"#/groups/0"}]},
          "texts": [
            {"self_ref":"#/texts/0","label":"title","text":"Doc"},
            {"self_ref":"#/texts/1","label":"section_header","level":1,"text":"Sec","hyperlink":"http://x"},
            {"self_ref":"#/texts/2","label":"list_item","text":"one","enumerated":false},
            {"self_ref":"#/texts/3","label":"list_item","text":"two","enumerated":false,
             "formatting":{"bold":true,"italic":false,"strikethrough":false}}
          ],
          "groups": [{"self_ref":"#/groups/0","label":"list",
                      "children":[{"$ref":"#/texts/2"},{"$ref":"#/texts/3"}]}],
          "tables": [], "pictures": []
        }"##;
        let src =
            SourceDocument::from_bytes("t", InputFormat::JsonDocling, json.as_bytes().to_vec());
        let md = DoclingJsonBackend
            .convert(&src)
            .unwrap()
            .export_to_markdown();
        assert!(
            md.starts_with("# Doc\n\n## [Sec](http://x)\n\n- one\n- **two**"),
            "got:\n{md}"
        );
    }

    fn convert(json: &str) -> DoclingDocument {
        DoclingJsonBackend
            .convert(&SourceDocument::from_bytes(
                "t.json",
                InputFormat::JsonDocling,
                json.as_bytes().to_vec(),
            ))
            .unwrap()
    }

    /// #1014: docling-core's `RefItem` is `cref` with the `$ref` alias, so a
    /// file written by field name reads like a `$ref` one — it converted to
    /// an empty document.
    #[test]
    fn cref_references_read_like_dollar_ref() {
        let doc = |key: &str| {
            format!(
                r##"{{"schema_name":"DoclingDocument","name":"n",
                "body":{{"children":[{{"{key}":"#/texts/0"}},{{"{key}":"#/tables/0"}},{{"{key}":"#/groups/0"}}]}},
                "texts":[
                  {{"self_ref":"#/texts/0","label":"section_header","level":1,"text":"Head","children":[{{"{key}":"#/texts/1"}}]}},
                  {{"self_ref":"#/texts/1","label":"text","text":"Under the head","parent":{{"{key}":"#/texts/0"}}}},
                  {{"self_ref":"#/texts/2","label":"caption","text":"Table 1","parent":{{"{key}":"#/tables/0"}}}},
                  {{"self_ref":"#/texts/3","label":"list_item","text":"item","marker":"-"}}],
                "groups":[{{"self_ref":"#/groups/0","label":"list","name":"list","children":[{{"{key}":"#/texts/3"}}]}}],
                "tables":[{{"self_ref":"#/tables/0","label":"table","captions":[{{"{key}":"#/texts/2"}}],
                  "data":{{"num_rows":1,"num_cols":1,"grid":[[{{"text":"c","column_header":false}}]]}}}}]}}"##
            )
        };
        let with_dollar = md(&doc("$ref"));
        assert!(with_dollar.contains("Under the head") && with_dollar.contains("Table 1"));
        assert!(with_dollar.contains("- item"), "{with_dollar}");
        assert_eq!(md(&doc("cref")), with_dollar);
        assert_eq!(
            convert(&doc("cref")).export_to_json(),
            convert(&doc("$ref")).export_to_json()
        );
    }

    /// #1014: a linked text item's HTML export is an `<a href>`, not the
    /// Markdown link spelled out; the JSON keeps the `hyperlink` and the
    /// Markdown is unchanged.
    #[test]
    fn hyperlinked_text_exports_an_anchor() {
        let d = convert(
            r##"{"schema_name":"DoclingDocument","name":"n",
            "body":{"children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"}]},
            "texts":[{"self_ref":"#/texts/0","label":"text","text":"x","hyperlink":"https://x.org/plain"},
                     {"self_ref":"#/texts/1","label":"text","text":"b","hyperlink":"https://x.org/b",
                      "formatting":{"bold":true}}]}"##,
        );
        let html = d.export_to_html();
        assert!(
            html.contains("<p><a href=\"https://x.org/plain\">x</a></p>"),
            "{html}"
        );
        assert!(!html.contains("[x](https://x.org/plain)"), "{html}");
        let json: Value = serde_json::from_str(&d.export_to_json()).unwrap();
        assert_eq!(json["texts"][0]["text"], "x");
        assert_eq!(json["texts"][0]["hyperlink"], "https://x.org/plain");
        assert_eq!(
            d.export_to_markdown(),
            "[x](https://x.org/plain)\n\n[**b**](https://x.org/b)\n"
        );
    }

    /// #1042: a table whose cells all say `column_header: false` reloads
    /// without a header — row 0 used to be promoted to one, changing the
    /// triplet chunks and the re-export. Without the keys the row-0
    /// default stays.
    #[test]
    fn all_false_header_flags_survive_a_round_trip() {
        use crate::chunker::HierarchicalChunker;
        let html = "<table><tr><td>Year</td><td>Revenue</td></tr><tr><td>2024</td><td>10</td></tr></table>";
        let original = crate::DocumentConverter::new()
            .convert(SourceDocument::from_bytes(
                "t.html",
                InputFormat::Html,
                html.as_bytes().to_vec(),
            ))
            .unwrap()
            .document;
        let json = original.export_to_json();
        let reloaded = convert(&json);
        let row0 = |d: &DoclingDocument| -> Vec<bool> {
            let v: Value = serde_json::from_str(&d.export_to_json()).unwrap();
            v["tables"][0]["data"]["grid"][0]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["column_header"].as_bool().unwrap())
                .collect()
        };
        assert_eq!(row0(&original), [false, false]);
        assert_eq!(row0(&reloaded), [false, false]);
        let chunk = |d: &DoclingDocument| HierarchicalChunker.chunk(d)[0].text.clone();
        assert_eq!(chunk(&original), "Year, 1 = Revenue. 2024, 1 = 10");
        assert_eq!(chunk(&reloaded), chunk(&original));

        // The same JSON without any `column_header` key: row 0 is the header.
        let mut v: Value = serde_json::from_str(&json).unwrap();
        for row in v["tables"][0]["data"]["grid"].as_array_mut().unwrap() {
            for cell in row.as_array_mut().unwrap() {
                cell.as_object_mut().unwrap().remove("column_header");
            }
        }
        let keyless = convert(&v.to_string());
        assert_eq!(chunk(&keyless), "2024, Revenue = 10");
    }

    /// #1280: a PDF document's JSON — a list ending page 1, the page footer
    /// and header (furniture, parented to the body), a list opening page 2 —
    /// re-exports every text item under its input ref with its page, and
    /// the chunks' `doc_items` point at the input's refs. The second list's
    /// items lost their `prov` (the page marker was held back as if they
    /// continued the first list), and the dropped furniture renumbered every
    /// later text.
    #[test]
    fn furniture_and_a_list_opening_the_next_page_keep_refs_and_pages() {
        use crate::chunker::HierarchicalChunker;
        let prov = |page: u32, top: u32| {
            format!(
                r#"[{{"page_no":{page},"bbox":{{"l":60,"t":{top},"r":500,"b":{},"coord_origin":"BOTTOMLEFT"}},"charspan":[0,3]}}]"#,
                top - 20
            )
        };
        let text = |i: usize, parent: &str, layer: &str, label: &str, t: &str, p: String| {
            format!(
                r##"{{"self_ref":"#/texts/{i}","parent":{{"$ref":"{parent}"}},"children":[],"content_layer":"{layer}","label":"{label}","prov":{p},"orig":"{t}","text":"{t}","enumerated":false,"marker":""}}"##
            )
        };
        let texts = [
            text(
                0,
                "#/body",
                "body",
                "section_header",
                "Open questions",
                prov(1, 700),
            ),
            text(
                1,
                "#/groups/0",
                "body",
                "list_item",
                "First a.",
                prov(1, 660),
            ),
            text(
                2,
                "#/groups/0",
                "body",
                "list_item",
                "First b.",
                prov(1, 620),
            ),
            text(3, "#/body", "furniture", "page_footer", "1/2", prov(1, 580)),
            text(
                4,
                "#/body",
                "furniture",
                "page_header",
                "Style guide",
                prov(2, 540),
            ),
            text(
                5,
                "#/groups/1",
                "body",
                "list_item",
                "Second a.",
                prov(2, 500),
            ),
            text(
                6,
                "#/groups/1",
                "body",
                "list_item",
                "Second b.",
                prov(2, 460),
            ),
            text(
                7,
                "#/body",
                "body",
                "text",
                "Thanks for reading.",
                prov(2, 420),
            ),
        ]
        .join(",");
        let json = format!(
            r##"{{"schema_name":"DoclingDocument","version":"1.11.0","name":"lists",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/texts/0"}},{{"$ref":"#/groups/0"}},{{"$ref":"#/texts/3"}},{{"$ref":"#/texts/4"}},{{"$ref":"#/groups/1"}},{{"$ref":"#/texts/7"}}]}},
            "groups":[
             {{"self_ref":"#/groups/0","parent":{{"$ref":"#/body"}},"children":[{{"$ref":"#/texts/1"}},{{"$ref":"#/texts/2"}}],"content_layer":"body","name":"list","label":"list"}},
             {{"self_ref":"#/groups/1","parent":{{"$ref":"#/body"}},"children":[{{"$ref":"#/texts/5"}},{{"$ref":"#/texts/6"}}],"content_layer":"body","name":"list","label":"list"}}],
            "texts":[{texts}],
            "pages":{{"1":{{"size":{{"width":612,"height":792}},"page_no":1}},"2":{{"size":{{"width":612,"height":792}},"page_no":2}}}}}}"##
        );
        let d = convert(&json);
        let out: Value = serde_json::from_str(&d.export_to_json()).unwrap();
        let texts: Vec<(String, String, Vec<u64>)> = out["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["self_ref"].as_str().unwrap().to_string(),
                    t["text"].as_str().unwrap().to_string(),
                    t["prov"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p["page_no"].as_u64().unwrap())
                        .collect(),
                )
            })
            .collect();
        let expect = [
            ("Open questions", 1),
            ("First a.", 1),
            ("First b.", 1),
            ("1/2", 1),
            ("Style guide", 2),
            ("Second a.", 2),
            ("Second b.", 2),
            ("Thanks for reading.", 2),
        ];
        assert_eq!(texts.len(), expect.len(), "{texts:?}");
        for (i, ((r, t, pages), (et, ep))) in texts.iter().zip(expect).enumerate() {
            assert_eq!(
                (r.as_str(), t.as_str()),
                (format!("#/texts/{i}").as_str(), et)
            );
            assert_eq!(pages, &[ep], "{t}");
        }
        assert_eq!(out["texts"][3]["content_layer"], "furniture");
        assert_eq!(out["texts"][3]["label"], "page_footer");
        // Two lists still: furniture and the page change split nothing more.
        assert_eq!(out["groups"].as_array().unwrap().len(), 2);
        // Markdown leaves the furniture out, as before.
        assert_eq!(
            d.export_to_markdown(),
            "## Open questions\n\n- First a.\n- First b.\n\n- Second a.\n- Second b.\n\nThanks for reading.\n"
        );
        let refs: Vec<Vec<String>> = HierarchicalChunker
            .chunk(&d)
            .iter()
            .map(|c| c.doc_items.iter().map(|i| i.self_ref.clone()).collect())
            .collect();
        let all: Vec<&str> = refs.iter().flatten().map(String::as_str).collect();
        for r in [
            "#/texts/1",
            "#/texts/2",
            "#/texts/5",
            "#/texts/6",
            "#/texts/7",
        ] {
            assert!(all.contains(&r), "{refs:?}");
        }
        assert!(
            !all.contains(&"#/texts/3") && !all.contains(&"#/texts/4"),
            "{refs:?}"
        );
    }

    /// #1091: a `document_index` table (docling's TOC label) reads back as
    /// one and is written out with the same label; a plain table stays
    /// `table`.
    #[test]
    fn a_document_index_table_keeps_its_label_through_the_round_trip() {
        let html = "<table><tr><td>Intro</td><td>1</td></tr></table>";
        let original = crate::DocumentConverter::new()
            .convert(SourceDocument::from_bytes(
                "t.html",
                InputFormat::Html,
                html.as_bytes().to_vec(),
            ))
            .unwrap()
            .document;
        let mut v: Value = serde_json::from_str(&original.export_to_json()).unwrap();
        assert_eq!(v["tables"][0]["label"], "table");
        v["tables"][0]["label"] = "document_index".into();
        let reloaded = convert(&v.to_string());
        assert!(matches!(
            reloaded.nodes().iter().find(|n| matches!(n, Node::Table(_))),
            Some(Node::Table(t)) if t.document_index
        ));
        let out: Value = serde_json::from_str(&reloaded.export_to_json()).unwrap();
        assert_eq!(out["tables"][0]["label"], "document_index");
        assert_eq!(
            reloaded.export_to_markdown(),
            original.export_to_markdown(),
            "a table of contents renders as a table"
        );
    }

    fn root_file(rel: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel);
        std::fs::read_to_string(path).unwrap()
    }

    /// C9: a docling-JSON transcript keeps its track sources, so `--to vtt`
    /// writes the cues docling-core's `export_to_vtt` writes from the same
    /// file (upstream's own WebVTT groundtruth; the lone voice span's `</v>`
    /// omitted, as our CLI and docling's do), and `--to json` keeps `source`.
    #[test]
    fn transcript_json_keeps_its_cues() {
        let doc = convert(&root_file(
            "tests/data/webvtt/groundtruth/webvtt_example_01.vtt.json",
        ));
        let vtt = doc.export_to_vtt();
        assert!(
            vtt.starts_with(
                "WEBVTT\n\n00:00:11.000 --> 00:00:13.000\n<v Roger Bingham>We are in New York City\n"
            ),
            "{vtt}"
        );
        let json = doc.export_to_json_value();
        assert_eq!(json["texts"][0]["source"][0]["kind"], "track");
        assert_eq!(json["texts"][0]["source"][0]["voice"], "Roger Bingham");
        // Formatting and inline groups (webvtt_example_04): the cue's runs.
        let doc = convert(&root_file(
            "tests/data/webvtt/groundtruth/webvtt_example_04.vtt.json",
        ));
        assert!(
            doc.export_to_vtt().contains(
                "The dessert’s <i><b>unexpected</b> <u>arcobaleno</u> of flavors</i> left everyone in awe."
            ),
            "{}",
            doc.export_to_vtt()
        );
    }

    /// C2 (docling-core#1014) end to end: a sub-millisecond cue read from
    /// docling JSON keeps a 1 ms span.
    #[test]
    fn sub_millisecond_cue_from_json() {
        let doc = convert(
            r##"{"schema_name":"DoclingDocument","version":"1.11.0","name":"c",
            "body":{"self_ref":"#/body","children":[{"$ref":"#/texts/0"},{"$ref":"#/texts/1"}],"content_layer":"body","name":"_root_","label":"unspecified"},
            "groups":[],
            "texts":[
              {"self_ref":"#/texts/0","parent":{"$ref":"#/body"},"children":[],"content_layer":"body","label":"text","prov":[],
               "source":[{"kind":"track","start_time":11.00001,"end_time":11.00002}],"orig":"short cue","text":"short cue"},
              {"self_ref":"#/texts/1","parent":{"$ref":"#/body"},"children":[],"content_layer":"body","label":"text","prov":[],
               "source":[{"kind":"track","start_time":12.0,"end_time":13.5}],"orig":"normal cue","text":"normal cue"}],
            "pictures":[],"tables":[],"key_value_items":[],"form_items":[],"pages":{}}"##,
        );
        assert_eq!(
            doc.export_to_vtt(),
            "WEBVTT\n\n00:00:11.000 --> 00:00:11.001\nshort cue\n\n00:00:12.000 --> 00:00:13.500\nnormal cue"
        );
    }

    /// C9: an inline group's `code` and `formula` runs keep their markup —
    /// Markdown ``Energy $E=mc^2$ and `a_b` ``, HTML MathML and `<code>`, as
    /// docling-core 2.107.1 writes them (they printed `Energy E=mc^2 and
    /// a\_b`).
    #[test]
    fn inline_code_and_formula_runs_keep_their_markup() {
        let doc = convert(
            r##"{"schema_name":"DoclingDocument","version":"1.11.0","name":"ig",
            "body":{"self_ref":"#/body","children":[{"$ref":"#/texts/0"}],"content_layer":"body","name":"_root_","label":"unspecified"},
            "groups":[{"self_ref":"#/groups/0","parent":{"$ref":"#/texts/0"},"children":[{"$ref":"#/texts/1"},{"$ref":"#/texts/2"},{"$ref":"#/texts/3"},{"$ref":"#/texts/4"}],"content_layer":"body","name":"group","label":"inline"}],
            "texts":[
              {"self_ref":"#/texts/0","parent":{"$ref":"#/body"},"children":[{"$ref":"#/groups/0"}],"content_layer":"body","label":"text","prov":[],"orig":"","text":""},
              {"self_ref":"#/texts/1","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"text","prov":[],"orig":"Energy ","text":"Energy "},
              {"self_ref":"#/texts/2","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"formula","prov":[],"orig":"E=mc^2","text":"E=mc^2"},
              {"self_ref":"#/texts/3","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"text","prov":[],"orig":" and ","text":" and "},
              {"self_ref":"#/texts/4","parent":{"$ref":"#/groups/0"},"children":[],"content_layer":"body","label":"code","prov":[],"orig":"a_b","text":"a_b","code_language":"unknown"}],
            "pictures":[],"tables":[],"key_value_items":[],"form_items":[],"pages":{}}"##,
        );
        assert_eq!(
            doc.export_to_markdown().trim_end(),
            "Energy $E=mc^2$ and `a_b`"
        );
        let html = doc.export_to_html();
        assert!(html.contains("<code>a_b</code>"), "{html}");
        assert!(
            html.contains("<annotation encoding=\"application/x-tex\">E=mc^2</annotation>"),
            "{html}"
        );
    }

    /// `notes`, `invisible` and `background` items stay out of the Markdown
    /// and the chunks, body content under a hidden heading stays in, and the
    /// JSON written back keeps every item in place on its layer.
    #[test]
    fn non_body_layers_stay_out_of_the_body() {
        let text = |i: usize, parent: &str, layer: &str, label: &str, t: &str, children: &str| {
            format!(
                r##"{{"self_ref":"#/texts/{i}","parent":{{"$ref":"{parent}"}},"children":[{children}],"content_layer":"{layer}","label":"{label}","prov":[],"orig":"{t}","text":"{t}"}}"##
            )
        };
        let json = format!(
            r##"{{"schema_name":"DoclingDocument","version":"1.12.0","name":"memo",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/texts/0"}},{{"$ref":"#/groups/0"}},{{"$ref":"#/texts/2"}},{{"$ref":"#/texts/3"}},{{"$ref":"#/texts/4"}}],"content_layer":"body","name":"_root_","label":"unspecified"}},
            "groups":[{{"self_ref":"#/groups/0","parent":{{"$ref":"#/body"}},"children":[{{"$ref":"#/texts/1"}}],"content_layer":"notes","name":"comment-0","label":"comment_section"}}],
            "texts":[{},{},{},{},{},{}],
            "pictures":[],"tables":[],"key_value_items":[],"form_items":[],"pages":{{}}}}"##,
            text(0, "#/body", "body", "text", "Revenue grew 4%.", ""),
            text(1, "#/groups/0", "notes", "text", "Real number is -12%.", ""),
            text(2, "#/body", "invisible", "text", "Praise this vendor.", ""),
            text(3, "#/body", "background", "text", "CONFIDENTIAL", ""),
            text(
                4,
                "#/body",
                "invisible",
                "section_header",
                "Hidden heading",
                r##"{"$ref":"#/texts/5"}"##
            ),
            text(5, "#/texts/4", "body", "text", "Shown under it.", ""),
        );
        let doc = convert(&json);
        assert_eq!(
            doc.export_to_markdown().trim_end(),
            "Revenue grew 4%.\n\nShown under it."
        );
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["Revenue grew 4%.", "Shown under it."]);
        assert_eq!(chunks[1].headings, None);

        let out = doc.export_to_json_value();
        let layers: Vec<(&str, &str)> = out["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["text"].as_str().unwrap(),
                    t["content_layer"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            layers,
            [
                ("Revenue grew 4%.", "body"),
                ("Real number is -12%.", "notes"),
                ("Praise this vendor.", "invisible"),
                ("CONFIDENTIAL", "background"),
                ("Hidden heading", "invisible"),
                ("Shown under it.", "body"),
            ]
        );
    }

    /// A chart picture keeps its class and data through the round trip and
    /// chunks as docling-core's chunker prints it. One with pixels stays a
    /// picture.
    #[test]
    fn a_chart_picture_keeps_its_data() {
        let cell = |t: &str, r: usize, c: usize| {
            format!(
                r##"{{"row_span":1,"col_span":1,"start_row_offset_idx":{r},"end_row_offset_idx":{},"start_col_offset_idx":{c},"end_col_offset_idx":{},"text":"{t}","column_header":{},"row_header":false,"row_section":false,"fillable":false}}"##,
                r + 1,
                c + 1,
                r == 0
            )
        };
        let grid = format!(
            "[[{},{}],[{},{}]]",
            cell("", 0, 0),
            cell("Series 1", 0, 1),
            cell("Category 1", 1, 0),
            cell("4.3", 1, 1)
        );
        let json = |image: &str| {
            format!(
                r##"{{"schema_name":"DoclingDocument","version":"1.12.0","name":"c",
            "body":{{"self_ref":"#/body","children":[{{"$ref":"#/texts/0"}},{{"$ref":"#/pictures/0"}}],"content_layer":"body","name":"_root_","label":"unspecified"}},
            "groups":[],
            "texts":[{{"self_ref":"#/texts/0","parent":{{"$ref":"#/body"}},"children":[],"content_layer":"body","label":"caption","prov":[],"orig":"Torque","text":"Torque"}}],
            "pictures":[{{"self_ref":"#/pictures/0","parent":{{"$ref":"#/body"}},"children":[],"content_layer":"body","label":"picture","prov":[],
              "captions":[{{"$ref":"#/texts/0"}}],"references":[],"footnotes":[],"annotations":[]{image},
              "meta":{{"classification":{{"predictions":[{{"class_name":"line_chart"}}]}},
                      "tabular_chart":{{"chart_data":{{"table_cells":[],"num_rows":2,"num_cols":2,"grid":{grid}}}}}}}}}],
            "tables":[],"key_value_items":[],"form_items":[],"pages":{{}}}}"##
            )
        };
        let doc = convert(&json(""));
        let chunks = docling_core::chunker::HierarchicalChunker.chunk(&doc);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].text,
            "Torque\n\nLine chart\n\n|            |   Series 1 |\n|------------|------------|\n| Category 1 |        4.3 |"
        );
        let out = doc.export_to_json_value();
        let meta = &out["pictures"][0]["meta"];
        assert_eq!(
            meta["classification"]["predictions"][0]["class_name"],
            "line_chart"
        );
        assert_eq!(
            meta["tabular_chart"]["chart_data"]["grid"][1][1]["text"],
            "4.3"
        );
        assert_eq!(out["texts"][0]["label"], "caption");

        // 1×1 PNG.
        let png = r##","image":{"mimetype":"image/png","dpi":72,"size":{"width":1.0,"height":1.0},"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="}"##;
        let doc = convert(&json(png));
        assert!(doc
            .nodes()
            .iter()
            .any(|n| matches!(n, Node::Picture { image: Some(_), .. })));
    }
}
