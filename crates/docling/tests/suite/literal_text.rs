//! A flat document's own `*`, backtick, `[…](…)` and `~~` are its text.
//!
//! Node text is Markdown — docling's, which escapes none of those — and for
//! the flat formats docling has no backend for the JSON reads the runs back
//! out of it (#1454). Without a way to tell a marker from a character, the
//! words `[click](javascript:alert(1))` in a plain-text mail were exported
//! with a `hyperlink`, `2*3*4` as `2`, an italic `3` and `4`, and the plain
//! text lost the markers and the destination. The backends of those formats
//! now store such a character as a literal mark (`docling_core::fallback`)
//! and every export puts it back; the Markdown is unchanged.

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::{DoclingDocument, ImageMode, MarkdownStreamer};

/// The source's words, in every case below.
const WORDS: &str = "a *b* c **d** `e` ~~f~~ [g](http://h) [1] [click](javascript:alert(1)) 2*3*4";

fn convert(name: &str, format: InputFormat, source: String) -> DoclingDocument {
    DocumentConverter::new()
        .convert(SourceDocument::from_bytes(
            name,
            format,
            source.into_bytes(),
        ))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .document
}

/// Each text item of the JSON: its text, and what is said about it.
fn items(doc: &DoclingDocument) -> Vec<(String, Option<String>, bool, bool)> {
    doc.export_to_json_value()["texts"]
        .as_array()
        .expect("texts")
        .iter()
        .map(|t| {
            let on = |k: &str| t["formatting"][k].as_bool() == Some(true);
            (
                t["text"].as_str().unwrap_or("").to_string(),
                t["hyperlink"].as_str().map(str::to_string),
                on("bold"),
                on("italic"),
            )
        })
        .collect()
}

fn cases() -> Vec<(&'static str, InputFormat, String)> {
    vec![
        (
            "plain.eml",
            InputFormat::Email,
            format!("From: a@b.example\r\nSubject: S\r\n\r\n{WORDS}\r\n"),
        ),
        (
            "html.eml",
            InputFormat::Email,
            format!(
                "From: a@b.example\r\nSubject: S\r\nContent-Type: text/html\r\n\r\n\
                 <p>{WORDS}</p><p><b>real*x</b> <a href=\"http://r/\">li[n]k</a> \
                 see[<a href=\"http://n/\">[1]</a>]</p>\r\n"
            ),
        ),
        (
            "words.rtf",
            InputFormat::Rtf,
            format!("{{\\rtf1\\ansi {WORDS}\\par {{\\b real*x}} tail\\par}}"),
        ),
        (
            "words.abw",
            InputFormat::Abiword,
            format!(
                "<?xml version=\"1.0\"?><abiword><section><p>{WORDS}</p>\
                 <p><c props=\"font-weight:bold\">real*x</c> tail</p></section></abiword>"
            ),
        ),
        (
            "feed.xml",
            InputFormat::Feed,
            format!(
                "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>T</title>\
                 <item><title>I</title><description>{WORDS}</description></item>\
                 </channel></rss>"
            ),
        ),
    ]
}

