//! docling JSON read into an item tree — the inverse of the JSON export's
//! tree writer (#1448).
//!
//! [`crate::json`] writes a document's [`ItemTree`] as docling's JSON. This
//! reads that JSON back into the tree it was written from, so that a
//! document which arrives as JSON — a file the docling-JSON backend opens,
//! or the JSON a backend without a tree of its own writes from its flat
//! nodes — has the same model every tree-building backend has, and the
//! exports that read the tree (JSON, HTML, Pandoc, DocLang) read it there.
//!
//! The contract is the round trip: **what this reads, the writer writes
//! back** — `write(read(json)) == json` (up to the canonical placement of
//! furniture-root items among `body` on the furniture layer), held on every JSON fixture by
//! `tree_parity.rs`. The reader is therefore strict: a key or a shape the
//! tree has no place for is an error naming it ([`tree_from_json`] returns
//! `Err`), never something dropped on the way, and the caller keeps the
//! path it had. The item vocabulary is the one the writer has; it grows
//! here when it grows there.

use crate::tree::{
    Formatting, ItemTree, ListMeta, TreeItem, TreeKind, TreeProv, TreeTrack, IMAGE_SOURCE_META,
};
use crate::{ContentLayer, PictureDescription, PictureImage, Script, Table, TableCell};
use serde_json::Value;
use std::collections::HashMap;

/// A tree read from docling JSON, with the pages the JSON declares
/// (`(page_no, width, height)`, in page order) — the tree holds items, not
/// pages.
#[derive(Debug, Clone)]
pub struct JsonTree {
    pub tree: ItemTree,
    pub pages: Vec<(usize, f32, f32)>,
    /// The pages' images, where the file holds them (`pages[n].image`), by
    /// page number.
    pub page_images: Vec<(usize, PictureImage)>,
}

type Res<T> = Result<T, String>;

