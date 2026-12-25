//! #1382: an OpenDocument file's drawings — a `draw:g` group, shapes that
//! `draw:connector`s join — drawn to SVG pictures under `render_drawings`,
//! in a presentation, a text document and a spreadsheet. The packages are
//! built here, as LibreOffice writes them.
use std::io::Write;

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::{DoclingDocument, Node};

const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0""#;

const STYLES: &str = r##"<office:automatic-styles><style:style style:name="gr1" style:family="graphic"><style:graphic-properties draw:fill="solid" draw:fill-color="#ed7d31"/></style:style><style:style style:name="gr2" style:family="graphic"><style:graphic-properties svg:stroke-color="#000000" draw:marker-end="Arrow"/></style:style></office:automatic-styles>"##;

/// Two shapes and the connector that joins them, at `y` inches.
fn flowchart(y: f64, anchor: &str) -> String {
    format!(
        r#"<draw:custom-shape draw:style-name="gr1" draw:name="Start" draw:id="s1" {anchor} svg:x="1in" svg:y="{y}in" svg:width="1in" svg:height="0.5in"><text:p>Start</text:p><draw:enhanced-geometry draw:type="flowchart-process"/></draw:custom-shape><draw:custom-shape draw:style-name="gr1" draw:name="Finish" draw:id="s2" {anchor} svg:x="3in" svg:y="{y}in" svg:width="1in" svg:height="0.5in"><text:p>Finish</text:p><draw:enhanced-geometry draw:type="diamond"/></draw:custom-shape><draw:connector draw:style-name="gr2" draw:type="line" draw:start-shape="s1" draw:end-shape="s2" {anchor} svg:x1="2in" svg:y1="{}in" svg:x2="3in" svg:y2="{}in"/>"#,
        y + 0.25,
        y + 0.25
    )
}

/// A group of a rectangle and an ellipse, at `y` inches.
fn group(y: f64, anchor: &str) -> String {
    format!(
        r#"<draw:g {anchor}><draw:rect svg:x="1in" svg:y="{y}in" svg:width="1in" svg:height="1in"><text:p>Box</text:p></draw:rect><draw:ellipse svg:x="3in" svg:y="{y}in" svg:width="1in" svg:height="1in"/></draw:g>"#
    )
}

