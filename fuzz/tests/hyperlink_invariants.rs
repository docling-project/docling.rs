use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use docling_core::hyperlink::{is_safe_hyperlink, markdown_link_destination};
use docling_fuzz::oracles::is_dangerous_scheme;
use proptest::prelude::*;
use pulldown_cmark::{Event, Options, Parser, Tag};

fn dangerous_scheme() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("javascript:".to_string()),
        Just("JaVaScRiPt:".to_string()),
        Just("java\tscript:".to_string()),
        Just("java\nscript:".to_string()),
        Just("  \x01javascript:".to_string()),
        Just("vbscript:".to_string()),
        Just("data:".to_string()),
        Just("data:text/html,".to_string()),
        Just("data:image/svg+xml,".to_string()),
    ]
}

fn hostile_prefix() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("".to_string()),
        Just(" ".to_string()),
        Just("\t\r\n".to_string()),
        Just("\x00\x01\x1f".to_string()),
        Just("é".to_string()),
        Just("İ".to_string()),
        Just("日".to_string()),
    ]
}

proptest! {
    #[test]
    fn dangerous_schemes_are_rejected_by_is_safe_hyperlink(
        scheme in dangerous_scheme(),
        tail in "[a-zA-Z0-9_()/.,:;-]{0,40}"
    ) {
        let uri = format!("{scheme}{tail}");
        prop_assert!(!is_safe_hyperlink(&uri), "expected unsafe hyperlink: {uri:?}");
    }

    #[test]
    fn markdown_link_destination_never_panics_or_leaves_raw_parens(
        prefix in hostile_prefix(),
        body in "[a-zA-Z0-9()<>\"'\\\\&;:/?#% \t\n]{0,60}",
        tail in "é|ß|ﬁ|🦀|日|"
    ) {
        let uri = format!("{prefix}{body}{tail}");
        let escaped = markdown_link_destination(&uri);
        prop_assert!(!escaped.contains('('), "raw '(' leaked in {escaped:?}");
        prop_assert!(!escaped.contains(')'), "raw ')' leaked in {escaped:?}");
        prop_assert!(!escaped.contains('<'), "raw '<' leaked in {escaped:?}");
        prop_assert!(!escaped.contains('>'), "raw '>' leaked in {escaped:?}");
    }

    #[test]
    fn html_and_md_exports_never_panic_on_hostile_links(
        prefix in hostile_prefix(),
        scheme in prop_oneof![dangerous_scheme(), Just(":/".to_string()), Just("é:/".to_string()), Just("https://example.com/".to_string())],
        tail in "[a-zA-Z0-9()%&;é日_]{0,30}"
    ) {
        let uri = format!("{prefix}{scheme}{tail}");
        let md_in = format!("[a]({uri})");
        let html_in = format!("<!DOCTYPE html><html><body><a href=\"{uri}\">a</a></body></html>");

        let conv = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
        for (name, fmt, bytes) in [
            ("test.md", InputFormat::Md, md_in.into_bytes()),
            ("test.html", InputFormat::Html, html_in.into_bytes()),
        ] {
            let res = conv.convert(SourceDocument::from_bytes(name, fmt, bytes));
            prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
            if let Ok(res) = res {
                let md_out = res.document.export_to_markdown();
                let html_out = res.document.export_to_html();
                let _ = res.document.export_to_latex();
                let lower_html = html_out.to_ascii_lowercase();
                for bad in ["href=\"javascript:", "href=\"vbscript:", "href=\"data:"] {
                    prop_assert!(!lower_html.contains(bad), "unsafe href leaked in {html_out:?}");
                }
                let md_opts = Options::ENABLE_TABLES
                    | Options::ENABLE_STRIKETHROUGH
                    | Options::ENABLE_TASKLISTS;
                for event in Parser::new_ext(&md_out, md_opts) {
                    if let Event::Start(Tag::Link { dest_url, .. }) = event {
                        prop_assert!(
                            !is_dangerous_scheme(&dest_url),
                            "unsafe md link {dest_url:?} leaked in {md_out:?}"
                        );
                    }
                }
            }
        }
    }
}
