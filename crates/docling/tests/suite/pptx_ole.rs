//! An OLE object embedded in a slide (a Visio drawing, a ChemDraw
//! structure, an Excel sheet) is read as its preview picture. PowerPoint 2010
//! and later write the object twice in an `mc:AlternateContent`: a `v`
//! Choice whose preview lives in the slide's VML drawing, and a Fallback
//! whose `p:oleObj` holds the preview as a `p:pic`. The deck is built here,
//! as PowerPoint writes it.
use std::io::Write;

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::Node;

const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

/// A 4 × 2 red PNG.
fn png() -> Vec<u8> {
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 2, image::Rgb([255, 0, 0])))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn ole_frame(with_fallback_picture: bool) -> String {
    let ole = |pic: &str| {
        format!(
            r#"<p:oleObj name="Visio" r:id="rIdOle" imgW="381000" imgH="190500" progId="Visio.Drawing.15"><p:embed/>{pic}</p:oleObj>"#
        )
    };
    let pic = r#"<p:pic><p:nvPicPr><p:cNvPr id="0" name=""/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="rIdPreview"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="3810000" cy="1905000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr></p:pic>"#;
    let fallback = if with_fallback_picture {
        ole(pic)
    } else {
        ole("")
    };
    format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="4" name="Object 3"/><p:cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect="1"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="914400" y="914400"/><a:ext cx="3810000" cy="1905000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/presentationml/2006/ole"><mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><mc:Choice xmlns:v="urn:schemas-microsoft-com:vml" Requires="v">{}</mc:Choice><mc:Fallback>{fallback}</mc:Fallback></mc:AlternateContent></a:graphicData></a:graphic></p:graphicFrame>"#,
        ole(r#""#).replace("<p:oleObj ", r#"<p:oleObj spid="_x0000_s1026" "#)
    )
}

/// A one-slide deck whose slide holds `shapes`, with the preview picture and
/// the OLE object's part beside it.
fn deck(shapes: &str) -> Vec<u8> {
    let parts: Vec<(&str, Vec<u8>)> = vec![
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Default Extension="bin" ContentType="application/vnd.openxmlformats-officedocument.oleObject"/><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/><Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/></Types>"#.to_vec(),
        ),
        (
            "_rels/.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#).into_bytes(),
        ),
        (
            "ppt/presentation.xml",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><p:presentation xmlns:a="{A}" xmlns:r="{R}" xmlns:p="{P}"><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst><p:sldSz cx="9144000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#).into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/></Relationships>"#).into_bytes(),
        ),
        (
            "ppt/slides/slide1.xml",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><p:sld xmlns:a="{A}" xmlns:r="{R}" xmlns:p="{P}"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{shapes}</p:spTree></p:cSld></p:sld>"#).into_bytes(),
        ),
        (
            "ppt/slides/_rels/slide1.xml.rels",
            format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="{RELS}"><Relationship Id="rIdOle" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/oleObject" Target="../embeddings/oleObject1.bin"/><Relationship Id="rIdPreview" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/></Relationships>"#).into_bytes(),
        ),
        ("ppt/media/image1.png", png()),
        ("ppt/embeddings/oleObject1.bin", b"not a compound file".to_vec()),
    ];
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in parts {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn pictures(shapes: &str) -> Vec<(u32, u32)> {
    let source = SourceDocument::from_bytes("deck.pptx", InputFormat::Pptx, deck(shapes));
    let document = DocumentConverter::new().convert(source).unwrap().document;
    let mut found = Vec::new();
    collect(document.nodes(), &mut found);
    found
}

fn collect(nodes: &[Node], found: &mut Vec<(u32, u32)>) {
    for node in nodes {
        match node {
            Node::Picture { image, .. } => {
                found.push(image.as_ref().map_or((0, 0), |i| (i.width, i.height)));
            }
            Node::Located { inner, .. } | Node::Prov { inner, .. } => {
                collect(std::slice::from_ref(inner), found);
            }
            Node::Group { children, .. } => collect(children, found),
            _ => {}
        }
    }
}

#[test]
fn an_ole_objects_preview_is_its_picture() {
    assert_eq!(pictures(&ole_frame(true)), [(4, 2)]);
}

#[test]
fn an_ole_object_without_a_preview_picture_adds_nothing() {
    assert!(pictures(&ole_frame(false)).is_empty());
}
