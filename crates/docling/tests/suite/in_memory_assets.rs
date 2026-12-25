//! In-memory sibling assets (#1276): an in-memory Markdown / HTML source
//! resolves `media/diagram.png` from bytes the caller supplied with
//! [`SourceDocument::with_asset`] — no temp files, no filesystem, no network
//! — within the converter's image limits. The key/reference normalization is
//! unit-tested in `source_assets.rs`; this is the issue's acceptance list
//! end to end through [`DocumentConverter`].

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::{ImageMode, Node};

/// A 1×1 PNG, encoded in memory.
fn tiny_png() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(1, 1, image::Rgb([200, 10, 10]));
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn markdown(text: &str) -> SourceDocument {
    SourceDocument::from_bytes("notes.md", InputFormat::Md, text.as_bytes().to_vec())
}

/// `(width, height)` of each flat picture node's image, `None` for a
/// placeholder.
fn pictures(doc: &docling_core::DoclingDocument) -> Vec<Option<(u32, u32)>> {
    doc.nodes()
        .iter()
        .filter_map(|n| match n {
            Node::Picture { image, .. } => Some(image.as_ref().map(|i| (i.width, i.height))),
            _ => None,
        })
        .collect()
}

/// Whether each JSON picture carries an `image` with a `data:` URI.
fn json_has_image(doc: &docling_core::DoclingDocument) -> Vec<bool> {
    let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    json["pictures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            p["image"]["uri"]
                .as_str()
                .is_some_and(|u| u.starts_with("data:image/png;base64,"))
        })
        .collect()
}

/// The issue's repro: Markdown and its image in memory, the image becomes a
/// normal picture whose bytes reach the image-aware exports — under the
/// default `image_sources=none`, since supplying the asset is the opt-in.
#[test]
fn markdown_resolves_a_supplied_asset() {
    let png = tiny_png();
    let source = markdown("# Doc\n\n![diagram](media/diagram.png)\n")
        .with_asset("media/diagram.png", png.clone())
        .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    assert_eq!(pictures(&doc), [Some((1, 1))]);
    assert_eq!(json_has_image(&doc), [true]);
    // The referenced-image export hands back the very bytes supplied.
    let (md, artifacts) = doc.export_to_markdown_with_images(ImageMode::Referenced, "artifacts");
    assert_eq!(artifacts.len(), 1, "{md}");
    assert_eq!(artifacts[0].1, png);
    let (md, _) = doc.export_to_markdown_with_images(ImageMode::Embedded, "artifacts");
    assert!(md.contains("data:image/png;base64,"), "{md}");
}

/// `./`, percent escapes and a query all name the same asset, as they name
/// the same file under `image_sources=local`; HTML shares the resolver.
#[test]
fn reference_spellings_and_html_resolve_too() {
    let source = markdown(
        "![a](./media/my%20diagram.png)\n\n![b](media/my%20diagram.png?v=2#top)\n\n\
         ![c](<media/my diagram.png>)\n",
    )
    .with_assets([("media/my diagram.png", tiny_png())])
    .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    assert_eq!(pictures(&doc), [Some((1, 1)); 3]);

    let html = SourceDocument::from_bytes(
        "page.html",
        InputFormat::Html,
        br#"<html><body><img src="media/diagram.png" alt="d"></body></html>"#.to_vec(),
    )
    .with_asset("media/diagram.png", tiny_png())
    .unwrap();
    let doc = DocumentConverter::new().convert(html).unwrap().document;
    assert_eq!(pictures(&doc), [Some((1, 1))]);
}

/// A reference no supplied asset matches stays a placeholder, as it always
/// did — never an error.
#[test]
fn a_missing_asset_is_a_placeholder() {
    let source = markdown("![one](media/diagram.png)\n\n![two](media/missing.png)\n")
        .with_asset("media/diagram.png", tiny_png())
        .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    assert_eq!(pictures(&doc), [Some((1, 1)), None]);
    assert_eq!(json_has_image(&doc), [true, false]);
}

/// A key that leaves the document root, is absolute, or is ambiguous is
/// refused when supplied; a `..` reference never reaches a supplied asset.
#[test]
fn traversal_and_ambiguous_paths_are_refused() {
    for bad in [
        "../diagram.png",
        "media/../../etc/passwd",
        "/etc/passwd",
        "C:\\diagram.png",
        "file:diagram.png",
        "media//diagram.png",
    ] {
        let err = markdown("x").with_asset(bad, tiny_png()).unwrap_err();
        assert_eq!(err.path, bad);
        // It travels on a `ConversionError`'s source chain too.
        let conv: docling::ConversionError = err.into();
        assert!(conv.to_string().contains("asset"), "{conv}");
    }
    let dup = markdown("x")
        .with_assets([("a.png", tiny_png()), ("./a.png", tiny_png())])
        .unwrap_err();
    assert!(dup.reason.contains("ambiguous"), "{dup}");

    let source = markdown("![up](../media/diagram.png)\n\n![abs](/media/diagram.png)\n")
        .with_asset("media/diagram.png", tiny_png())
        .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    assert_eq!(pictures(&doc), [None, None]);
}