#[test]
fn the_words_of_a_flat_document_are_not_markup() {
    for (name, format, source) in cases() {
        let doc = convert(name, format, source);
        assert!(doc.item_structure, "{name}: not in item structure");

        // JSON: the words are one text item, with nothing said about them.
        let items = items(&doc);
        let literal: Vec<_> = items.iter().filter(|i| i.0 == WORDS).collect();
        assert_eq!(literal.len(), 1, "{name}: {items:?}");
        assert_eq!(
            literal[0],
            &(WORDS.to_string(), None, false, false),
            "{name}"
        );
        assert!(
            items
                .iter()
                .all(|i| i.1.as_deref() != Some("javascript:alert(1)")),
            "{name}: a hyperlink the document never had: {items:?}"
        );

        // Markdown: docling's — the words as they are, except literal unsafe
        // link syntax neutralized (#1468).
        let md = doc.export_to_markdown();
        let md_words = WORDS.replace(
            "[click](javascript:alert(1))",
            "[click]\\(javascript:alert(1))",
        );
        assert!(md.contains(&md_words), "{name}: {md}");
        assert!(!md.contains(['\u{FDD6}', '\u{FDD7}', '\u{FDD8}', '\u{FDD9}', '\u{FDDA}']));
        let mut streamer = MarkdownStreamer::new(false, ImageMode::Placeholder, false);
        let mut streamed = streamer.push(doc.nodes(), &[]);
        streamed.push_str(&streamer.finish());
        assert_eq!(streamed, md, "{name}: the stream diverged");

        // Plain text: every marker and the destination still there.
        let text = doc.export_to_text();
        assert!(text.contains(WORDS), "{name}: {text}");

        // DocLang: no run of the words is bold, italic, code or a link.
        let dclg = doc.export_to_doclang();
        assert!(!dclg.contains("javascript:alert(1)\"/>"), "{name}: {dclg}");
        assert!(dclg.contains("2*3*4"), "{name}: {dclg}");

        // LaTeX and Typst escape the characters themselves.
        let tex = doc.export_to_latex();
        assert!(tex.contains("2*3*4"), "{name}: {tex}");
        assert!(
            tex.contains(r"\textasciitilde{}\textasciitilde{}f"),
            "{name}: {tex}"
        );
        assert!(!tex.contains(r"\href{javascript"), "{name}: {tex}");
        let typ = doc.export_to_typst();
        assert!(typ.contains(r"2\*3\*4"), "{name}: {typ}");
        assert!(!typ.contains('\u{FDD6}'), "{name}: {typ}");
    }
}

#[test]
fn real_formatting_is_still_formatting() {
    for (name, format, source) in cases() {
        if matches!(name, "plain.eml" | "feed.xml") {
            continue;
        }
        let doc = convert(name, format, source);
        let items = items(&doc);
        // The bold run keeps its own star as text.
        assert!(
            items.iter().any(|i| i.0 == "real*x" && i.2 && !i.3),
            "{name}: {items:?}"
        );
        assert!(doc.export_to_markdown().contains("**real*x**"), "{name}");
        if name == "html.eml" {
            // A link's text with brackets of its own, and a link inside
            // the text's brackets: each a link, each with its text whole.
            for (text, uri) in [("li[n]k", "http://r/"), ("[1]", "http://n/")] {
                assert!(
                    items
                        .iter()
                        .any(|i| i.0 == text && i.1.as_deref() == Some(uri)),
                    "{name}: {text}: {items:?}"
                );
            }
            let tex = doc.export_to_latex();
            assert!(tex.contains(r"\href{http://r/}{li[n]k}"), "{tex}");
            assert!(tex.contains(r"\href{http://n/}{[1]}"), "{tex}");
        }
    }
}

/// A format docling has a backend for is untouched: its node text holds no
/// mark, and its JSON is the tree's.
#[test]
fn a_docling_format_writes_no_mark() {
    let doc = convert("p.html", InputFormat::Html, format!("<p>{WORDS}</p>"));
    assert!(!doc.item_structure);
    for node in doc.nodes() {
        if let docling_core::Node::Paragraph { text } = node {
            assert!(!text.contains(['\u{FDD6}', '\u{FDD7}', '\u{FDD8}', '\u{FDD9}', '\u{FDDA}']));
        }
    }
}

/// A table cell's own characters are text too: the cell is not a rich one
/// for holding `2*3*4`, and its text is whole.
#[test]
fn a_cell_of_a_flat_document_keeps_its_characters() {
    let rtf = "{\\rtf1\\ansi \\trowd\\cellx3000\\cellx6000 \
               2*3*4\\cell [a](javascript:x)\\cell\\row \
               \\trowd\\cellx3000\\cellx6000 plain\\cell {\\b bold*x}\\cell\\row}";
    let doc = convert("cells.rtf", InputFormat::Rtf, rtf.to_string());
    let json = doc.export_to_json_value();
    let cells: Vec<&str> = json["tables"][0]["data"]["table_cells"]
        .as_array()
        .expect("cells")
        .iter()
        .map(|c| c["text"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(cells, ["2*3*4", "[a](javascript:x)", "plain", "bold*x"]);
    let all = json.to_string();
    assert!(!all.contains("\"hyperlink\":\"javascript:x\""), "{all}");
    assert!(doc.export_to_markdown().contains("2*3*4"));
    let text = doc.export_to_text();
    assert!(text.contains("[a](javascript:x)"), "{text}");
}
