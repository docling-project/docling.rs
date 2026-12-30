//! A page nested deep, but within `DOCLING_RS_MAX_HTML_DEPTH`, converts on a
//! thread with the default 2 MiB stack — what the server and the Markdown
//! stream convert on. The walks recurse per level, so a file of a few KB
//! (420 nested tables, 900 nested lists) overflowed that stack and aborted
//! the process.

use docling::{ConversionStatus, DocumentConverter, InputFormat, SourceDocument};

fn converts(name: &str, open: &str, levels: usize) {
    let html = format!("<body>{}deepest", open.repeat(levels));
    let result = DocumentConverter::new()
        .convert(SourceDocument::from_bytes(
            "deep.html",
            InputFormat::Html,
            html.into_bytes(),
        ))
        .expect("a deep page converts");
    // Walked, not flattened: the page is within the cap.
    assert_eq!(result.status, ConversionStatus::Success, "{name}");
    let doc = &result.document;
    assert!(doc.tree.is_some(), "{name}");
    assert!(doc.export_to_json().contains("deepest"), "{name}: JSON");
    // The lowering stops at its own depth, so this is about returning.
    assert!(!doc.export_to_markdown().is_empty(), "{name}: Markdown");
}

#[test]
fn a_deeply_nested_page_fits_a_thread_stack() {
    let shapes = [
        ("tables", "a<table><tr><td>", 430),
        ("lists", "<ul><li>a", 450),
        ("description lists", "<dl><dd>a", 450),
        ("bold", "<b>a", 600),
        ("footers", "<footer>a", 600),
        ("divisions", "<div>a", 900),
    ];
    std::thread::scope(|scope| {
        for (name, open, levels) in shapes {
            std::thread::Builder::new()
                .name(name.into())
                .stack_size(2 << 20)
                .spawn_scoped(scope, move || converts(name, open, levels))
                .expect("a thread");
        }
    });
}
