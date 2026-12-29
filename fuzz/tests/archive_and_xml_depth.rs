use std::io::{Cursor, Write};

use docling::{
    ArchiveLimits, ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly,
};
use proptest::prelude::*;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn build_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        for (name, data) in entries {
            let _ = zw.start_file(name, SimpleFileOptions::default());
            let _ = zw.write_all(data);
        }
        let _ = zw.finish();
    }
    buf.into_inner()
}

proptest! {
    #[test]
    fn deeply_nested_html_never_stack_overflows(depth in 1usize..600usize) {
        let mut html = String::with_capacity(depth * 12 + 32);
        html.push_str("<!DOCTYPE html><html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("leaf");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");

        let src = SourceDocument::from_bytes("deep.html", InputFormat::Html, html.into_bytes());
        let res = DocumentConverter::new()
            .text_layer_only(TextLayerOnly::On)
            .convert(src);
        prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
    }

    #[test]
    fn zip_traversal_entries_are_never_converted(
        name in prop_oneof![
            Just("../evil.md".to_string()),
            Just("a/../../evil.md".to_string()),
            Just("/etc/passwd.md".to_string()),
            Just("..\\evil.md".to_string()),
            Just("C:\\evil.md".to_string()),
            Just("dir/file\0.md".to_string()),
        ],
        body in "[a-zA-Z0-9 ]{1,30}"
    ) {
        let bytes = build_zip(&[
            (name.clone(), body.into_bytes()),
            ("ok.md".to_string(), b"# safe\n".to_vec()),
        ]);
        let limits = ArchiveLimits {
            max_entries: 16,
            max_entry_size: 64 * 1024,
            max_total_size: 128 * 1024,
            max_compression_ratio: 100,
            max_depth: 2,
        };
        let conv = DocumentConverter::new()
            .text_layer_only(TextLayerOnly::On)
            .archive_limits(limits);
        let res = conv.convert_archive_merged("test.zip", Cursor::new(bytes));
        prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
        if let Ok(merged) = res {
            let md = merged.document.export_to_markdown();
            if name.contains("..") || name.starts_with('/') || name.contains('\\') {
                prop_assert!(!md.contains(&name), "unsafe archive entry leaked into output: {name:?}");
            }
        }
    }

    #[test]
    fn deeply_nested_xml_doclang_terminates(depth in 1usize..400usize) {
        let mut xml = String::with_capacity(depth * 10 + 32);
        xml.push_str("<doclang>");
        for _ in 0..depth {
            xml.push_str("<div>");
        }
        xml.push('x');
        for _ in 0..depth {
            xml.push_str("</div>");
        }
        xml.push_str("</doclang>");

        let src = SourceDocument::from_bytes("deep.dclx", InputFormat::XmlDoclang, xml.into_bytes());
        let res = DocumentConverter::new()
            .text_layer_only(TextLayerOnly::On)
            .convert(src);
        prop_assert!(!matches!(res, Err(ConversionError::Panic(_))), "backend panicked: {res:?}");
    }
}