fn package(mimetype: &str, body: &str) -> Vec<u8> {
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content {NS} office:version="1.3">{STYLES}<office:body>{body}</office:body></office:document-content>"#
    );
    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{mimetype}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#
    );
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in [
        ("mimetype", mimetype.to_string()),
        ("content.xml", content),
        ("META-INF/manifest.xml", manifest),
    ] {
        zip.start_file(name, stored).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn convert(name: &str, format: InputFormat, bytes: Vec<u8>, render: bool) -> DoclingDocument {
    DocumentConverter::new()
        .render_drawings(render)
        .convert(SourceDocument::from_bytes(name, format, bytes))
        .unwrap()
        .document
}

/// What the document holds, in order: `svg WxH`, `code:<language>`,
/// `table`, or the text of a text item.
fn outline(nodes: &[Node], out: &mut Vec<String>) {
    for node in nodes {
        match node {
            Node::Picture { image, .. } => out.push(match image {
                Some(i) if i.mimetype == "image/svg+xml" => {
                    format!("svg {}x{}", i.width, i.height)
                }
                _ => "picture".into(),
            }),
            Node::Code { language, text, .. } => {
                out.push(format!("code:{}", language.as_deref().unwrap_or("")));
                out.push(text.clone());
            }
            Node::Table(_) => out.push("table".into()),
            Node::Paragraph { text } | Node::Heading { text, .. } => out.push(text.clone()),
            Node::InlineGroup { .. } => out.push("inline".into()),
            Node::Located { inner, .. } | Node::Prov { inner, .. } => {
                outline(std::slice::from_ref(inner), out);
            }
            Node::Group { children, .. } => outline(children, out),
            _ => {}
        }
    }
}

fn items(document: &DoclingDocument) -> Vec<String> {
    let mut out = Vec::new();
    outline(document.nodes(), &mut out);
    out
}

/// The JSON's pictures and code items.
fn json_counts(document: &DoclingDocument) -> (usize, usize) {
    let json: serde_json::Value = serde_json::from_str(&document.export_to_json()).unwrap();
    let svg = json["pictures"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| {
            p["image"]["uri"]
                .as_str()
                .is_some_and(|u| u.starts_with("data:image/svg+xml;base64,"))
        })
        .count();
    let code = json["texts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["label"] == "code")
        .count();
    (svg, code)
}

const FLOW: &str = "flowchart TD\n  Start[\"Start\"] --> Finish[\"Finish\"]";

fn presentation() -> Vec<u8> {
    package(
        "application/vnd.oasis.opendocument.presentation",
        &format!(
            r#"<office:presentation><draw:page draw:name="One"><draw:frame presentation:class="title" svg:x="1in" svg:y="0in" svg:width="6in" svg:height="0.5in"><draw:text-box><text:p>Flow</text:p></draw:text-box></draw:frame>{}{}</draw:page></office:presentation>"#,
            flowchart(1.0, ""),
            group(3.0, "")
        ),
    )
}

/// A slide: off, its shapes' texts; on, each drawing's picture before its
/// texts, the flowchart after the joined shapes' picture.
#[test]
fn a_slides_drawings_are_pictures() {
    let off = convert("deck.odp", InputFormat::Odp, presentation(), false);
    assert_eq!(items(&off), ["Flow", "Start", "Finish", "Box"]);
    assert_eq!(json_counts(&off), (0, 0));
    let on = convert("deck.odp", InputFormat::Odp, presentation(), true);
    assert_eq!(
        items(&on),
        [
            "Flow",
            "svg 288x48",
            "code:mermaid",
            FLOW,
            "Start",
            "Finish",
            "svg 288x96",
            "Box"
        ]
    );
    assert_eq!(json_counts(&on), (2, 1));
}

/// A text document: a paragraph's drawing after its pictures, before its
/// text; a page-anchored group among the body's blocks.
#[test]
fn a_text_documents_drawings_are_pictures() {
    let body = format!(
        r#"<office:text>{}<text:p>Intro{}</text:p><text:p>End</text:p></office:text>"#,
        group(4.0, r#"text:anchor-type="page""#),
        flowchart(1.0, r#"text:anchor-type="paragraph""#)
    );
    let bytes = package("application/vnd.oasis.opendocument.text", &body);
    let off = convert("doc.odt", InputFormat::Odt, bytes.clone(), false);
    assert!(!items(&off).iter().any(|i| i.starts_with("svg")));
    let on = convert("doc.odt", InputFormat::Odt, bytes, true);
    let on_items = items(&on);
    let at = |item: &str| on_items.iter().position(|i| i == item);
    assert_eq!(at("svg 288x96"), Some(0), "{on_items:?}");
    let flow = at("svg 288x48").expect("the paragraph's drawing");
    assert_eq!(on_items[flow + 1], "code:mermaid");
    assert_eq!(on_items[flow + 2], FLOW);
    assert!(
        on_items[flow + 3].starts_with("Intro"),
        "the paragraph's text follows: {on_items:?}"
    );
    assert_eq!(json_counts(&on), (2, 1));
}

/// A spreadsheet: a sheet's drawings after its tables.
#[test]
fn a_sheets_drawings_are_pictures() {
    let body = format!(
        r#"<office:spreadsheet><table:table table:name="Sheet1"><table:shapes>{}</table:shapes><table:table-column/><table:table-row><table:table-cell office:value-type="string"><text:p>Cell</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet>"#,
        group(1.0, r#"table:end-cell-address="Sheet1.B2""#)
    );
    let bytes = package("application/vnd.oasis.opendocument.spreadsheet", &body);
    let off = convert("book.ods", InputFormat::Ods, bytes.clone(), false);
    assert_eq!(items(&off), ["table"]);
    let on = convert("book.ods", InputFormat::Ods, bytes, true);
    assert_eq!(items(&on), ["table", "svg 288x96"]);
    assert_eq!(json_counts(&on), (1, 0));
}
