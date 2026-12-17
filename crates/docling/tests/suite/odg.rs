//! An OpenDocument drawing (Draw's `.odg`, its `.otg` template, flat `.fodg`
//! and the OpenOffice 1.x `.sxd` / `.std`) reads like a presentation: its
//! `<office:drawing>` holds the same `<draw:page>`s an `<office:presentation>`
//! does, so each page is a slide — its shapes' and frames' text, its
//! pictures. The drawings are built here, as LibreOffice Draw writes them.
use std::io::Write;

use docling::{DocumentConverter, InputFormat, SourceDocument};

const GRAPHICS: &str = "application/vnd.oasis.opendocument.graphics";

/// A 4 × 2 red PNG.
fn png() -> Vec<u8> {
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 2, image::Rgb([255, 0, 0])))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

/// Two pages: a flowchart box, a text frame and a picture on the first, a
/// group of shapes on the second.
const PAGES: &str = r#"<draw:page draw:name="page1" draw:master-page-name="Default">
    <draw:custom-shape draw:style-name="gr1" svg:width="6cm" svg:height="2cm" svg:x="2cm" svg:y="2cm"><text:p>Collect the samples</text:p><draw:enhanced-geometry draw:type="rectangle"/></draw:custom-shape>
    <draw:frame draw:style-name="gr2" svg:width="10cm" svg:height="1cm" svg:x="2cm" svg:y="5cm"><draw:text-box><text:p>Each sample is labelled before it leaves the room.</text:p></draw:text-box></draw:frame>
    <draw:frame svg:width="4cm" svg:height="2cm" svg:x="2cm" svg:y="7cm"><draw:image xlink:href="Pictures/1.png" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad" draw:mime-type="image/png"/></draw:frame>
  </draw:page>
  <draw:page draw:name="page2" draw:master-page-name="Default">
    <draw:g><draw:custom-shape svg:width="3cm" svg:height="2cm" svg:x="2cm" svg:y="2cm"><text:p>Analyse</text:p><draw:enhanced-geometry draw:type="ellipse"/></draw:custom-shape>
      <draw:custom-shape svg:width="3cm" svg:height="2cm" svg:x="7cm" svg:y="2cm"><text:p>Report</text:p><draw:enhanced-geometry draw:type="ellipse"/></draw:custom-shape></draw:g>
  </draw:page>"#;

const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink""#;

