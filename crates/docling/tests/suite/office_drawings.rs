//! #1382: the drawings of a slide — a group of shapes, the shapes connectors
//! join, a SmartArt graphic — drawn to SVG pictures under
//! `render_drawings`, and a Word document's SmartArt graphic drawn from the
//! shapes Word caches for it. The packages are built here, as PowerPoint and
//! Word write them.
use std::io::Write;

use docling::{DiagramFormat, DocumentConverter, InputFormat, SourceDocument};
use docling_core::{DoclingDocument, Node};

const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const DGM: &str = "http://schemas.openxmlformats.org/drawingml/2006/diagram";
const DSP: &str = "http://schemas.microsoft.com/office/drawing/2008/diagram";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const DIAGRAM_REL: &str = "http://schemas.microsoft.com/office/2007/relationships/diagramDrawing";

fn zip(parts: &[(&str, String)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, xml) in parts {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// A labelled box on a slide, at `(x, y)` inches.
fn slide_box(id: u32, x: f64, y: f64, text: &str) -> String {
    let emu = |inches: f64| (inches * 914_400.0) as i64;
    format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="{text}"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="{}" y="{}"/><a:ext cx="914400" cy="457200"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></p:spPr><p:txBody><a:bodyPr anchor="ctr"/><a:lstStyle/><a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="en-US"/><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp>"#,
        emu(x),
        emu(y)
    )
}

/// A connector from shape `from` to shape `to`, its arrow at `to`.
fn connector(id: u32, from: u32, to: u32) -> String {
    format!(
        r#"<p:cxnSp><p:nvCxnSpPr><p:cNvPr id="{id}" name="Connector {id}"/><p:cNvCxnSpPr><a:stCxn id="{from}" idx="3"/><a:endCxn id="{to}" idx="1"/></p:cNvCxnSpPr><p:nvPr/></p:nvCxnSpPr><p:spPr><a:xfrm><a:off x="1828800" y="3429000"/><a:ext cx="914400" cy="0"/></a:xfrm><a:prstGeom prst="straightConnector1"><a:avLst/></a:prstGeom><a:ln w="12700"><a:solidFill><a:srgbClr val="000000"/></a:solidFill><a:tailEnd type="triangle"/></a:ln></p:spPr></p:cxnSp>"#
    )
}

/// The drawing Office caches for a SmartArt graphic: two chevrons.
fn smart_art_drawing() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><dsp:drawing xmlns:dsp="{DSP}" xmlns:a="{A}"><dsp:spTree><dsp:nvGrpSpPr><dsp:cNvPr id="0" name=""/><dsp:cNvGrpSpPr/></dsp:nvGrpSpPr><dsp:grpSpPr/>{}{}</dsp:spTree></dsp:drawing>"#,
        chevron(0, "Plan"),
        chevron(914_400, "Do")
    )
}

fn chevron(x: i64, text: &str) -> String {
    format!(
        r#"<dsp:sp modelId="{{{text}}}"><dsp:nvSpPr><dsp:cNvPr id="0" name=""/><dsp:cNvSpPr/></dsp:nvSpPr><dsp:spPr><a:xfrm><a:off x="{x}" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm><a:prstGeom prst="chevron"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="5B9BD5"/></a:solidFill></dsp:spPr><dsp:txBody><a:bodyPr anchor="ctr"/><a:p><a:pPr algn="ctr"/><a:r><a:rPr sz="1200"/><a:t>{text}</a:t></a:r></a:p></dsp:txBody></dsp:sp>"#
    )
}

/// A SmartArt graphic's data part, naming its cached drawing's
/// relationship as Office does.
fn smart_art_data(drawing_rel: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><dgm:dataModel xmlns:dgm="{DGM}" xmlns:a="{A}"><dgm:ptLst><dgm:pt modelId="{{0}}" type="doc"><dgm:prSet/><dgm:spPr/></dgm:pt></dgm:ptLst><dgm:extLst><a:ext uri="http://schemas.microsoft.com/office/drawing/2008/diagram"><dsp:dataModelExt xmlns:dsp="{DSP}" relId="{drawing_rel}" minVer="http://schemas.openxmlformats.org/drawingml/2006/diagram"/></a:ext></dgm:extLst></dgm:dataModel>"#
    )
}

