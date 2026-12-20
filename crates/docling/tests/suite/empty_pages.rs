//! #1405: a page that produced no text is reported — `ConversionResult::pages`
//! / `empty_pages()` and the streamed Markdown's `pages()` — and, asked with
//! `fail_on_empty_pages`, makes the conversion a `partial_success`. Text-layer
//! path, so no models are needed: page 2 of the fixture has no text layer.

use docling::{
    ConversionStatus, DocumentConverter, InputFormat, PageRoute, SourceDocument, TextLayerOnly,
};

/// A three-page PDF: text, a blank page, text.
fn pdf() -> Vec<u8> {
    let content = |text: &str| {
        let body = format!("BT /F1 12 Tf 20 100 Td ({text}) Tj ET\n");
        format!("<< /Length {} >>\nstream\n{body}endstream", body.len()).into_bytes()
    };
    let page = |contents: u32| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {contents} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>"
        )
        .into_bytes()
    };
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [4 0 R 5 0 R 6 0 R] /Count 3 >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        page(7),
        page(8),
        page(9),
        content("First page text"),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        content("Third page text"),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

fn source() -> SourceDocument {
    SourceDocument::from_bytes("blank.pdf", InputFormat::Pdf, pdf())
}

fn convert(converter: DocumentConverter) -> docling::ConversionResult {
    converter
        .text_layer_only(TextLayerOnly::On)
        .convert(source())
        .expect("conversion")
}

#[test]
fn an_empty_page_is_reported_and_the_status_stays_success() {
    let result = convert(DocumentConverter::new().fail_on_empty_pages(false));
    assert_eq!(result.status, ConversionStatus::Success);
    assert!(result.errors.is_empty());
    assert_eq!(result.empty_pages(), vec![2]);
    let routes: Vec<(usize, PageRoute)> =
        result.pages.iter().map(|p| (p.page_no, p.route)).collect();
    assert_eq!(
        routes,
        vec![
            (1, PageRoute::TextLayer),
            (2, PageRoute::None),
            (3, PageRoute::TextLayer)
        ]
    );
    assert!(result.pages[0].chars > 0 && result.pages[2].chars > 0);
}

#[test]
fn fail_on_empty_pages_makes_it_partial() {
    let result = convert(DocumentConverter::new().fail_on_empty_pages(true));
    assert_eq!(result.status, ConversionStatus::PartialSuccess);
    let empty: Vec<(Option<usize>, &str)> = result
        .errors
        .iter()
        .map(|e| (e.page_no, e.module_name.as_str()))
        .collect();
    assert_eq!(empty, vec![(Some(2), "empty_page")]);
    // The document is still the whole conversion.
    let md = result.document.export_to_markdown();
    assert!(md.contains("First page text") && md.contains("Third page text"));
}

#[test]
fn the_window_keeps_real_page_numbers() {
    let result = convert(DocumentConverter::new().page_range(2, 3));
    let pages: Vec<usize> = result.pages.iter().map(|p| p.page_no).collect();
    assert_eq!(pages, vec![2, 3]);
    assert_eq!(result.empty_pages(), vec![2]);
}

#[cfg(feature = "pdf")]
#[test]
fn the_streamed_markdown_reports_its_empty_pages() {
    let mut stream = DocumentConverter::new()
        .text_layer_only(TextLayerOnly::On)
        .convert_streaming(source())
        .expect("stream");
    let md: String = stream.by_ref().map(|c| c.expect("chunk")).collect();
    assert!(md.contains("Third page text"));
    assert_eq!(stream.empty_pages(), vec![2]);
    // No scores exist yet when a page streams out.
    assert!(stream.pages().iter().all(|p| p.route == PageRoute::Unknown));
}

#[test]
fn other_formats_have_no_page_report() {
    let result = DocumentConverter::new()
        .convert(SourceDocument::from_bytes(
            "a.md",
            InputFormat::Md,
            b"# Title\n".to_vec(),
        ))
        .expect("conversion");
    assert!(result.pages.is_empty());
}
