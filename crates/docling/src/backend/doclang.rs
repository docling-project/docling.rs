//! DocLang input backend — reads `.dclg`/`.dclg.xml` (bare DocLang XML) and
//! `.dclx` (the OPC archive whose `document.xml` holds the markup) back into a
//! [`DoclingDocument`], the inverse of the DocLang serializer in
//! `docling-core::doclang`. Mirrors docling's `DocLangDocumentBackend` /
//! `DocLangArchiveBackend` (docling-core's `DocLangDocDeserializer`).
//!
//! The parse is deliberately tolerant: unknown elements recurse into their
//! children, unknown attributes are ignored, and whitespace follows the
//! deserializer's rules — pretty-printed indentation collapses, while CDATA
//! sections and `<content>` wrappers keep their text verbatim.

use roxmltree::{Document, Node as XmlNode};

use crate::backend::ooxml::Package;
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::format::InputFormat;
use crate::source::SourceDocument;
use docling_core::{DoclingDocument, Node};

pub struct DoclangBackend;

impl DeclarativeBackend for DoclangBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        // The archive stays open for the tree walk: a `<src uri>` names one
        // of its assets (docling's `media_root`).
        let mut pkg: Option<Package> = None;
        let xml: String = if source.format == InputFormat::Dclx {
            let p = pkg.insert(
                Package::open(&source.bytes)
                    .ok_or_else(|| ConversionError::Parse("dclx: not a zip archive".into()))?,
            );
            p.read("document.xml")
                .ok_or_else(|| ConversionError::Parse("dclx: no document.xml".into()))?
        } else {
            source.text()?.to_string()
        };
        super::xml_depth::check(&xml, "doclang")?;
        // DocLang 0.9's reading rules first, as docling-core's deserializer
        // applies them (`_apply_whitespace_rules`): each text node holds
        // exactly its reading, so both walks below read text as is — a
        // whitespace sequence one space, none at a block's edges.
        let xml = docling_core::doclang_apply_reading_rules(&xml).unwrap_or(xml);
        let dom = Document::parse(&xml).map_err(|e| ConversionError::with_source("doclang", e))?;
        let root = dom.root_element();
        if root.tag_name().name() != "doclang" {
            return Err(ConversionError::Parse(format!(
                "doclang: unexpected root element <{}>",
                root.tag_name().name()
            )));
        }
        check_table_budget(root)?;
        let mut doc = DoclingDocument::new(&source.name);
        // One walk (#1426): docling's item tree (see `doclang_tree`) is the
        // document — what the JSON export writes — and the nodes every
        // other export reads are lowered from it. The deserializer lays
        // every document out on 512×512 pages, one per `<page_break>`: the
        // page list the lowering and the export's page map read.
        let (mut tree, pages) = super::doclang_tree::build(root, pkg.as_mut());
        // DocLang's reading rules give every run its own whitespace — the
        // runs schema 1.11.0 expects (#997).
        tree.inline_whitespace = true;
        doc.tree = Some(tree);
        for page_no in 1..=pages {
            doc.push(Node::PageInfo {
                page_no,
                width: super::doclang_tree::PAGE_SIZE,
                height: super::doclang_tree::PAGE_SIZE,
            });
        }
        // The HTML flavor: a field region is a node, a rich cell its
        // blocks — the Markdown is docling's on every upstream fixture.
        super::lower::lower_tree(&mut doc, docling_core::tree::TreeFlavor::Html);
        Ok(doc)
    }
}

// ---------------------------------------------------------------------------
// Block-level walk.
// ---------------------------------------------------------------------------