/// The SmartArt graphic's relationships from its host part.
fn smart_art_rels(dir: &str) -> String {
    format!(
        r#"<Relationship Id="rIdDm" Type="{REL}/diagramData" Target="{dir}diagrams/data1.xml"/><Relationship Id="rIdLo" Type="{REL}/diagramLayout" Target="{dir}diagrams/layout1.xml"/><Relationship Id="rIdDd" Type="{DIAGRAM_REL}" Target="{dir}diagrams/drawing1.xml"/>"#
    )
}

/// A one-slide deck: a group of two boxes, two boxes a connector joins, a
/// lone box, and a SmartArt graphic, top to bottom.
fn deck() -> Vec<u8> {
    let group = format!(
        r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr id="10" name="Group" descr="Two boxes"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="2743200" cy="457200"/><a:chOff x="914400" y="914400"/><a:chExt cx="2743200" cy="457200"/></a:xfrm></p:grpSpPr>{}{}</p:grpSp>"#,
        slide_box(11, 1.0, 1.0, "Left"),
        slide_box(12, 3.0, 1.0, "Right")
    );
    let joined = format!(
        "{}{}{}",
        slide_box(20, 1.0, 3.5, "Start"),
        slide_box(21, 3.0, 3.5, "Finish"),
        connector(22, 20, 21)
    );
    let lone = slide_box(30, 1.0, 5.0, "Alone");
    let smart_art = format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="40" name="Diagram"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="914400" y="5943600"/><a:ext cx="1828800" cy="914400"/></p:xfrm><a:graphic><a:graphicData uri="{DGM}"><dgm:relIds xmlns:dgm="{DGM}" r:dm="rIdDm" r:lo="rIdLo" r:qs="rIdQs" r:cs="rIdCs"/></a:graphicData></a:graphic></p:graphicFrame>"#
    );
    let theme = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><a:theme xmlns:a="{A}" name="Office"><a:themeElements><a:clrScheme name="Office"><a:dk1><a:srgbClr val="000000"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1><a:accent1><a:srgbClr val="ED7D31"/></a:accent1></a:clrScheme></a:themeElements></a:theme>"#
    );
    zip(&[
        (
            "[Content_Types].xml",
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/><Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/></Types>"#.to_string(),
        ),
        (
            "_rels/.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#),
        ),
        (
            "ppt/presentation.xml",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><p:presentation xmlns:a="{A}" xmlns:r="{R}" xmlns:p="{P}"><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst><p:sldSz cx="9144000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/><p:defaultTextStyle><a:lvl1pPr><a:defRPr sz="1400"/></a:lvl1pPr></p:defaultTextStyle></p:presentation>"#),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rId2" Type="{REL}/slide" Target="slides/slide1.xml"/><Relationship Id="rId3" Type="{REL}/theme" Target="theme/theme1.xml"/></Relationships>"#),
        ),
        ("ppt/theme/theme1.xml", theme),
        (
            "ppt/slides/slide1.xml",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><p:sld xmlns:a="{A}" xmlns:r="{R}" xmlns:p="{P}"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{group}{joined}{lone}{smart_art}</p:spTree></p:cSld></p:sld>"#),
        ),
        (
            "ppt/slides/_rels/slide1.xml.rels",
            format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}">{}</Relationships>"#,
                smart_art_rels("../")
            ),
        ),
        ("ppt/diagrams/data1.xml", smart_art_data("rIdDd")),
        ("ppt/diagrams/drawing1.xml", smart_art_drawing()),
    ])
}