/// The item tree `root` — a docling JSON document — was written from, or
/// what in it the tree cannot hold.
pub fn tree_from_json(root: &Value) -> Res<JsonTree> {
    let bucket = |name: &str| -> &[Value] {
        root.get(name)
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
    };
    if !bucket("form_items").is_empty() {
        return Err("`form_items` items".into());
    }
    // A field region is one tree item: its field items, and their marker /
    // key / value texts, are written from it and are not items of their own.
    let mut region_texts: HashMap<&str, &str> = HashMap::new();
    let mut region_first: HashMap<&str, &str> = HashMap::new();
    let mut regions_without_text = Vec::new();
    for region in bucket("field_regions") {
        let own = region.get("self_ref").and_then(Value::as_str).unwrap_or("");
        let mut first = None;
        for item in region
            .get("children")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
        {
            let item = item
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/field_items/"))
                .and_then(|n| bucket("field_items").get(n.parse::<usize>().ok()?))
                .ok_or_else(|| format!("{own}: a child that is no field item"))?;
            for text in item
                .get("children")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
            {
                let text = text
                    .get("$ref")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{own}: a field without a text"))?;
                region_texts.insert(text, own);
                first.get_or_insert(text);
            }
        }
        match first {
            Some(first) => {
                region_first.insert(first, own);
            }
            None => regions_without_text.push(own),
        }
    }
    // The writer numbers an item by its position among the tree's items of
    // its bucket, so the buckets go in whole, each in its own order — a
    // field region where its first text stands, since its texts are numbered
    // there.
    let buckets = [
        "texts",
        "groups",
        "tables",
        "pictures",
        "tracks",
        "key_value_items",
    ];
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut order: Vec<(&str, &Value)> = Vec::new();
    let region_at = |own: &str| -> Res<&Value> {
        own.strip_prefix("#/field_regions/")
            .and_then(|n| bucket("field_regions").get(n.parse::<usize>().ok()?))
            .ok_or_else(|| format!("{own}: its `self_ref` is not its place"))
    };
    for name in buckets {
        for (n, item) in bucket(name).iter().enumerate() {
            let own = format!("#/{name}/{n}");
            let self_ref = item
                .get("self_ref")
                .and_then(Value::as_str)
                .filter(|r| *r == own)
                .ok_or_else(|| format!("{own}: its `self_ref` is not its place"))?;
            if let Some(&region) = region_first.get(self_ref) {
                ids.insert(region, order.len());
                order.push(("field_regions", region_at(region)?));
            }
            if region_texts.contains_key(self_ref) {
                continue;
            }
            ids.insert(self_ref, order.len());
            order.push((name, item));
        }
        if name == "texts" {
            for &region in &regions_without_text {
                ids.insert(region, order.len());
                order.push(("field_regions", region_at(region)?));
            }
        }
    }
    // The regions are numbered in the order they are written.
    let mut seen = 0;
    for (name, item) in &order {
        if *name == "field_regions" {
            if item.get("self_ref").and_then(Value::as_str)
                != Some(&format!("#/field_regions/{seen}"))
            {
                return Err("field regions out of their texts' order".into());
            }
            seen += 1;
        }
    }
    if seen != bucket("field_regions").len() {
        return Err("a field region listed twice".into());
    }
    let reader = Reader { ids: &ids, root };
    let mut tree = ItemTree {
        // The runs are written as they are read: nothing to re-join.
        inline_whitespace: true,
        // And the boxes with the file's digits: docling writes them
        // unrounded.
        exact_boxes: true,
        ..ItemTree::default()
    };
    for (name, item) in order {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("an item of `{name}` that is not an object"))?;
        tree.items.push(reader.item(name, obj)?);
        if name == "pictures" {
            if let Some(size) = obj.get("image").and_then(|i| i.get("size")) {
                let flags = int_size_flags(size);
                if flags != [false, false] {
                    tree.exact_integer_image_sizes
                        .push((tree.items.len() - 1, flags));
                }
            }
        }
    }
    tree.body = reader.refs(root.pointer("/body/children"), "body")?;
    // Items under the separate `furniture` root are root items on the
    // furniture layer (`content_layer` is read on each item below); they join
    // `body` after the body children — the canonical placement `write_tree`
    // gives furniture-layer root items — and keep their own content, layer
    // and provenance. A furniture item listed twice fails the single-listing
    // check just below.
    if root.get("furniture").is_some() {
        let furniture_refs = root
            .pointer("/furniture/children")
            .ok_or_else(|| "furniture: no list of references".to_string())?;
        tree.body
            .extend(reader.refs(Some(furniture_refs), "furniture")?);
    }
    // Every item hangs where its parent lists it.
    let mut listed = vec![0usize; tree.items.len()];
    for &child in tree
        .body
        .iter()
        .chain(tree.items.iter().flat_map(|i| &i.children))
    {
        listed[child] += 1;
    }
    for (id, item) in tree.items.iter().enumerate() {
        let under = match item.parent {
            Some(p) => tree.items[p].children.contains(&id),
            None => tree.body.contains(&id),
        };
        // A caption or a footnote is listed by its float as well as by its
        // parent; a rich cell's group by its table. Listed once by a parent
        // is what the writer needs to write the links back.
        if !under || listed[id] != 1 {
            return Err(format!("item {id}: not listed once, by its parent"));
        }
    }
    let mut pages = Vec::new();
    let mut page_images = Vec::new();
    // The sizes as the file has them, for the bounds check below.
    let mut sizes: HashMap<usize, (f64, f64)> = HashMap::new();
    if let Some(map) = root.get("pages").and_then(Value::as_object) {
        for (key, page) in map {
            let page = page.as_object().ok_or_else(|| format!("page `{key}`"))?;
            unknown(
                page,
                &["size", "image", "page_no"],
                &format!("page `{key}`"),
            )?;
            let no = page.get("page_no").and_then(Value::as_u64).unwrap_or(0) as usize;
            // Written back as read (`ItemTree::exact_page_sizes`), as a
            // float.
            let size = |k: &str| {
                page.get("size")
                    .and_then(|s| s.get(k))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
            };
            match (size("width"), size("height")) {
                (Some(w), Some(h)) if key.parse() == Ok(no) && no > 0 => {
                    pages.push((no, w as f32, h as f32));
                    sizes.insert(no, (w, h));
                }
                _ => return Err(format!("page `{key}`: its number or its size")),
            }
            if page.get("size").and_then(Value::as_object).map(|s| s.len()) != Some(2) {
                return Err(format!("page `{key}`: its size"));
            }
            if let Some(image) = page.get("image") {
                if let Some(size) = image.get("size") {
                    let flags = int_size_flags(size);
                    if flags != [false, false] {
                        tree.exact_integer_page_image_sizes.push((no, flags));
                    }
                }
                page_images.push((no, image_ref(image, &format!("page `{key}`"))?));
            }
        }
    }
    pages.sort_by_key(|p| p.0);
    tree.exact_page_sizes = pages
        .iter()
        .filter_map(|p| Some((p.0, sizes.get(&p.0).map(|&(w, h)| [w, h])?)))
        .collect();
    // The writer clamps a box to its page, as docling-core does on load: one
    // that reaches outside would come back moved.
    let size_of = |page_no: usize| sizes.get(&page_no).copied();
    let inside = |bbox: [f64; 4], (w, h): (f64, f64)| {
        bbox.iter()
            .zip([w, h, w, h])
            .all(|(v, hi)| (0.0..=hi.max(0.0)).contains(v))
    };
    for (id, item) in tree.items.iter().enumerate() {
        let provs = || item.prov.iter().chain(&item.more_prov);
        for p in provs() {
            if size_of(p.page_no).is_some_and(|size| !inside(p.bbox, size)) {
                return Err(format!("item {id}: a box outside its page"));
            }
        }
        // A table on one known page has its cells clamped to it too.
        let TreeKind::Table { table, .. } = &item.kind else {
            continue;
        };
        let mut on: Vec<usize> = provs().map(|p| p.page_no).collect();
        on.sort_unstable();
        on.dedup();
        let [page] = on[..] else { continue };
        let Some(size) = size_of(page) else { continue };
        let cells = table.cells.iter().flatten().enumerate();
        for (n, cell) in cells {
            let exact = table
                .exact_cell_boxes
                .as_ref()
                .and_then(|boxes| boxes.get(n).copied().flatten());
            let bbox = exact.or(cell.bbox.map(|b| b.map(f64::from)));
            if bbox.is_some_and(|b| !inside(b, size)) {
                return Err(format!("item {id}: a cell box outside its page"));
            }
        }
    }
    Ok(JsonTree {
        tree,
        pages,
        page_images,
    })
}

struct Reader<'a> {
    ids: &'a HashMap<&'a str, usize>,
    root: &'a Value,
}

/// The keys of `obj` outside `known`: what the tree has no place for.
fn unknown(obj: &serde_json::Map<String, Value>, known: &[&str], what: &str) -> Res<()> {
    match obj.keys().find(|k| !known.contains(&k.as_str())) {
        Some(key) => Err(format!("{what}: `{key}`")),
        None => Ok(()),
    }
}

fn text_of<'v>(obj: &'v serde_json::Map<String, Value>, key: &str, what: &str) -> Res<&'v str> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{what}: no `{key}`"))
}

