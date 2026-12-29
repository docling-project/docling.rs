use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use docling_core::chunker::{HierarchicalChunker, HybridChunker};
use docling_fuzz::oracles::SimpleWhitespaceTokenizer;
use proptest::prelude::*;

fn markdown_doc_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            "[a-zA-Z0-9 é日]{1,40}".prop_map(|s| format!("# {s}\n\n")),
            "[a-zA-Z0-9 é日]{1,40}".prop_map(|s| format!("## {s}\n\n")),
            "[a-zA-Z0-9 é日,.;]{1,80}".prop_map(|s| format!("{s}\n\n")),
            prop::collection::vec("[a-zA-Z0-9]{1,12}", 1..6).prop_map(|items| items
                .iter()
                .map(|i| format!("- {i}\n"))
                .collect::<String>()
                + "\n"),
            Just("| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\n".to_string()),
        ],
        1..12,
    )
    .prop_map(|parts| parts.concat())
}

proptest! {
    #[test]
    fn chunkers_never_panic_and_preserve_non_empty_text(
        md in markdown_doc_strategy(),
        max_tokens in 4usize..128usize
    ) {
        let src = SourceDocument::from_bytes("prop.md", InputFormat::Md, md.into_bytes());
        let res = DocumentConverter::new()
            .text_layer_only(TextLayerOnly::On)
            .convert(src);
        prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
        let Ok(res) = res else {
            return Ok(());
        };
        let doc = &res.document;

        let hier = HierarchicalChunker.chunk(doc);
        let hybrid = HybridChunker::new(SimpleWhitespaceTokenizer { max_tokens }).chunk(doc);

        for c in &hier {
            prop_assert!(!c.doc_items.is_empty() || !c.text.is_empty());
        }
        for c in &hybrid {
            if let Some(ref headings) = c.headings {
                prop_assert!(!headings.is_empty());
            }
            prop_assert!(!c.text.is_empty() || !c.doc_items.is_empty());
        }
    }
}
