//! #1647 — DocLang page breaks between elements without `<location>`.

use std::io::Read;

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::DoclingDocument;

const LOC: &str =
    r#"<location value="10"/><location value="20"/><location value="30"/><location value="40"/>"#;

fn parse(body: &str) -> DoclingDocument {
    let xml = format!(r#"<doclang version="0.10">{body}</doclang>"#);
    DocumentConverter::new()
        .page_break_placeholder(Some("[BREAK]".into()))
        .convert(SourceDocument::from_bytes(
            "nopos.dclg",
            InputFormat::XmlDoclang,
            xml.into_bytes(),
        ))
        .expect("convert")
        .document
}

fn archive_xml(doc: &DoclingDocument) -> String {
    let bytes = docling::dclx::to_dclx_bytes(doc);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut xml = String::new();
    zip.by_name("document.xml")
        .unwrap()
        .read_to_string(&mut xml)
        .unwrap();
    xml
}

/// The markers in order, with `occurrences` breaks between each pair.
fn assert_between(out: &str, separator: &str, markers: &[&str], occurrences: usize) {
    let mut prev = 0;
    for (i, pair) in markers.windows(2).enumerate() {
        let start = out[prev..]
            .find(pair[0])
            .map(|p| prev + p)
            .unwrap_or_else(|| panic!("missing {} in:\n{out}", pair[0]));
        let from = start + pair[0].len();
        let end = out[from..]
            .find(pair[1])
            .map(|p| from + p)
            .unwrap_or_else(|| panic!("missing {} after {} in:\n{out}", pair[1], pair[0]));
        assert_eq!(
            out[from..end].matches(separator).count(),
            occurrences,
            "break {i} between {} and {}:\n{out}",
            pair[0],
            pair[1]
        );
        prev = from;
    }
}

fn assert_doclang_between(doc: &DoclingDocument, markers: &[&str], occurrences: usize) {
    assert_between(
        &doc.export_to_doclang(),
        "<page_break/>",
        markers,
        occurrences,
    );
    assert_between(&archive_xml(doc), "<page_break/>", markers, occurrences);
}

#[test]
fn markdown_keeps_page_break_between_elements_without_location() {
    let doc = parse("<text>First page</text><page_break/><text>Second page</text>");
    assert_eq!(
        doc.export_to_markdown().trim(),
        "First page\n\n[BREAK]\n\nSecond page"
    );
}

#[test]
fn doclang_keeps_page_break_between_elements_without_location() {
    let doc = parse("<text>First page</text><page_break/><text>Second page</text>");
    let want = [
        r#"<doclang version="0.10">"#,
        "  <text>First page</text>",
        "  <page_break/>",
        "  <text>Second page</text>",
        "</doclang>",
    ]
    .join("\n");
    assert_eq!(doc.export_to_doclang().trim_end(), want);
    assert_eq!(archive_xml(&doc).trim_end(), want);
}

#[test]
fn located_elements_keep_their_page_breaks_and_provenance() {
    let doc = parse(&format!(
        "<text>{LOC}First page</text><page_break/><text>{LOC}Second page</text>"
    ));
    assert_between(
        &doc.export_to_markdown(),
        "[BREAK]",
        &["First page", "Second page"],
        1,
    );
    assert_doclang_between(&doc, &["First page", "Second page"], 1);
    let json = doc.export_to_json_value();
    assert_eq!(json["texts"][0]["prov"][0]["page_no"], 1);
    assert_eq!(json["texts"][1]["prov"][0]["page_no"], 2);
    assert_eq!(doc.export_to_doclang().matches("<location ").count(), 8);
}

#[test]
fn elements_without_location_keep_empty_provenance() {
    let doc = parse("<text>First page</text><page_break/><text>Second page</text>");
    let json = doc.export_to_json_value();
    assert_eq!(json["pages"].as_object().unwrap().len(), 2);
    for text in json["texts"].as_array().unwrap() {
        assert_eq!(text["prov"], serde_json::json!([]));
    }
    assert!(!doc.export_to_doclang().contains("<location"));

    let single = parse("<text>First page</text><text>Second page</text>");
    assert!(!single.export_to_markdown().contains("[BREAK]"));
    assert!(!single.export_to_doclang().contains("<page_break/>"));
    assert_eq!(
        single.export_to_json_value()["texts"][0]["prov"],
        serde_json::json!([])
    );
}

#[test]
fn multiple_page_breaks_keep_leading_blank_and_trailing_pages() {
    let body = concat!(
        "<page_break/><text>First</text><page_break/><page_break/>",
        "<text>Second</text><page_break/><text>Third</text><page_break/>"
    );
    let doc = parse(body);
    let md = doc.export_to_markdown();
    assert_between(&md, "[BREAK]", &["First", "Second", "Third"], 1);
    assert_eq!(md.matches("[BREAK]").count(), 2, "{md}");

    let expected = [
        "<doclang version=\"0.10\">",
        "  <page_break/>",
        "  <text>First</text>",
        "  <page_break/>",
        "  <page_break/>",
        "  <text>Second</text>",
        "  <page_break/>",
        "  <text>Third</text>",
        "  <page_break/>",
        "</doclang>",
    ]
    .join("\n");
    assert_eq!(doc.export_to_doclang().trim_end(), expected);
    assert_eq!(archive_xml(&doc).trim_end(), expected);
    assert_eq!(doc.doclang_from_nodes().trim_end(), expected);
    assert_eq!(
        doc.export_to_json_value()["pages"]
            .as_object()
            .unwrap()
            .len(),
        6
    );

    let bytes = docling::dclx::to_dclx_bytes(&doc);
    let back = DocumentConverter::new()
        .page_break_placeholder(Some("[BREAK]".into()))
        .convert(SourceDocument::from_bytes(
            "t.dclx",
            InputFormat::Dclx,
            bytes,
        ))
        .unwrap()
        .document;
    assert_eq!(back.export_to_markdown(), md);
    assert_eq!(back.export_to_doclang(), doc.export_to_doclang());
}

#[test]
fn page_breaks_between_and_inside_nested_content_without_location() {
    let doc = parse(concat!(
        "<group name=\"g\"><text>First</text><page_break/><text>Second</text></group>",
        "<page_break/><list><ldiv/>Third<ldiv/>Fourth</list>",
        "<page_break/><table><caption>Caption</caption><fcel/>Fifth<nl/></table>",
        "<page_break/><text>Sixth <bold>bold</bold></text>",
        "<page_break/><heading>Seventh</heading>"
    ));
    let markers = ["First", "Second", "Third", "Fifth", "Sixth", "Seventh"];
    assert_doclang_between(&doc, &markers, 1);
    assert_eq!(doc.export_to_doclang().matches("<page_break/>").count(), 5);
    let md = doc.export_to_markdown();
    assert_between(&md, "[BREAK]", &markers, 1);
    assert_eq!(md.matches("[BREAK]").count(), 5, "{md}");

    let doc = parse(concat!(
        "<text>First</text><page_break/>",
        "<group name=\"g\"><text>Second</text></group>",
        "<page_break/><list><ldiv/>Third<ldiv/>Fourth</list>",
        "<page_break/><table><fcel/><text>Fifth</text><text>Cell</text><nl/></table>",
        "<page_break/><text>Sixth <bold>bold</bold></text>"
    ));
    let markers = ["First", "Second", "Third", "Fifth", "Sixth"];
    assert_doclang_between(&doc, &markers, 1);
    let md = doc.export_to_markdown();
    assert_between(&md, "[BREAK]", &markers, 1);
    assert_eq!(md.matches("[BREAK]").count(), 4, "{md}");
}

#[test]
fn lists_across_pages_keep_doclang_break_and_markdown_list() {
    let doc = parse("<list><ldiv/>First<page_break/><ldiv/>Second</list>");
    assert_doclang_between(&doc, &["First", "Second"], 1);
    let md = doc.export_to_markdown();
    assert!(md.contains("- First") && md.contains("- Second"), "{md}");

    let located = parse(&format!(
        "<list><ldiv/><text>{LOC}First</text><ldiv/><text>{LOC}Other</text></list>\
         <page_break/><list><ldiv/><text>{LOC}Second</text></list>"
    ));
    assert_doclang_between(&located, &["First", "Second"], 1);
    let json = located.export_to_json_value();
    assert_eq!(json["texts"][2]["prov"][0]["page_no"], 2);
}

#[test]
fn mixed_located_and_unlocated_elements_keep_their_own_provenance() {
    let doc = parse(&format!(
        "<text>{LOC}First</text><page_break/><text>Second</text>\
         <page_break/><text>{LOC}Third</text>"
    ));
    let markers = ["First", "Second", "Third"];
    assert_between(&doc.export_to_markdown(), "[BREAK]", &markers, 1);
    assert_doclang_between(&doc, &markers, 1);
    let json = doc.export_to_json_value();
    assert_eq!(json["texts"][0]["prov"][0]["page_no"], 1);
    assert_eq!(json["texts"][1]["prov"], serde_json::json!([]));
    assert_eq!(json["texts"][2]["prov"][0]["page_no"], 3);
    assert_eq!(doc.export_to_doclang().matches("<location ").count(), 8);
}

#[test]
fn unlocated_field_region_fallback_keeps_page_break() {
    let doc = parse(concat!(
        "<field_region><field_item><key>First</key><value>v</value></field_item></field_region>",
        "<page_break/><text>Second</text>"
    ));
    assert_between(
        &doc.export_to_markdown(),
        "[BREAK]",
        &["First", "Second"],
        1,
    );
    assert_doclang_between(&doc, &["First", "Second"], 1);
}

#[test]
fn markdown_writes_one_break_for_a_group_spanning_pages() {
    // Unlocated, located and mixed elements: the break stays inside the
    // group, and B1 and C1 remain together on the second page.
    for located in [
        [false, false, false],
        [true, true, true],
        [true, false, false],
        [false, true, true],
        [true, true, false],
    ] {
        let text = |i: usize, value: &str| {
            format!("<text>{}{value}</text>", if located[i] { LOC } else { "" })
        };
        let a = text(0, "A1");
        let b = text(1, "B1");
        let c = text(2, "C1");
        for (open, close) in [
            (r#"<group name="g">"#, "</group>"),
            (
                r#"<group name="outer"><group name="inner">"#,
                "</group></group>",
            ),
        ] {
            let doc = parse(&format!("{open}{a}<page_break/>{b}{close}{c}"));
            assert_eq!(
                doc.export_to_markdown().trim(),
                ["A1", "[BREAK]", "B1", "C1"].join("\n\n"),
                "located={located:?}, group={open}"
            );
            assert_eq!(doc.doclang_from_nodes().matches("<page_break/>").count(), 1);
            assert_doclang_between(&doc, &["A1", "B1"], 1);
            assert_eq!(doc.export_to_doclang().matches("<page_break/>").count(), 1);

            // The group itself can start on a new page.
            let doc = parse(&format!("{a}<page_break/>{open}{b}{close}{c}"));
            assert_eq!(
                doc.export_to_markdown().trim(),
                ["A1", "[BREAK]", "B1", "C1"].join("\n\n"),
                "located={located:?}, group={open}"
            );

            // A real transition after the group is still written once.
            let doc = parse(&format!("{open}{a}<page_break/>{b}{close}<page_break/>{c}"));
            assert_eq!(
                doc.export_to_markdown().trim(),
                ["A1", "[BREAK]", "B1", "[BREAK]", "C1"].join("\n\n"),
                "located={located:?}, group={open}"
            );
        }
    }
}

#[test]
fn markdown_reads_one_break_from_docling_json_group() {
    let doc = parse(&format!(
        "<group name='g'><text>{LOC}A1</text><page_break/><text>{LOC}B1</text></group><text>{LOC}C1</text>"
    ));
    let json = doc.export_to_json_value().to_string();
    let back = DocumentConverter::new()
        .page_break_placeholder(Some("[BREAK]".into()))
        .convert(SourceDocument::from_bytes(
            "t.json",
            InputFormat::JsonDocling,
            json.into_bytes(),
        ))
        .expect("convert JSON")
        .document;
    assert_eq!(
        back.export_to_markdown().trim(),
        ["A1", "[BREAK]", "B1", "C1"].join("\n\n")
    );
}