fn convert(
    name: &str,
    format: InputFormat,
    bytes: Vec<u8>,
    converter: DocumentConverter,
) -> DoclingDocument {
    converter
        .convert(SourceDocument::from_bytes(name, format, bytes))
        .unwrap()
        .document
}

/// What the document holds, in order: `svg WxH`, `code:<language>`, a
/// payload-less `picture`, or the text of a text item.
fn outline(nodes: &[Node], out: &mut Vec<String>) {
    for node in nodes {
        match node {
            Node::Picture { image, .. } => out.push(match image {
                Some(i) if i.mimetype == "image/svg+xml" => format!("svg {}x{}", i.width, i.height),
                _ => "picture".into(),
            }),
            Node::Code { language, .. } => {
                out.push(format!("code:{}", language.as_deref().unwrap_or("")));
            }
            Node::Paragraph { text } | Node::Heading { text, .. } => out.push(text.clone()),
            Node::Located { inner, .. } | Node::Prov { inner, .. } => {
                outline(std::slice::from_ref(inner), out);
            }
            Node::Group { children, .. } => outline(children, out),
            _ => {}
        }
    }
}

/// The SVG payloads and the code items' texts, in order.
fn payloads(nodes: &[Node], svgs: &mut Vec<String>, code: &mut Vec<String>) {
    for node in nodes {
        match node {
            Node::Picture { image: Some(i), .. } if i.mimetype == "image/svg+xml" => {
                svgs.push(String::from_utf8(i.data.clone()).unwrap());
            }
            Node::Code { text, .. } => code.push(text.clone()),
            Node::Located { inner, .. } | Node::Prov { inner, .. } => {
                payloads(std::slice::from_ref(inner), svgs, code);
            }
            Node::Group { children, .. } => payloads(children, svgs, code),
            _ => {}
        }
    }
}

fn items(document: &DoclingDocument) -> Vec<String> {
    let mut out = Vec::new();
    outline(document.nodes(), &mut out);
    out
}

/// By default a deck reads as docling reads it: the shapes' texts, no
/// picture, the SmartArt graphic left out.
#[test]
fn a_decks_drawings_are_texts_by_default() {
    let document = convert(
        "deck.pptx",
        InputFormat::Pptx,
        deck(),
        DocumentConverter::new(),
    );
    assert_eq!(
        items(&document),
        ["Left", "Right", "Start", "Finish", "Alone"]
    );
}