/// The converter's image limits apply to supplied assets: one over
/// `max_image_bytes` stays a placeholder, the conversion succeeds.
#[test]
fn an_asset_over_the_image_budget_is_skipped() {
    let png = tiny_png();
    let source = markdown("![big](media/diagram.png)\n")
        .with_asset("media/diagram.png", png.clone())
        .unwrap();
    let doc = DocumentConverter::new()
        .max_image_bytes(png.len() as u64 - 1)
        .convert(source)
        .unwrap()
        .document;
    assert_eq!(pictures(&doc), [None]);
    assert_eq!(json_has_image(&doc), [false]);

    // Exactly at the limit it resolves.
    let source = markdown("![big](media/diagram.png)\n")
        .with_asset("media/diagram.png", png.clone())
        .unwrap();
    let doc = DocumentConverter::new()
        .max_image_bytes(png.len() as u64)
        .convert(source)
        .unwrap()
        .document;
    assert_eq!(pictures(&doc), [Some((1, 1))]);
}

/// Without supplied assets an in-memory source behaves exactly as before:
/// nothing resolves under the default tier.
#[test]
fn no_assets_keeps_the_default_path() {
    let doc = DocumentConverter::new()
        .convert(markdown("![d](media/diagram.png)\n"))
        .unwrap()
        .document;
    assert_eq!(pictures(&doc), [None]);
}

const MIXED: &str = "![standalone](media/logo.png)\n\n\
                     before ![inline](media/logo.png) after\n\n\
                     | image |\n|---|\n| ![table](media/logo.png) |\n";

/// The pictures of the flat nodes, a table's rich cells included.
fn all_pictures(nodes: &[Node], out: &mut Vec<Option<(u32, u32)>>) {
    for n in nodes {
        match n {
            Node::Picture { image, .. } => out.push(image.as_ref().map(|i| (i.width, i.height))),
            Node::Group { children, .. } => all_pictures(children, out),
            Node::Table(t) => {
                for cell in t.cell_blocks.iter().flatten().flatten() {
                    all_pictures(cell, out);
                }
            }
            _ => {}
        }
    }
}

/// #1346: an image inside a sentence and one in a table cell resolve the
/// supplied asset too, not only a paragraph's lone image. The sentence keeps
/// the alt text where the image stood and the picture follows it; the cell
/// becomes a rich cell holding the picture — so the Typst export references
/// all three images and prints no escaped `![…](…)` source.
#[test]
fn inline_and_table_cell_images_resolve_a_supplied_asset() {
    let source = markdown(MIXED)
        .with_asset("media/logo.png", tiny_png())
        .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    let mut pics = Vec::new();
    all_pictures(doc.nodes(), &mut pics);
    assert_eq!(pics, [Some((1, 1)); 3]);

    let md = doc.export_to_markdown();
    assert!(md.contains("before inline after\n\n<!-- image -->"), "{md}");
    assert!(!md.contains("!["), "{md}");
    assert!(md.contains("| <!-- image --> |"), "{md}");

    let (typst, assets) = doc.export_to_typst_with(&docling_core::typst::TypstExportOptions {
        image_mode: ImageMode::Referenced,
        artifacts_dir: "media".into(),
    });
    assert_eq!(typst.matches("#image(").count(), 3, "{typst}");
    assert!(!assets.is_empty(), "{typst}");
    assert!(!typst.contains(r"!\["), "{typst}");
    assert!(!typst.contains("<!-- image -->"), "{typst}");
    // The JSON item tree (docling's inline group / `RichTableCell`) carries
    // the bytes on all three pictures as well.
    assert_eq!(json_has_image(&doc), [true; 3]);
}

/// Without the asset (or with `image_sources=none` and nothing supplied) the
/// same pictures are placeholders — the structure, not the bytes, changed.
#[test]
fn inline_and_table_cell_images_without_an_asset_are_placeholders() {
    let doc = DocumentConverter::new()
        .convert(markdown(MIXED))
        .unwrap()
        .document;
    let mut pics = Vec::new();
    all_pictures(doc.nodes(), &mut pics);
    assert_eq!(pics, [None; 3]);
    let source = markdown(MIXED)
        .with_asset("media/other.png", tiny_png())
        .unwrap();
    let doc = DocumentConverter::new().convert(source).unwrap().document;
    let mut pics = Vec::new();
    all_pictures(doc.nodes(), &mut pics);
    assert_eq!(pics, [None; 3]);
}