fn empty_list(obj: &serde_json::Map<String, Value>, key: &str, what: &str) -> Res<()> {
    match obj.get(key).and_then(Value::as_array) {
        Some(list) if list.is_empty() => Ok(()),
        _ => Err(format!("{what}: `{key}` is not an empty list")),
    }
}

impl Reader<'_> {
    fn id(&self, reference: &Value, what: &str) -> Res<usize> {
        let obj = reference.as_object().filter(|o| o.len() == 1);
        obj.and_then(|o| o.get("$ref"))
            .and_then(Value::as_str)
            .and_then(|r| self.ids.get(r).copied())
            .ok_or_else(|| format!("{what}: a reference to no item"))
    }

    fn refs(&self, list: Option<&Value>, what: &str) -> Res<Vec<usize>> {
        list.and_then(Value::as_array)
            .ok_or_else(|| format!("{what}: no list of references"))?
            .iter()
            .map(|r| self.id(r, what))
            .collect()
    }

    /// The parts every item has: where it hangs, what hangs off it, its
    /// layer and its provenance.
    fn item(&self, bucket: &str, obj: &serde_json::Map<String, Value>) -> Res<TreeItem> {
        let what = text_of(obj, "self_ref", bucket)?;
        let parent = match obj.pointer_str("/parent/$ref") {
            Some("#/body" | "#/furniture") => None,
            Some(r) => Some(
                *self
                    .ids
                    .get(r)
                    .ok_or_else(|| format!("{what}: its parent is no item"))?,
            ),
            None => return Err(format!("{what}: no parent")),
        };
        let layer = match text_of(obj, "content_layer", what)? {
            "body" => None,
            "furniture" => Some(ContentLayer::Furniture),
            "notes" => Some(ContentLayer::Notes),
            "invisible" => Some(ContentLayer::Invisible),
            "background" => Some(ContentLayer::Background),
            other => return Err(format!("{what}: layer `{other}`")),
        };
        let mut provs = match obj.get("prov") {
            None if bucket == "groups" => Vec::new(),
            Some(Value::Array(list)) => list
                .iter()
                .map(|p| prov(p, what))
                .collect::<Res<Vec<_>>>()?,
            _ => return Err(format!("{what}: no `prov` list")),
        };
        let first = (!provs.is_empty()).then(|| provs.remove(0));
        let mut item = TreeItem {
            parent,
            children: match bucket {
                "field_regions" => Vec::new(),
                _ => self.refs(obj.get("children"), what)?,
            },
            layer,
            kind: TreeKind::Group {
                label: String::new(),
                name: String::new(),
            },
            prov: first,
            more_prov: provs,
            comments: Vec::new(),
            source: None,
            deleted: false,
            footnotes: Vec::new(),
            notes: Vec::new(),
            note_body: false,
            anchors: Vec::new(),
            number: None,
            revision: None,
            code_meta: None,
            image_source: None,
            block: None,
            href_source: None,
            classes: Vec::new(),
            language_hint: None,
            flavor: None,
            doclang_page: None,
        };
        if let Some(comments) = obj.get("comments") {
            item.comments = self.refs(Some(comments), what)?;
            if item.comments.is_empty() {
                return Err(format!("{what}: an empty `comments`"));
            }
        }
        const COMMON: [&str; 6] = [
            "self_ref",
            "parent",
            "children",
            "content_layer",
            "prov",
            "comments",
        ];
        match bucket {
            "texts" => self.text(obj, what, &mut item, &COMMON)?,
            "groups" => {
                unknown(obj, &[&COMMON[..4], &["name", "label"]].concat(), what)?;
                item.kind = TreeKind::Group {
                    label: text_of(obj, "label", what)?.to_string(),
                    name: text_of(obj, "name", what)?.to_string(),
                };
            }
            "tables" => self.table(obj, what, &mut item, &COMMON)?,
            "pictures" => self.picture(obj, what, &mut item, &COMMON)?,
            "tracks" => self.track(obj, what, &mut item, &COMMON)?,
            "key_value_items" => key_value(obj, what, &mut item, &COMMON)?,
            "field_regions" => self.field_region(obj, what, &mut item, &COMMON)?,
            other => return Err(format!("`{other}` items")),
        }
        Ok(item)
    }

    fn text(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
        item: &mut TreeItem,
        common: &[&str],
    ) -> Res<()> {
        let label = text_of(obj, "label", what)?;
        let text = text_of(obj, "text", what)?.to_string();
        let orig = text_of(obj, "orig", what)?;
        let orig = (orig != text).then(|| orig.to_string());
        let formatting = obj
            .get("formatting")
            .map(|f| formatting(f, what))
            .transpose()?;
        let hyperlink = match obj.get("hyperlink") {
            None => None,
            Some(Value::String(url)) => Some(url.clone()),
            Some(_) => return Err(format!("{what}: `hyperlink` is not a string")),
        };
        if let Some(source) = obj.get("source") {
            item.source = Some(Box::new(track(source, what)?));
        }
        if label == "code" {
            unknown(
                obj,
                &[
                    common,
                    &[
                        "label",
                        "orig",
                        "text",
                        "formatting",
                        "hyperlink",
                        "captions",
                        "references",
                        "footnotes",
                        "code_language",
                    ],
                ]
                .concat(),
                what,
            )?;
            if item.source.is_some() {
                return Err(format!("{what}: a code item with a `source`"));
            }
            empty_list(obj, "references", what)?;
            item.footnotes = self.refs(obj.get("footnotes"), what)?;
            // The writer maps a language name onto docling's label; the
            // label is a name it maps onto itself.
            let language = text_of(obj, "code_language", what)?;
            if crate::json::code_language_label(language) != language {
                return Err(format!("{what}: code language `{language}`"));
            }
            item.kind = TreeKind::Code {
                text,
                orig,
                language: (language != "unknown").then(|| language.to_string()),
                formatting,
                hyperlink,
                captions: self.refs(obj.get("captions"), what)?,
            };
            return Ok(());
        }
        unknown(
            obj,
            &[
                common,
                &[
                    "label",
                    "orig",
                    "text",
                    "formatting",
                    "hyperlink",
                    "level",
                    "enumerated",
                    "marker",
                    "source",
                ],
            ]
            .concat(),
            what,
        )?;
        let level = match obj.get("level") {
            None => None,
            Some(l) => Some(
                l.as_u64()
                    .and_then(|l| u8::try_from(l).ok())
                    .ok_or_else(|| format!("{what}: `level`"))?,
            ),
        };
        let list = match (obj.get("enumerated"), obj.get("marker")) {
            (None, None) => None,
            (Some(Value::Bool(enumerated)), Some(Value::String(marker))) => Some(ListMeta {
                enumerated: *enumerated,
                marker: marker.clone(),
            }),
            _ => return Err(format!("{what}: `enumerated` / `marker`")),
        };
        item.kind = TreeKind::Text {
            label: label.to_string(),
            text,
            orig,
            formatting,
            hyperlink,
            level,
            list,
        };
        Ok(())
    }

    fn table(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
        item: &mut TreeItem,
        common: &[&str],
    ) -> Res<()> {
        unknown(
            obj,
            &[
                common,
                &[
                    "label",
                    "captions",
                    "references",
                    "footnotes",
                    "data",
                    "annotations",
                ],
            ]
            .concat(),
            what,
        )?;
        empty_list(obj, "references", what)?;
        empty_list(obj, "annotations", what)?;
        let document_index = match text_of(obj, "label", what)? {
            "table" => false,
            "document_index" => true,
            other => return Err(format!("{what}: label `{other}`")),
        };
        let data = obj
            .get("data")
            .ok_or_else(|| format!("{what}: no `data`"))?;
        let (mut table, rich) = table_data(data, what)?;
        table.document_index = document_index;
        let rich_cells = rich
            .into_iter()
            .map(|(row, col, reference)| Ok((row, col, self.id(reference, what)?)))
            .collect::<Res<Vec<_>>>()?;
        item.kind = TreeKind::Table {
            table: Box::new(table),
            rich_cells,
            captions: self.refs(obj.get("captions"), what)?,
            footnotes: self.refs(obj.get("footnotes"), what)?,
        };
        Ok(())
    }

    fn picture(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
        item: &mut TreeItem,
        common: &[&str],
    ) -> Res<()> {
        unknown(
            obj,
            &[
                common,
                &[
                    "meta",
                    "label",
                    "source",
                    "captions",
                    "references",
                    "footnotes",
                    "image",
                    "annotations",
                ],
            ]
            .concat(),
            what,
        )?;
        if text_of(obj, "label", what)? != "picture" {
            return Err(format!("{what}: a picture of another label"));
        }
        empty_list(obj, "references", what)?;
        item.footnotes = self.refs(obj.get("footnotes"), what)?;
        if let Some(source) = obj.get("source") {
            item.source = Some(Box::new(track(source, what)?));
        }
        let (image, dpi) = match obj.get("image") {
            None => (None, None),
            Some(image) => {
                let image = image_ref(image, what)?;
                let dpi = image.dpi;
                (Some(image), Some(dpi))
            }
        };
        let mut classification = None;
        let mut extra_classes = Vec::new();
        let mut confidence = None;
        let mut chart = None;
        let mut description = None;
        if let Some(meta) = obj.get("meta") {
            let meta = meta
                .as_object()
                .ok_or_else(|| format!("{what}: `meta` is not an object"))?;
            unknown(
                meta,
                &[
                    "description",
                    "classification",
                    "tabular_chart",
                    "code",
                    IMAGE_SOURCE_META,
                ],
                &format!("{what} meta"),
            )?;
            if let Some(d) = meta.get("description") {
                let d = d.as_object();
                let field = |k: &str| d.and_then(|d| d.get(k)).and_then(Value::as_str);
                description = Some(
                    match (field("text"), field("created_by"), d.map(|d| d.len())) {
                        // An author that reads as "none" would be written back
                        // without one.
                        (Some(text), Some(by), Some(2)) if !by.is_empty() => PictureDescription {
                            text: text.to_string(),
                            provenance: by.to_string(),
                        },
                        // docling's own, backend-written: the text alone.
                        (Some(text), None, Some(1)) => PictureDescription::docling_meta(text),
                        _ => return Err(format!("{what}: `meta.description`")),
                    },
                );
            }
            if let Some(c) = meta.get("classification") {
                let predictions = c
                    .as_object()
                    .filter(|c| c.len() == 1)
                    .and_then(|c| c.get("predictions"))
                    .and_then(Value::as_array)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| format!("{what}: `classification`"))?;
                // The classifier's own output: every class with its
                // confidence and its author.
                let by_classifier = |p: &Value| {
                    let p = p.as_object().filter(|p| p.len() == 3)?;
                    let confidence = p.get("confidence")?.as_f64()?;
                    let known = p.get("created_by")?.as_str()? == "DocumentPictureClassifier"
                        && f64::from(confidence as f32) == confidence;
                    let class_name = p.get("class_name")?.as_str()?.to_string();
                    known.then_some(crate::PictureClass {
                        class_name,
                        confidence: confidence as f32,
                    })
                };
                if let Some(classes) = predictions
                    .iter()
                    .map(by_classifier)
                    .collect::<Option<Vec<_>>>()
                {
                    item.classes = classes;
                }
                for (n, p) in predictions.iter().enumerate() {
                    if !item.classes.is_empty() {
                        break;
                    }
                    let p = p
                        .as_object()
                        .ok_or_else(|| format!("{what}: a prediction"))?;
                    let name = text_of(p, "class_name", what)?.to_string();
                    match (n, p.get("confidence"), p.len()) {
                        (0, Some(conf), 2) => {
                            confidence = Some(
                                conf.as_f64()
                                    .ok_or_else(|| format!("{what}: a confidence"))?,
                            );
                            classification = Some(name);
                        }
                        (0, None, 1) => classification = Some(name),
                        (_, None, 1) if n > 0 => extra_classes.push(name),
                        _ => return Err(format!("{what}: a prediction's shape")),
                    }
                }
            }
            if let Some(t) = meta.get("tabular_chart") {
                let data = t
                    .as_object()
                    .filter(|t| t.len() == 1)
                    .and_then(|t| t.get("chart_data"))
                    .ok_or_else(|| format!("{what}: `tabular_chart`"))?;
                if classification.is_none() {
                    return Err(format!("{what}: a chart without its kind"));
                }
                let (table, rich) = table_data(data, what)?;
                if !rich.is_empty() || table.rows.is_empty() {
                    return Err(format!("{what}: a chart's data"));
                }
                chart = Some(table);
            }
            if let Some(source) = meta.get(IMAGE_SOURCE_META) {
                let source = source
                    .as_str()
                    .ok_or_else(|| format!("{what}: `meta.{IMAGE_SOURCE_META}`"))?;
                item.image_source = Some(source.to_string());
            }
            if let Some(code) = meta.get("code") {
                let code = code.as_object().filter(|c| c.len() == 2);
                let field = |k: &str| code.and_then(|c| c.get(k)).and_then(Value::as_str);
                match (field("text"), field("language")) {
                    (Some(text), Some(language)) => {
                        item.code_meta = Some(Box::new((text.to_string(), language.to_string())));
                    }
                    _ => return Err(format!("{what}: `meta.code`")),
                }
            }
        }
        // The annotations mirror the description, and nothing else.
        let annotations = obj
            .get("annotations")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{what}: no `annotations`"))?;
        // The annotations mirror the classifier's predictions, then the
        // description, and nothing else.
        let mut mirrored = Vec::new();
        if !item.classes.is_empty() {
            let predicted: Vec<Value> = item
                .classes
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "class_name": c.class_name,
                        "confidence": f64::from(c.confidence),
                    })
                })
                .collect();
            mirrored.push(serde_json::json!({
                "kind": "classification",
                "provenance": "DocumentPictureClassifier",
                "predicted_classes": predicted,
            }));
        }
        if let Some(d) = description.as_ref().filter(|d| !d.is_docling_meta()) {
            mirrored.push(serde_json::json!({
                "kind": "description",
                "text": d.text,
                "provenance": d.provenance,
            }));
        }
        if *annotations != mirrored {
            return Err(format!("{what}: annotations of its own"));
        }
        item.kind = TreeKind::Picture {
            captions: self.refs(obj.get("captions"), what)?,
            image: image.map(Box::new),
            classification,
            extra_classes,
            description,
            confidence,
            chart: chart.map(Box::new),
            dpi,
        };
        Ok(())
    }

    fn track(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
        item: &mut TreeItem,
        common: &[&str],
    ) -> Res<()> {
        unknown(
            obj,
            &[
                common,
                &[
                    "label",
                    "captions",
                    "references",
                    "footnotes",
                    "image",
                    "audio",
                    "video",
                ],
            ]
            .concat(),
            what,
        )?;
        if text_of(obj, "label", what)? != "track" {
            return Err(format!("{what}: a track of another label"));
        }
        empty_list(obj, "references", what)?;
        item.footnotes = self.refs(obj.get("footnotes"), what)?;
        let (image, dpi) = match obj.get("image") {
            None => (None, None),
            Some(image) => {
                let image = image_ref(image, what)?;
                let dpi = image.dpi;
                (Some(image), Some(dpi))
            }
        };
        let media = |key: &str| -> Res<Option<crate::MediaRef>> {
            let Some(m) = obj.get(key) else {
                return Ok(None);
            };
            let m = m.as_object().filter(|m| m.len() == 2);
            let field = |k: &str| m.and_then(|m| m.get(k)).and_then(Value::as_str);
            match (field("mimetype"), field("uri")) {
                (Some(mimetype), Some(uri)) => Ok(Some(crate::MediaRef {
                    mimetype: mimetype.to_string(),
                    uri: uri.to_string(),
                    data: None,
                })),
                _ => Err(format!("{what}: `{key}`")),
            }
        };
        item.kind = TreeKind::Track {
            captions: self.refs(obj.get("captions"), what)?,
            image: image.map(Box::new),
            dpi,
            audio: media("audio")?,
            video: media("video")?,
        };
        Ok(())
    }

    /// A field region with its field items and their texts folded back in.
    fn field_region(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
        item: &mut TreeItem,
        common: &[&str],
    ) -> Res<()> {
        unknown(obj, &[&common[..5], &["label"]].concat(), what)?;
        if text_of(obj, "label", what)? != "field_region" || item.prov.is_some() {
            return Err(format!("{what}: a field region's shape"));
        }
        let at = |reference: &Value, bucket: &str| -> Res<&serde_json::Map<String, Value>> {
            reference
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix('#'))
                .filter(|r| r.starts_with(&format!("/{bucket}/")))
                .and_then(|r| self.root.pointer(r))
                .and_then(Value::as_object)
                .ok_or_else(|| format!("{what}: a child outside `{bucket}`"))
        };
        let children = |o: &serde_json::Map<String, Value>| -> Res<Vec<Value>> {
            o.get("children")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| format!("{what}: no children"))
        };
        let mut items = Vec::new();
        for field_ref in children(obj)? {
            let field = at(&field_ref, "field_items")?;
            unknown(field, &[&common[..5], &["label"]].concat(), what)?;
            let plain = text_of(field, "label", what)? == "field_item"
                && text_of(field, "content_layer", what)? == text_of(obj, "content_layer", what)?
                && field.pointer_str("/parent/$ref") == obj.get("self_ref").and_then(Value::as_str)
                && field
                    .get("prov")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty);
            if !plain {
                return Err(format!("{what}: a field item's shape"));
            }
            let mut out = crate::FieldItem::default();
            let mut last = 0;
            for text_ref in children(field)? {
                let text = at(&text_ref, "texts")?;
                unknown(
                    text,
                    &[&common[..5], &["label", "orig", "text", "kind"]].concat(),
                    what,
                )?;
                let own = text_of(text, "text", what)?;
                let plain = text_of(text, "orig", what)? == own
                    && text
                        .get("children")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                    && text
                        .get("prov")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                    && text.pointer_str("/parent/$ref")
                        == field.get("self_ref").and_then(Value::as_str);
                if !plain {
                    return Err(format!("{what}: a field text's shape"));
                }
                // The writer takes the text in its Markdown-escaped form.
                let escaped = own
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('_', "\\_");
                let (rank, slot) = match text_of(text, "label", what)? {
                    "marker" => (1, &mut out.marker),
                    "field_key" => (2, &mut out.key),
                    "field_value" => (3, &mut out.value),
                    other => return Err(format!("{what}: a field text labeled `{other}`")),
                };
                if rank <= last {
                    return Err(format!("{what}: a field's texts out of order"));
                }
                last = rank;
                *slot = Some(escaped);
                match text.get("kind") {
                    None => {}
                    Some(Value::String(kind)) if rank == 3 => out.value_kind = Some(kind.clone()),
                    Some(_) => return Err(format!("{what}: a field text's `kind`")),
                }
            }
            if out.value_kind.is_some() && out.value.is_none() {
                return Err(format!("{what}: a field kind without its value"));
            }
            items.push(out);
        }
        item.kind = TreeKind::FieldRegion { items };
        Ok(())
    }
}