/// Every OTSL table of the document against the cell budget (#861) before
/// either walk materializes a grid: the dense `rows` here and the
/// `num_rows × num_cols` grid of `doclang_tree` are `rows × the widest
/// row`, so one row of a million tokens plus a million rows of one — a few
/// megabytes of XML — would ask for 10^12 slots. Nested tables (a rich
/// cell's) are tables of their own, counted on their own.
fn check_table_budget(root: XmlNode) -> Result<(), ConversionError> {
    fn dims(el: XmlNode, rows: &mut usize, cols: &mut usize, cur: &mut usize) {
        for child in el.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "nl" => {
                    if *cur > 0 {
                        *rows += 1;
                        *cols = (*cols).max(*cur);
                        *cur = 0;
                    }
                }
                "fcel" | "ched" | "rhed" | "ecel" | "lcel" | "ucel" | "xcel" | "srow" | "corn" => {
                    *cur += 1
                }
                "table" | "tabular" | "index" => {}
                // A `<content>` wrapper or a cell's content: tokens may sit
                // below it (the tree walk's `otsl_parts`).
                _ => dims(child, rows, cols, cur),
            }
        }
    }
    let mut budget = docling_core::limits::TableCellBudget::new();
    for el in root
        .descendants()
        .filter(|n| n.is_element() && matches!(n.tag_name().name(), "table" | "tabular" | "index"))
    {
        let (mut rows, mut cols, mut cur) = (0usize, 0usize, 0usize);
        dims(el, &mut rows, &mut cols, &mut cur);
        if cur > 0 {
            rows += 1;
            cols = cols.max(cur);
        }
        budget
            .table(&format!("doclang <{}>", el.tag_name().name()), rows, cols)
            .map_err(|e| ConversionError::with_source("doclang", e))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inline content.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Lists.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tables and pictures.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::DeclarativeBackend;
    use crate::{InputFormat, SourceDocument};

    fn md(dclg: &str) -> String {
        let src =
            SourceDocument::from_bytes("t.dclg", InputFormat::XmlDoclang, dclg.as_bytes().to_vec());
        DoclangBackend.convert(&src).unwrap().export_to_markdown()
    }

    /// #861: one row of 1001 tokens and 1000 rows of one token ask for a
    /// 1001 × 1001 grid — past the per-table cap — from two thousand
    /// tokens; the document is refused before either walk builds it. The
    /// same tokens as one wide row alone fit.
    #[test]
    fn oversized_otsl_table_is_rejected_with_a_typed_limit() {
        let wide = "<fcel/>".repeat(1001);
        let tall = "<fcel/><nl/>".repeat(1000);
        let dclg = |table: &str| format!("<doclang><table>{table}</table></doclang>");
        let convert = |dclg: String| {
            DoclangBackend.convert(&SourceDocument::from_bytes(
                "t.dclg",
                InputFormat::XmlDoclang,
                dclg.into_bytes(),
            ))
        };
        let err = convert(dclg(&format!("{wide}<nl/>{tall}"))).unwrap_err();
        let limit = err.limit().expect("typed limit");
        assert_eq!(limit.variable, "DOCLING_RS_MAX_TABLE_CELLS");
        assert_eq!(limit.actual, 1001 * 1001);
        assert!(convert(dclg(&wide)).is_ok());
        // Tokens under a `<content>` wrapper count the same.
        let err = convert(dclg(&format!("<content>{wide}<nl/>{tall}</content>"))).unwrap_err();
        assert!(err.limit().is_some(), "{err}");
    }

    fn json_of(dclg: &str) -> serde_json::Value {
        let src =
            SourceDocument::from_bytes("t.dclg", InputFormat::XmlDoclang, dclg.as_bytes().to_vec());
        serde_json::from_str(&DoclangBackend.convert(&src).unwrap().export_to_json()).unwrap()
    }

    /// The JSON is docling-core's `DocLangDocDeserializer` tree: a mixed
    /// `<text>` is an `inline` group of per-run items (an empty `<text/>` an
    /// empty text item), a `<location>` quartet is the item's `prov` on the 512
    /// page grid with `charspan = (0, len)`, a `<page_break>` opens another
    /// 512×512 page, list items carry `marker: ""` unless the `<ldiv>` says
    /// otherwise, and a CDATA code body is read the way minidom splits it —
    /// the pretty-print whitespace around it is not part of the code.
    #[test]
    fn tree_follows_the_docling_deserializer() {
        let json = json_of(
            r#"<doclang version="0.7">
  <heading level="2">
    <location value="10"/><location value="20"/><location value="30"/><location value="40"/>
    Title
  </heading>
  <text>plain <bold>strong</bold> tail</text>
  <text/>
  <list class="ordered">
    <ldiv><marker>a)</marker></ldiv>
    virtual <italic>text</italic>
    <ldiv/>
    <text>wrapped</text>
    <list><ldiv/>nested</list>
  </list>
  <page_break/>
  <code>
    <label value="Python"/>
<![CDATA[print("hi")]]>  </code>
</doclang>"#,
        );
        let texts = json["texts"].as_array().unwrap();
        let groups = json["groups"].as_array().unwrap();
        assert_eq!(texts[0]["label"], "section_header");
        assert_eq!(texts[0]["level"], 1);
        assert_eq!(texts[0]["prov"][0]["charspan"], serde_json::json!([0, 5]));
        assert_eq!(texts[0]["prov"][0]["bbox"]["r"], 30.0);
        // `plain <bold>strong</bold> tail` → inline group of three items.
        assert_eq!(groups[0]["label"], "inline");
        assert_eq!(groups[0]["name"], "group");
        assert_eq!(groups[0]["children"].as_array().unwrap().len(), 3);
        assert_eq!(texts[2]["text"], "strong");
        assert_eq!(texts[2]["formatting"]["bold"], true);
        // The empty `<text/>` is an empty text item (docling-core 2.102's
        // `_is_empty_text_block`), not an empty inline group.
        assert_eq!(texts[4]["label"], "text");
        assert_eq!(texts[4]["text"], "");
        assert_eq!(texts[4]["parent"]["$ref"], "#/body");
        // The list: `a)` marker kept, virtual text with a styled run → an
        // empty item holding an inline group; the wrapped item keeps its
        // text and parents the nested list.
        assert_eq!(groups[1]["label"], "list");
        assert_eq!(groups[1]["name"], "group");
        assert_eq!(texts[5]["label"], "list_item");
        assert_eq!(texts[5]["text"], "");
        assert_eq!(texts[5]["marker"], "a)");
        assert_eq!(texts[5]["enumerated"], true);
        assert_eq!(texts[5]["children"][0]["$ref"], "#/groups/2");
        assert_eq!(texts[8]["text"], "wrapped");
        assert_eq!(texts[8]["marker"], "");
        assert_eq!(texts[8]["children"][0]["$ref"], "#/groups/3");
        assert_eq!(texts[9]["text"], "nested");
        assert_eq!(texts[9]["parent"]["$ref"], "#/groups/3");
        // The code block: label → language, CDATA verbatim, whitespace gone.
        let code = texts.last().unwrap();
        assert_eq!(code["label"], "code");
        assert_eq!(code["text"], "print(\"hi\")");
        assert_eq!(code["code_language"], "Python");
        assert_eq!(json["pages"]["1"]["size"]["width"], 512.0);
        assert_eq!(json["pages"]["2"]["page_no"], 2);
    }

    /// Floats: the caption is a body-level item created before its table or
    /// picture, a rich cell's content hangs off an `unspecified` group under
    /// the table (the cell's `ref`), a `ched` cell is a column header with
    /// its span, and a chart picture carries its label (confidence 1.0) and
    /// `<tabular>` data.
    #[test]
    fn floats_captions_rich_cells_and_charts() {
        let json = json_of(
            r#"<doclang version="0.7">
  <table>
    <caption>Cap</caption>
    <ched/>H<lcel/><nl/>
    <fcel/><text>rich</text><list><ldiv/>item</list><fcel/>plain<nl/>
  </table>
  <picture class="chart">
    <label value="line_chart"/>
    <caption><![CDATA['col-3']]></caption>
    <tabular><ched/>c<nl/><fcel/>1<nl/></tabular>
  </picture>
</doclang>"#,
        );
        let body: Vec<&str> = json["body"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["$ref"].as_str().unwrap())
            .collect();
        assert_eq!(
            body,
            ["#/texts/0", "#/tables/0", "#/texts/3", "#/pictures/0"]
        );
        assert_eq!(json["texts"][0]["label"], "caption");
        assert_eq!(json["tables"][0]["captions"][0]["$ref"], "#/texts/0");
        let cells = json["tables"][0]["data"]["table_cells"].as_array().unwrap();
        assert_eq!(cells[0]["column_header"], true);
        assert_eq!(cells[0]["col_span"], 2);
        // `"".join(self._get_text(part) …)`: the parts' texts concatenate.
        assert_eq!(cells[1]["text"], "richitem");
        assert_eq!(cells[1]["ref"]["$ref"], "#/groups/0");
        assert_eq!(json["groups"][0]["label"], "unspecified");
        assert_eq!(json["groups"][0]["parent"]["$ref"], "#/tables/0");
        assert_eq!(json["texts"][1]["parent"]["$ref"], "#/groups/0");
        assert_eq!(json["groups"][1]["label"], "list");
        assert_eq!(json["groups"][1]["parent"]["$ref"], "#/groups/0");
        assert_eq!(cells[2]["text"], "plain");
        assert_eq!(json["texts"][3]["text"], "'col-3'");
        let pic = &json["pictures"][0];
        assert_eq!(pic["captions"][0]["$ref"], "#/texts/3");
        assert_eq!(
            pic["meta"]["classification"]["predictions"][0],
            serde_json::json!({ "confidence": 1.0, "class_name": "line_chart" })
        );
        assert_eq!(pic["meta"]["tabular_chart"]["chart_data"]["num_rows"], 2);
    }

    /// docling-core#1092: an unthreaded heading without content is kept as
    /// an empty title / section header with its prov; an empty fragment of
    /// a threaded heading stays a fragment. docling-core#1116: a rich cell
    /// after `<ched/>`, `<rhed/>` or `<srow/>` keeps its header flags.
    #[test]
    fn empty_headings_and_rich_header_cells() {
        let json = json_of(
            r#"<doclang version="0.7">
  <heading level="1"><location value="1"/><location value="2"/><location value="3"/><location value="4"/></heading>
  <heading level="2">  </heading>
  <heading level="2"><thread id="t1"/>Split</heading>
  <heading level="2"><thread id="t1"/></heading>
  <table>
    <ched/><text>rich head</text><ched/>plain<nl/>
    <rhed/><text>rich row</text><fcel/>x<nl/>
    <srow/><text>rich section</text><lcel/><nl/>
  </table>
</doclang>"#,
        );
        let texts = json["texts"].as_array().unwrap();
        assert_eq!(texts[0]["label"], "title");
        assert_eq!(texts[0]["text"], "");
        assert_eq!(texts[0]["prov"].as_array().unwrap().len(), 1);
        assert_eq!(texts[1]["label"], "section_header");
        assert_eq!(texts[1]["text"], "");
        assert_eq!(texts[2]["text"], "Split");
        let cells = json["tables"][0]["data"]["table_cells"].as_array().unwrap();
        assert_eq!(cells[0]["text"], "rich head");
        assert_eq!(cells[0]["column_header"], true);
        assert_eq!(cells[1]["column_header"], true);
        assert_eq!(cells[2]["text"], "rich row");
        assert_eq!(cells[2]["row_header"], true);
        assert_eq!(cells[4]["text"], "rich section");
        assert_eq!(cells[4]["row_section"], true);
    }

    /// docling-core ≥ 2.93 renders a `<field_region>` and its `<field_item>`s
    /// to nothing (no `<!-- missing-text -->` placeholders); only each item's
    /// key and value survive, the marker is dropped.
    #[test]
    fn field_regions_render_their_keys_and_values_only() {
        let doc = r#"<doclang version="0.7"><text>Form:</text><field_region><field_item><marker>1</marker><key>Server</key><value>Quack</value></field_item></field_region><text>End</text></doclang>"#;
        assert_eq!(
            md(doc),
            "Form:

Server

Quack

End
"
        );
    }

    /// A `<content>` newline inside a rich cell's text item is a GFM hard
    /// break to docling-core's text serializer, and the table flatten then
    /// turns its newline into a space: three spaces in the cell, two between
    /// the cell's blocks (docling 2.129).
    #[test]
    fn rich_cell_line_breaks_flatten_like_docling_core() {
        let doc = r#"<doclang version="0.7"><table><ched/>A<nl/><fcel/><text><content>Rich cell
A nested table</content></text><table><fcel/>x<nl/></table><nl/></table></doclang>"#;
        assert!(
            md(doc).contains("| Rich cell   A nested table  x |"),
            "{}",
            md(doc)
        );
    }
}
