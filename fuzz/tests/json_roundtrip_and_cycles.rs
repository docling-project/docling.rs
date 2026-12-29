use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use proptest::prelude::*;
use serde_json::json;

proptest! {
    #[test]
    fn cyclic_body_children_always_terminate(depth in 1usize..8usize) {
        let mut texts = Vec::new();
        for i in 0..depth {
            let next = (i + 1) % depth;
            texts.push(json!({
                "self_ref": format!("#/texts/{i}"),
                "parent": { "$ref": "#/body" },
                "children": [{ "$ref": format!("#/texts/{next}") }],
                "label": "text",
                "text": format!("node {i}"),
                "orig": format!("node {i}"),
            }));
        }
        let doc = json!({
            "schema_name": "DoclingDocument",
            "version": "1.0.0",
            "name": "cycle",
            "texts": texts,
            "tables": [],
            "pictures": [],
            "groups": [],
            "body": {
                "self_ref": "#/body",
                "children": [{ "$ref": "#/texts/0" }]
            }
        });
        let bytes = serde_json::to_vec(&doc).unwrap();
        let src = SourceDocument::from_bytes("cycle.json", InputFormat::JsonDocling, bytes);
        let conv = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
        let res = conv.convert(src);
        prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
        if let Ok(res) = res {
            let _ = res.document.export_to_markdown();
            let _ = res.document.export_to_html();
            let _ = res.document.export_to_json();
        }
    }

    #[test]
    fn oversized_declared_table_dims_are_rejected(
        rows in 2_000_000u64..10_000_000u64,
        cols in 2_000_000u64..10_000_000u64
    ) {
        let doc = json!({
            "schema_name": "DoclingDocument",
            "version": "1.0.0",
            "name": "bomb",
            "texts": [],
            "tables": [{
                "self_ref": "#/tables/0",
                "data": {
                    "num_rows": rows,
                    "num_cols": cols,
                    "table_cells": []
                }
            }],
            "pictures": [],
            "groups": [],
            "body": {
                "self_ref": "#/body",
                "children": [{ "$ref": "#/tables/0" }]
            }
        });
        let bytes = serde_json::to_vec(&doc).unwrap();
        let src = SourceDocument::from_bytes("bomb.json", InputFormat::JsonDocling, bytes);
        let conv = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
        let res = conv.convert(src);
        prop_assert!(
            matches!(res, Err(ref e) if !matches!(e, ConversionError::Panic(_))),
            "expected non-panic rejection for oversized table ({rows}x{cols}), got: {res:?}"
        );
    }

    #[test]
    fn markdown_json_roundtrip_never_panics(
        heading in "[a-zA-Z0-9 é日]{1,24}",
        para in "[a-zA-Z0-9 ,.;:!?é日🦀]{0,60}"
    ) {
        let md = format!("# {heading}\n\n{para}\n");
        let conv = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
        let src = SourceDocument::from_bytes("rt.md", InputFormat::Md, md.into_bytes());
        let res1 = conv.convert(src);
        prop_assert!(!matches!(res1, Err(ConversionError::Panic(_))), "backend panicked: {res1:?}");
        if let Ok(res1) = res1 {
            let json1 = res1.document.export_to_json();
            let src2 = SourceDocument::from_bytes("rt.json", InputFormat::JsonDocling, json1.into_bytes());
            let res2 = conv.convert(src2);
            prop_assert!(!matches!(res2, Err(ConversionError::Panic(_))), "backend panicked: {res2:?}");
            if let Ok(res2) = res2 {
                let _ = res2.document.export_to_markdown();
                let _ = res2.document.export_to_html();
            }
        }
    }
}