/// A packaged drawing whose `mimetype` is `mimetype`.
fn odg(mimetype: &str) -> Vec<u8> {
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content {NS} office:version="1.3"><office:body><office:drawing>{PAGES}</office:drawing></office:body></office:document-content>"#
    );
    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{mimetype}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="Pictures/1.png" manifest:media-type="image/png"/></manifest:manifest>"#
    );
    let parts: Vec<(&str, Vec<u8>)> = vec![
        ("mimetype", mimetype.as_bytes().to_vec()),
        ("content.xml", content.into_bytes()),
        ("Pictures/1.png", png()),
        ("META-INF/manifest.xml", manifest.into_bytes()),
    ];
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in parts {
        let options =
            zip::write::SimpleFileOptions::default().compression_method(if name == "mimetype" {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            });
        zip.start_file(name, options).unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn markdown(source: SourceDocument) -> String {
    DocumentConverter::new()
        .convert(source)
        .unwrap()
        .document
        .export_to_markdown()
}

/// What the presentation walk makes of [`PAGES`]: each page a slide — the
/// first shape's text its title (docling's `_is_slide_title_element`), the
/// page name standing in for a page without one.
const EXPECTED: &str = "# Collect the samples

Each sample is labelled before it leaves the room.

<!-- image -->

# page2

Analyse

Report";

#[test]
fn a_drawing_reads_page_by_page_like_a_presentation() {
    let source = SourceDocument::from_named_bytes("flow.odg", odg(GRAPHICS), None).unwrap();
    assert_eq!(source.format, InputFormat::Odp);
    assert_eq!(markdown(source).trim(), EXPECTED);
}

/// The JSON is the presentation's item tree: a `chapter` group per page.
#[test]
fn a_drawings_pages_are_the_json_trees_chapters() {
    let source = SourceDocument::from_named_bytes("flow.odg", odg(GRAPHICS), None).unwrap();
    let document = DocumentConverter::new().convert(source).unwrap().document;
    let json: serde_json::Value = serde_json::from_str(&document.export_to_json()).unwrap();
    let chapters: Vec<&str> = json["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["label"] == "chapter")
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(chapters, ["slide-0", "slide-1"], "{json}");
    assert_eq!(json["pictures"].as_array().unwrap().len(), 1, "{json}");
}

/// Without a name, the drawing is found by its media type or by the
/// package's `mimetype` part (a template's too).
#[test]
fn a_nameless_drawing_is_found_by_its_media_type_or_its_content() {
    let by_type = SourceDocument::from_named_bytes("-", odg(GRAPHICS), Some(GRAPHICS)).unwrap();
    assert_eq!(by_type.format, InputFormat::Odp);
    assert_eq!(markdown(by_type).trim(), EXPECTED);

    assert_eq!(InputFormat::detect(&odg(GRAPHICS)), Some(InputFormat::Odp));
    let template = odg("application/vnd.oasis.opendocument.graphics-template");
    assert_eq!(InputFormat::detect(&template), Some(InputFormat::Odp));
    let by_content = SourceDocument::from_named_bytes("-", template, None).unwrap();
    assert_eq!(markdown(by_content).trim(), EXPECTED);
}

/// A drawing's extensions: the document, its template, the flat file and
/// the OpenOffice 1.x pair.
#[test]
fn drawing_extensions_route_to_the_presentation_reader() {
    for ext in ["odg", "otg", "fodg", "sxd", "std", "ODG"] {
        assert_eq!(
            InputFormat::from_extension(ext),
            Some(InputFormat::Odp),
            "{ext}"
        );
    }
    assert_eq!(InputFormat::from_mime(GRAPHICS), Some(InputFormat::Odp));
}

/// A flat drawing (`.fodg`) is one uncompressed `<office:document>`.
#[test]
fn a_flat_drawing_reads_like_a_packaged_one() {
    let flat = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document {NS} office:version="1.3" office:mimetype="{GRAPHICS}"><office:body><office:drawing>{PAGES}</office:drawing></office:body></office:document>"#
    );
    let source = SourceDocument::from_named_bytes("flow.fodg", flat.into_bytes(), None).unwrap();
    // The picture's part is missing from a flat file, so no picture.
    assert_eq!(
        markdown(source).trim(),
        EXPECTED.replace("<!-- image -->\n\n", "")
    );
}

/// An OpenOffice 1.x drawing (`.sxd`): `<office:body>` holds the pages
/// directly, `office:class="drawing"` on the root.
#[test]
fn an_openoffice_1_drawing_reads_like_its_presentations() {
    let content = r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="http://openoffice.org/2000/office" xmlns:text="http://openoffice.org/2000/text" xmlns:draw="http://openoffice.org/2000/drawing" xmlns:svg="http://www.w3.org/2000/svg" office:class="drawing" office:version="1.0"><office:body>
      <draw:page draw:name="page1"><draw:text-box svg:x="2cm" svg:y="2cm" svg:width="8cm" svg:height="1cm"><text:p>Site plan</text:p></draw:text-box><draw:rect svg:x="2cm" svg:y="4cm" svg:width="4cm" svg:height="2cm"><text:p>Storage</text:p></draw:rect></draw:page>
    </office:body></office:document-content>"#;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, bytes) in [
        ("mimetype", "application/vnd.sun.xml.draw"),
        ("content.xml", content),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes.as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    let source = SourceDocument::from_named_bytes("plan.sxd", bytes, None).unwrap();
    assert_eq!(markdown(source).trim(), "# page1\n\nSite plan\n\nStorage");
}