/// A `KeyValueItem`: docling's graph, cell for cell and link for link.
fn key_value(
    obj: &serde_json::Map<String, Value>,
    what: &str,
    item: &mut TreeItem,
    common: &[&str],
) -> Res<()> {
    unknown(
        obj,
        &[
            &common[..5],
            &["label", "captions", "references", "footnotes", "graph"],
        ]
        .concat(),
        what,
    )?;
    for list in ["captions", "references", "footnotes", "children"] {
        empty_list(obj, list, what)?;
    }
    if text_of(obj, "label", what)? != "key_value_region" || item.prov.is_some() {
        return Err(format!("{what}: a key-value item's shape"));
    }
    let bad = || format!("{what}: `graph`");
    let graph = obj
        .get("graph")
        .and_then(Value::as_object)
        .filter(|g| g.len() == 2)
        .ok_or_else(bad)?;
    let list = |k: &str| graph.get(k).and_then(Value::as_array).ok_or_else(bad);
    let mut cells = Vec::new();
    for cell in list("cells")? {
        let c = cell.as_object().filter(|c| c.len() == 4).ok_or_else(bad)?;
        let text = |k: &str| {
            c.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(bad)
        };
        cells.push(crate::GraphCell {
            label: text("label")?,
            cell_id: c.get("cell_id").and_then(Value::as_u64).ok_or_else(bad)? as usize,
            text: text("text")?,
            orig: text("orig")?,
        });
    }
    let mut links = Vec::new();
    for link in list("links")? {
        let l = link.as_object().filter(|l| l.len() == 3).ok_or_else(bad)?;
        let id = |k: &str| {
            l.get(k)
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .ok_or_else(bad)
        };
        links.push(crate::GraphLink {
            label: l
                .get("label")
                .and_then(Value::as_str)
                .ok_or_else(bad)?
                .to_string(),
            source_cell_id: id("source_cell_id")?,
            target_cell_id: id("target_cell_id")?,
        });
    }
    item.kind = TreeKind::KeyValueGraph { cells, links };
    Ok(())
}

