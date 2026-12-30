//! #1610: a picture in a DOCX or ODT table cell is written with the image
//! mode, as docling writes it (`| Text and picture  ![Image](data:…) |`) —
//! the rich cell's text held a literal `<!-- image -->` whatever the mode.

use std::path::{Path, PathBuf};

use docling::{DocumentConverter, ImageMode, SourceDocument};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data")
        .join(rel)
}

fn row_with<'a>(md: &'a str, label: &str) -> &'a str {
    md.lines()
        .find(|l| l.starts_with('|') && l.contains(label))
        .unwrap_or_else(|| panic!("no table row {label:?} in\n{md}"))
}

#[test]
fn a_table_cell_picture_follows_the_image_mode() {
    for rel in [
        "docx/sources/docx_rich_cells.docx",
        "odf/sources/text_document_03.odt",
    ] {
        let source = SourceDocument::from_file(fixture(rel)).expect("fixture");
        let doc = DocumentConverter::new()
            .convert(source)
            .expect("convert")
            .document;

        // The default stays docling's placeholder.
        let md = doc.export_to_markdown();
        assert!(
            row_with(&md, "Text and picture").contains("Text and picture  <!-- image -->"),
            "{rel}"
        );

        let (md, _) = doc.export_to_markdown_with_images(ImageMode::Embedded, "a");
        let row = row_with(&md, "Text and picture");
        assert!(
            row.contains("Text and picture  ![Image](data:image/png;base64,"),
            "{rel}: {row}"
        );
        assert!(!row.contains("<!-- image -->"), "{rel}: {row}");

        let (md, artifacts) = doc.export_to_markdown_with_images(ImageMode::Referenced, "a");
        let row = row_with(&md, "Text and picture");
        assert!(row.contains("![Image](a/image_"), "{rel}: {row}");
        let cited = md.matches("![Image](a/image_").count();
        assert_eq!(
            cited,
            artifacts.len(),
            "{rel}: every image line has its file"
        );
    }
}