/// `render_drawings`: the group, the joined boxes and the SmartArt graphic
/// are each a picture before their texts — the joined boxes followed by
/// their flowchart — and the lone box stays text.
#[test]
fn render_drawings_draws_each_drawing() {
    let document = convert(
        "deck.pptx",
        InputFormat::Pptx,
        deck(),
        DocumentConverter::new().render_drawings(true),
    );
    assert_eq!(
        items(&document),
        [
            "svg 288x48",
            "Left",
            "Right",
            "svg 288x48",
            "code:mermaid",
            "Start",
            "Finish",
            "Alone",
            "svg 192x96",
        ]
    );
    let mut svgs = Vec::new();
    let mut code = Vec::new();
    payloads(document.nodes(), &mut svgs, &mut code);
    assert_eq!(svgs.len(), 3);
    // The theme's accent colour, the deck's 14 pt default text size.
    assert!(svgs[0].contains(r##"fill="#ED7D31""##), "{}", svgs[0]);
    assert!(svgs[0].contains(r#"font-size="18.67""#), "{}", svgs[0]);
    assert!(svgs[2].contains(">Plan</text>") && svgs[2].contains(">Do</text>"));
    assert_eq!(
        code,
        ["flowchart TD\n  Start[\"Start\"] --> Finish[\"Finish\"]"]
    );
    // The JSON carries the pictures, the group's alt text and the code item.
    let json: serde_json::Value = serde_json::from_str(&document.export_to_json()).unwrap();
    let pictures = json["pictures"].as_array().unwrap();
    assert_eq!(pictures.len(), 3);
    assert!(pictures[0]["image"]["uri"]
        .as_str()
        .unwrap()
        .starts_with("data:image/svg+xml;base64,"));
    assert!(document.export_to_json().contains("Two boxes"));
    assert_eq!(
        json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["label"] == "code")
            .count(),
        1
    );
}

/// `extract_diagrams=none` keeps the pictures without the flowchart.
#[test]
fn render_drawings_without_diagrams() {
    let document = convert(
        "deck.pptx",
        InputFormat::Pptx,
        deck(),
        DocumentConverter::new()
            .render_drawings(true)
            .extract_diagrams(DiagramFormat::None),
    );
    assert!(!items(&document).iter().any(|i| i.starts_with("code:")));
    assert_eq!(
        items(&document)
            .iter()
            .filter(|i| i.starts_with("svg"))
            .count(),
        3
    );
}

/// #1411: a SmartArt graphic without a cached drawing is its text, the same
/// with and without `render_drawings`; the one beside it that has a drawing
/// is that picture under `render_drawings`, never its text too, and lends
/// the drawing to no other graphic. (`regression` pins the default output.)
#[test]
fn a_smart_art_graphic_without_a_drawing_is_its_text() {
    let deck = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/pptx/sources/smartart_no_drawing.pptx");
    let markdown = |render: bool| {
        DocumentConverter::new()
            .render_drawings(render)
            .convert(SourceDocument::from_file(&deck).unwrap())
            .unwrap()
            .document
            .export_to_markdown()
    };
    let default = markdown(false);
    assert!(default.contains("- Undrawn"), "{default}");
    assert!(!default.contains("Drawn by Office"), "{default}");
    let rendered = markdown(true);
    assert_eq!(rendered.matches("<!-- image -->").count(), 1, "{rendered}");
    assert_eq!(rendered.replace("<!-- image -->\n\n", ""), default);
}

/// A Word document whose one paragraph holds a SmartArt graphic.
fn word_smart_art(with_drawing: bool) -> Vec<u8> {
    const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    const WP: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
    let mut parts = vec![
        (
            "[Content_Types].xml",
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_string(),
        ),
        (
            "_rels/.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="word/document.xml"/></Relationships>"#),
        ),
        (
            "word/document.xml",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="{W}" xmlns:wp="{WP}" xmlns:a="{A}" xmlns:r="{R}"><w:body><w:p><w:r><w:t>Before</w:t></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="1828800" cy="914400"/><wp:docPr id="1" name="Diagram 1"/><a:graphic><a:graphicData uri="{DGM}"><dgm:relIds xmlns:dgm="{DGM}" r:dm="rIdDm" r:lo="rIdLo" r:qs="rIdQs" r:cs="rIdCs"/></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#),
        ),
        (
            "word/_rels/document.xml.rels",
            format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}">{}</Relationships>"#,
                smart_art_rels("")
            ),
        ),
        ("word/diagrams/data1.xml", smart_art_data("rIdDd")),
    ];
    if with_drawing {
        parts.push(("word/diagrams/drawing1.xml", smart_art_drawing()));
    }
    zip(&parts)
}

/// A Word SmartArt graphic's picture is drawn from the shapes Word cached
/// for it, whatever `render_drawings` says; without them it stays the
/// payload-less picture docling has.
#[test]
fn a_word_smart_art_graphic_is_drawn() {
    let document = convert(
        "smartart.docx",
        InputFormat::Docx,
        word_smart_art(true),
        DocumentConverter::new(),
    );
    assert_eq!(items(&document), ["Before", "svg 192x96"]);
    let json: serde_json::Value = serde_json::from_str(&document.export_to_json()).unwrap();
    assert!(json["pictures"][0]["image"]["uri"]
        .as_str()
        .unwrap()
        .starts_with("data:image/svg+xml;base64,"));
    let document = convert(
        "smartart.docx",
        InputFormat::Docx,
        word_smart_art(false),
        DocumentConverter::new(),
    );
    assert_eq!(items(&document), ["Before", "picture"]);
}