/// `serde_json::Map` has no `pointer`; this reads a string two keys down.
trait PointerStr {
    fn pointer_str(&self, path: &str) -> Option<&str>;
}

impl PointerStr for serde_json::Map<String, Value> {
    fn pointer_str(&self, path: &str) -> Option<&str> {
        let mut parts = path.trim_start_matches('/').split('/');
        let mut at = self.get(parts.next()?)?;
        for part in parts {
            at = at.get(part)?;
        }
        at.as_str()
    }
}

fn prov(p: &Value, what: &str) -> Res<TreeProv> {
    let bad = || format!("{what}: a `prov` entry");
    let obj = p.as_object().filter(|o| o.len() == 3).ok_or_else(bad)?;
    let bbox = obj
        .get("bbox")
        .and_then(Value::as_object)
        .filter(|b| b.len() == 5)
        .ok_or_else(bad)?;
    // Written back as it is read (`ItemTree::exact_boxes`), as a float;
    // an integer coordinate is a float too.
    let side = |k: &str| {
        bbox.get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("{what}: a box side that is not a number"))
    };
    let bottom_left = match bbox.get("coord_origin").and_then(Value::as_str) {
        Some("BOTTOMLEFT") => true,
        Some("TOPLEFT") => false,
        _ => return Err(bad()),
    };
    let span = obj
        .get("charspan")
        .and_then(Value::as_array)
        .filter(|s| s.len() == 2)
        .ok_or_else(bad)?;
    let at = |n: usize| span[n].as_u64().map(|v| v as usize).ok_or_else(bad);
    Ok(TreeProv {
        page_no: obj.get("page_no").and_then(Value::as_u64).ok_or_else(bad)? as usize,
        bbox: [side("l")?, side("t")?, side("r")?, side("b")?],
        bottom_left,
        charspan: [at(0)?, at(1)?],
    })
}

fn formatting(f: &Value, what: &str) -> Res<Formatting> {
    let bad = || format!("{what}: `formatting`");
    let obj = f.as_object().filter(|o| o.len() == 5).ok_or_else(bad)?;
    let flag = |k: &str| obj.get(k).and_then(Value::as_bool).ok_or_else(bad);
    Ok(Formatting {
        bold: flag("bold")?,
        italic: flag("italic")?,
        underline: flag("underline")?,
        strikethrough: flag("strikethrough")?,
        script: match obj.get("script").and_then(Value::as_str) {
            Some("baseline") => Script::Baseline,
            Some("sub") => Script::Sub,
            Some("super") => Script::Super,
            _ => return Err(bad()),
        },
    })
}

fn track(source: &Value, what: &str) -> Res<TreeTrack> {
    let bad = || format!("{what}: `source`");
    let entry = source
        .as_array()
        .filter(|s| s.len() == 1)
        .and_then(|s| s[0].as_object())
        .ok_or_else(bad)?;
    unknown(
        entry,
        &["kind", "start_time", "end_time", "identifier", "voice"],
        &format!("{what} source"),
    )?;
    if entry.get("kind").and_then(Value::as_str) != Some("track") {
        return Err(bad());
    }
    let time = |k: &str| entry.get(k).and_then(Value::as_f64).ok_or_else(bad);
    let name = |k: &str| match entry.get(k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad()),
    };
    Ok(TreeTrack {
        start_time: time("start_time")?,
        end_time: time("end_time")?,
        identifier: name("identifier")?,
        voice: name("voice")?,
    })
}

/// Which of `size`'s `width` / `height` are integer JSON numbers rather
/// than floats, so an exact read-back writes them back with their own token.
fn int_size_flags(size: &Value) -> [bool; 2] {
    [
        size.get("width").is_some_and(|v| v.is_i64() || v.is_u64()),
        size.get("height").is_some_and(|v| v.is_i64() || v.is_u64()),
    ]
}

/// docling's `ImageRef` with its bytes inline, as the writer writes it.
fn image_ref(image: &Value, what: &str) -> Res<PictureImage> {
    let bad = || format!("{what}: `image`");
    let obj = image.as_object().filter(|o| o.len() == 4).ok_or_else(bad)?;
    let mimetype = obj
        .get("mimetype")
        .and_then(Value::as_str)
        .ok_or_else(bad)?;
    let uri = obj.get("uri").and_then(Value::as_str).ok_or_else(bad)?;
    let size = |k: &str| {
        obj.get("size")
            .and_then(|s| s.get(k))
            // Written as a float (`60.0`); an integer size is read too.
            .and_then(Value::as_f64)
            .filter(|v| v.fract() == 0.0 && *v >= 0.0)
            .ok_or_else(bad)
    };
    let data = uri
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .filter(|(mime, _)| *mime == mimetype)
        .and_then(|(_, b64)| crate::base64::decode(b64))
        .ok_or_else(bad)?;
    Ok(PictureImage {
        mimetype: mimetype.to_string(),
        width: size("width")? as u32,
        height: size("height")? as u32,
        data,
        dpi: obj
            .get("dpi")
            .and_then(Value::as_u64)
            .and_then(|d| u32::try_from(d).ok())
            .ok_or_else(bad)?,
        display_size: None,
    })
}

/// A rich cell: its row, its column, the reference to its group.
type RichCell<'v> = (usize, usize, &'v Value);

/// docling's `TableData` as the [`Table`] the writer writes it from: the
/// cells first-class, the rows their grid; and the rich cells' references.
fn table_data<'v>(data: &'v Value, what: &str) -> Res<(Table, Vec<RichCell<'v>>)> {
    let bad = |why: &str| format!("{what}: table data ({why})");
    let obj = data
        .as_object()
        .filter(|o| o.len() == 5)
        .ok_or_else(|| bad("its keys"))?;
    if obj.get("orientation").and_then(Value::as_str) != Some("rot_0") {
        return Err(bad("orientation"));
    }
    let count = |k: &str| {
        obj.get(k)
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .ok_or_else(|| bad(k))
    };
    let (num_rows, num_cols) = (count("num_rows")?, count("num_cols")?);
    if num_rows.saturating_mul(num_cols) > crate::limits::max_table_cells() {
        return Err(bad("its size"));
    }
    let cells_json = obj
        .get("table_cells")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("table_cells"))?;
    let mut cells = Vec::with_capacity(cells_json.len());
    let mut rich = Vec::new();
    let mut exact_boxes: Vec<Option<[f64; 4]>> = Vec::with_capacity(cells_json.len());
    let mut needs_exact = false;
    for cell in cells_json {
        let c = cell.as_object().ok_or_else(|| bad("a cell"))?;
        unknown(
            c,
            &[
                "row_span",
                "col_span",
                "start_row_offset_idx",
                "end_row_offset_idx",
                "start_col_offset_idx",
                "end_col_offset_idx",
                "text",
                "column_header",
                "row_header",
                "row_section",
                "fillable",
                "bbox",
                "ref",
            ],
            &format!("{what} cell"),
        )?;
        let n = |k: &str| {
            c.get(k)
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .ok_or_else(|| bad(k))
        };
        let flag = |k: &str| c.get(k).and_then(Value::as_bool).ok_or_else(|| bad(k));
        if flag("fillable")? {
            return Err(bad("a fillable cell"));
        }
        let (start_row, start_col) = (n("start_row_offset_idx")?, n("start_col_offset_idx")?);
        let (row_span, col_span) = (n("row_span")?, n("col_span")?);
        if n("end_row_offset_idx")? != start_row + row_span
            || n("end_col_offset_idx")? != start_col + col_span
        {
            return Err(bad("a cell's extent"));
        }
        let bbox = match c.get("bbox") {
            None => {
                exact_boxes.push(None);
                None
            }
            Some(b) => {
                let b = b
                    .as_object()
                    .filter(|b| b.len() == 5)
                    .ok_or_else(|| bad("a cell box"))?;
                if b.get("coord_origin").and_then(Value::as_str) != Some("TOPLEFT") {
                    return Err(bad("a cell box's origin"));
                }
                let mut sides = [0f32; 4];
                let mut exact = [0f64; 4];
                for ((slot, as_read), key) in sides
                    .iter_mut()
                    .zip(exact.iter_mut())
                    .zip(["l", "t", "r", "b"])
                {
                    let v = b
                        .get(key)
                        .and_then(Value::as_f64)
                        .ok_or_else(|| bad("a cell box"))?;
                    // The cell holds an `f32`; a box that is not one —
                    // docling's full-precision floats, our own two decimals
                    // — is kept beside it as read (`exact_cell_boxes`).
                    if !v.is_finite() {
                        return Err(bad("a cell box"));
                    }
                    needs_exact |= f64::from(v as f32) != v;
                    *slot = v as f32;
                    *as_read = v;
                }
                exact_boxes.push(Some(exact));
                Some(sides)
            }
        };
        if let Some(reference) = c.get("ref") {
            rich.push((start_row, start_col, reference));
        }
        cells.push(TableCell {
            text: c
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("a cell's text"))?
                .to_string(),
            bbox,
            start_row,
            start_col,
            row_span,
            col_span,
            column_header: flag("column_header")?,
            row_header: flag("row_header")?,
            row_section: flag("row_section")?,
        });
    }
    // The writer derives the grid from the cells: each slot shows the last
    // cell covering it (without its `ref`), a slot none covers docling's
    // empty filler cell. A file whose grid is anything else — an older
    // schema's, cells without their flags — is not one the tree writes.
    let mut covering: Vec<Option<usize>> = vec![None; num_rows * num_cols];
    for (n, c) in cells.iter().enumerate() {
        for r in c.start_row..(c.start_row + c.row_span).min(num_rows) {
            for k in c.start_col..(c.start_col + c.col_span).min(num_cols) {
                covering[r * num_cols + k] = Some(n);
            }
        }
    }
    let grid = obj
        .get("grid")
        .and_then(Value::as_array)
        .filter(|g| g.len() == num_rows)
        .ok_or_else(|| bad("grid"))?;
    let mut rows = Vec::with_capacity(num_rows);
    for (r, row) in grid.iter().enumerate() {
        let row = row
            .as_array()
            .filter(|r| r.len() == num_cols)
            .ok_or_else(|| bad("a grid row"))?;
        let mut texts = Vec::with_capacity(num_cols);
        for (k, slot) in row.iter().enumerate() {
            let slot = slot.as_object().ok_or_else(|| bad("a grid slot"))?;
            let same = match covering[r * num_cols + k] {
                Some(n) => {
                    let cell = cells_json[n].as_object().ok_or_else(|| bad("a cell"))?;
                    slot.len() + usize::from(cell.contains_key("ref")) == cell.len()
                        && slot.iter().all(|(key, v)| cell.get(key) == Some(v))
                }
                None => {
                    let filler = serde_json::json!({
                        "row_span": 1,
                        "col_span": 1,
                        "start_row_offset_idx": r,
                        "end_row_offset_idx": r + 1,
                        "start_col_offset_idx": k,
                        "end_col_offset_idx": k + 1,
                        "text": "",
                        "column_header": false,
                        "row_header": false,
                        "row_section": false,
                        "fillable": false,
                    });
                    filler.as_object() == Some(slot)
                }
            };
            if !same {
                return Err(bad("a grid slot that is not its cell"));
            }
            texts.push(
                slot.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        rows.push(texts);
    }
    // No cells at all: the writer would make one per slot of `rows`.
    if cells.is_empty() && num_rows * num_cols > 0 {
        return Err(bad("a grid without cells"));
    }
    let table = Table {
        rows,
        cells: (!cells.is_empty()).then_some(cells),
        exact_cell_boxes: needs_exact.then_some(exact_boxes),
        ..Table::default()
    };
    Ok((table, rich))
}
