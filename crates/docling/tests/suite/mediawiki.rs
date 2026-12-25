//! MediaWiki input (#1301): ports of the conversion-level cases of
//! upstream's `tests/test_backend_mediawiki.py` (docling#5536). Upstream
//! keeps no fixtures for the format — its tests build their inputs inline —
//! so these do too.

use std::io::Write;

use docling::{
    DocumentConverter, InputFormat, MediaWikiOptions, MediaWikiReferenceMode, SourceDocument,
};
use docling_core::tree::TreeKind;
use docling_core::DoclingDocument;

const WIKITEXT: &str = "A line with ''emphasis'', '''bold''', and [[Target page|a link]].

== Topic ==

# First
#* Nested
# Second

{| class=\"wikitable\"
|+ Values
! Left !! Right
|-
| One || Two
|}

{{Box|text={{Nested|x}}}}<nowiki>[[literal]]</nowiki>
";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn export() -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.11/">
  <siteinfo><base>https://wiki.example/wiki/Main_Page</base></siteinfo>
  <page>
    <title>First page</title>
    <revision>
      <id>2</id><timestamp>2025-01-02T00:00:00Z</timestamp>
      <model>wikitext</model><text>{}</text>
    </revision>
    <revision>
      <id>1</id><timestamp>2025-01-01T00:00:00Z</timestamp><text>Old content</text>
    </revision>
  </page>
  <page>
    <title>Second page</title>
    <revision>
      <content><role>other</role><text>Other slot</text></content>
      <content><role>main</role><model>wikitext</model><text>Page content</text></content>
    </revision>
  </page>
  <page>
    <title>Deleted page</title>
    <revision><id>2</id><text deleted="deleted">Deleted content</text></revision>
    <revision><id>1</id><text>Superseded content</text></revision>
  </page>
</mediawiki>"#,
        xml_escape(WIKITEXT)
    )
    .into_bytes()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn utf16(s: &str) -> Vec<u8> {
    let mut out = vec![0xff, 0xfe];
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn converter(options: MediaWikiOptions) -> DocumentConverter {
    DocumentConverter::with_allowed_formats([InputFormat::MediaWiki]).mediawiki_options(options)
}

fn convert_named(
    conv: &DocumentConverter,
    name: &str,
    bytes: Vec<u8>,
) -> Result<DoclingDocument, docling::ConversionError> {
    let source = SourceDocument::from_named_bytes(name, bytes, None)?;
    assert_eq!(source.format, InputFormat::MediaWiki, "{name}");
    conv.convert(source).map(|r| r.document)
}

fn convert_string(conv: &DocumentConverter, text: &str) -> DoclingDocument {
    let source =
        SourceDocument::from_bytes("page", InputFormat::MediaWiki, text.as_bytes().to_vec());
    conv.convert(source).expect("convert").document
}

fn texts(doc: &DoclingDocument) -> Vec<String> {
    doc.tree
        .as_ref()
        .expect("item tree")
        .items
        .iter()
        .filter(|i| !i.deleted)
        .filter_map(|i| match &i.kind {
            TreeKind::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn options() -> MediaWikiOptions {
    MediaWikiOptions::default()
}

#[test]
fn mediawiki_preserves_structure() {
    let dir = std::env::temp_dir().join(format!("docling-mediawiki-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("page.wiki", WIKITEXT.as_bytes().to_vec()),
        ("page.WIKITEXT", utf16(WIKITEXT)),
        ("page.wiki.gz", gzip(WIKITEXT.as_bytes())),
        ("export.xml", export()),
        ("export.xml.gz", gzip(&export())),
    ];
    let conv = converter(options());
    for (name, contents) in cases {
        for as_path in [false, true] {
            let doc = if as_path {
                let path = dir.join(name);
                std::fs::write(&path, &contents).unwrap();
                let source = SourceDocument::from_file(&path).unwrap();
                assert_eq!(source.format, InputFormat::MediaWiki, "{name}");
                conv.convert(source).unwrap().document
            } else {
                convert_named(&conv, name, contents.clone()).unwrap()
            };
            let md = doc.export_to_markdown();
            assert!(md.contains("*emphasis*"), "{name}: {md}");
            assert!(md.contains("**bold**"), "{name}: {md}");
            assert!(md.contains("Topic"), "{name}: {md}");
            assert!(
                md.contains("1. First\n    - Nested\n2. Second"),
                "{name}: {md}"
            );
            assert!(md.contains("[[literal]]"), "{name}: {md}");
            assert!(!md.contains("Box"), "{name}: {md}");
            let table = doc
                .nodes()
                .iter()
                .find_map(|n| match n {
                    docling_core::Node::Table(t) => Some(t),
                    _ => None,
                })
                .expect("table");
            assert!(md.contains("Values"), "{name}: {md}");
            let grid: Vec<Vec<String>> = table.rows.iter().map(|r| r.to_vec()).collect();
            assert_eq!(
                grid,
                vec![vec!["Left", "Right"], vec!["One", "Two"]],
                "{name}"
            );
            if name.starts_with("export") {
                assert!(
                    md.contains("https://wiki.example/wiki/Target_page"),
                    "{name}: {md}"
                );
                let first = md.find("First page").expect("first title");
                let second = md.find("Second page").expect("second title");
                assert!(first < second);
                assert!(md.contains("Page content"));
                for absent in [
                    "Other slot",
                    "Old content",
                    "Deleted page",
                    "Superseded content",
                ] {
                    assert!(!md.contains(absent), "{name}: {absent}");
                }
            }
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn wikitext_with_tar_signature() {
    let mut contents = b"Article text.<!--".to_vec();
    contents.resize(257, b' ');
    contents.extend_from_slice(b"ustar-->");
    for name in ["article.wiki", "article.WIKITEXT", "article.wiki.gz"] {
        let bytes = if name.ends_with(".gz") {
            gzip(&contents)
        } else {
            contents.clone()
        };
        let source = SourceDocument::from_named_bytes(name, bytes, None).unwrap();
        assert_eq!(source.format, InputFormat::MediaWiki, "{name}");
        let doc = DocumentConverter::new().convert(source).unwrap().document;
        assert!(doc.export_to_markdown().contains("Article text."), "{name}");
    }
}

#[test]
fn mediawiki_tar_is_unsupported() {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(7);
    header.set_cksum();
    tar.append_data(&mut header, "article.wiki", &b"Article"[..])
        .unwrap();
    let tar = tar.into_inner().unwrap();
    for (name, bytes) in [("batch.tar.gz", gzip(&tar)), ("batch.gz", gzip(&tar))] {
        let source = SourceDocument::from_named_bytes(name, bytes, None).unwrap();
        assert_ne!(source.format, InputFormat::MediaWiki, "{name}");
    }
}

#[test]
fn mediawiki_detects_xml_by_content() {
    let source = SourceDocument::from_named_bytes("page.xml", export(), None).unwrap();
    assert_eq!(source.format, InputFormat::MediaWiki);
    let other =
        SourceDocument::from_named_bytes("other.xml", b"<root>Other XML</root>".to_vec(), None)
            .unwrap();
    assert_ne!(other.format, InputFormat::MediaWiki);
    // Nameless: the bytes alone.
    let bare = SourceDocument::from_named_bytes("stdin", export(), None).unwrap();
    assert_eq!(bare.format, InputFormat::MediaWiki);
    assert_eq!(
        InputFormat::from_id("mediawiki"),
        Some(InputFormat::MediaWiki)
    );
    assert_eq!(
        InputFormat::from_extension("wikitext"),
        Some(InputFormat::MediaWiki)
    );
}

#[test]
fn mediawiki_rejects_a_dtd() {
    let bytes = b"<!DOCTYPE mediawiki [<!ENTITY example \"expanded\">]>\
<mediawiki><page><title>&example;</title></page></mediawiki>"
        .to_vec();
    let source = SourceDocument::from_named_bytes("unsafe.xml", bytes, None).unwrap();
    assert_eq!(source.format, InputFormat::MediaWiki);
    let err = DocumentConverter::new().convert(source).unwrap_err();
    assert!(err.to_string().contains("cannot contain a DTD"), "{err}");
}

#[test]
fn mediawiki_size_limits() {
    let set = |f: &dyn Fn(&mut MediaWikiOptions)| {
        let mut o = options();
        f(&mut o);
        converter(o)
    };
    let cases: Vec<(&str, Vec<u8>, &str, DocumentConverter)> = vec![
        (
            "large.wiki.gz",
            gzip(&[b'A'; 48]),
            "max_total_bytes",
            set(&|o| o.max_total_bytes = 32),
        ),
        (
            "large.wiki",
            vec![b'A'; 48],
            "max_file_bytes",
            set(&|o| o.max_file_bytes = 32),
        ),
        (
            "large.wiki",
            "é".repeat(48).into_bytes(),
            "max_page_chars",
            set(&|o| o.max_page_chars = 32),
        ),
        (
            "large.xml.gz",
            gzip(&export()),
            "max_total_bytes",
            set(&|o| o.max_total_bytes = 32),
        ),
        (
            "large.xml",
            export(),
            "max_page_chars",
            set(&|o| o.max_page_chars = 32),
        ),
    ];
    for (name, bytes, option, conv) in cases {
        let err = convert_named(&conv, name, bytes).unwrap_err();
        assert!(err.to_string().contains(option), "{name}: {err}");
    }
}

#[test]
fn infobox_and_common_templates_preserve_content() {
    let source = "{{Infobox person
| name = Alice Example
| birth_date = {{birth date|1900|2|3}}
| occupation = [[Writer]]
| known_for = {{ubl|First work|Second work}}
| image = portrait.jpg
}}
Lead {{lang|fr|bonjour}} and {{convert|12|km|mi}}.
<ref>{{cite web|title=Source title|date=2024}}</ref>
";
    let doc = convert_string(&DocumentConverter::new(), source);
    let md = doc.export_to_markdown();
    for want in [
        "Alice Example",
        "1900-2-3",
        "Writer",
        "First work",
        "Second work",
        "bonjour",
        "12 km",
    ] {
        assert!(md.contains(want), "{want}: {md}");
    }
    assert!(
        !md.contains("portrait.jpg") && !md.contains("Source title"),
        "{md}"
    );
    assert!(doc
        .nodes()
        .iter()
        .any(|n| matches!(n, docling_core::Node::Table(_))));
}

#[test]
fn reference_modes_and_empty_sections() {
    let source = "Lead<ref name=\"source\"/> and more<ref name=\"source\">A ''book''</ref>.
Math <sup>2</sup>.

== Empty ==
== Parent ==
=== Child ===
Text.
== References ==
{{reflist}}
";
    for mode in [
        MediaWikiReferenceMode::Omit,
        MediaWikiReferenceMode::Inline,
        MediaWikiReferenceMode::List,
    ] {
        let conv = DocumentConverter::new().mediawiki_reference_mode(mode);
        let md = convert_string(&conv, source).export_to_markdown();
        assert!(!md.contains("Empty"), "{mode:?}: {md}");
        assert!(
            md.contains("Parent") && md.contains("Child"),
            "{mode:?}: {md}"
        );
        match mode {
            MediaWikiReferenceMode::Omit => {
                assert!(
                    !md.contains("A *book*") && !md.contains("References"),
                    "{md}"
                )
            }
            MediaWikiReferenceMode::Inline => {
                assert_eq!(md.matches("A *book*").count(), 2, "{md}");
                assert!(!md.contains("References"), "{md}");
            }
            MediaWikiReferenceMode::List => {
                assert_eq!(md.matches("[1]").count(), 2, "{md}");
                assert_eq!(md.matches("A *book*").count(), 1, "{md}");
                assert!(md.contains("References"), "{md}");
            }
        }
    }
}

#[test]
fn wiki_quote_state_does_not_consume_following_sections() {
    let source = "''[[The Daily Telegraph]]'''s text.\n\n== New section ==\n\nNormal text and ''real italics''.";
    let md = convert_string(&DocumentConverter::new(), source).export_to_markdown();
    assert!(
        md.contains("[*The Daily Telegraph*](The_Daily_Telegraph)'s text."),
        "{md}"
    );
    assert!(md.contains("## New section"), "{md}");
    assert!(md.contains("Normal text and *real italics*."), "{md}");
}

#[test]
fn adjacent_emphasis_is_merged() {
    let source = "<b>one</b><strong>two</strong> <b>three</b> and <i>four</i>\n\
<em>five</em> and <i><b>six</b></i> <b><em>seven</em></b>";
    for (bold, italic, expected) in [
        (
            true,
            true,
            "**onetwo three** and *four five* and ***six seven***",
        ),
        (false, true, "onetwo three and *four five* and *six seven*"),
        (
            true,
            false,
            "**onetwo three** and four five and **six seven**",
        ),
        (false, false, "onetwo three and four five and six seven"),
    ] {
        let conv = converter(options())
            .mediawiki_preserve_bold(bold)
            .mediawiki_preserve_italic(italic);
        let doc = convert_string(&conv, source);
        assert_eq!(
            doc.export_to_markdown().trim_end(),
            expected,
            "bold={bold} italic={italic}"
        );
    }
}

#[test]
fn emphasis_options_reach_html_inferred_formatting() {
    let conv = converter(options())
        .mediawiki_preserve_bold(false)
        .mediawiki_preserve_italic(false);
    let doc = convert_string(
        &conv,
        ";Term\n:Definition\n\n<b><i><sup>raised</sup></i></b>",
    );
    let md = doc.export_to_markdown();
    assert!(md.contains("Term"), "{md}");
    assert!(!md.contains("**"), "{md}");
    for item in &doc.tree.as_ref().unwrap().items {
        if let TreeKind::Text {
            formatting: Some(f),
            ..
        } = &item.kind
        {
            assert!(!f.bold && !f.italic, "{:?}", item.kind);
        }
    }
}

#[test]
fn code_and_picture_caption() {
    let doc = convert_string(
        &converter(options()),
        "<syntaxhighlight lang=\"python\">print(1)</syntaxhighlight>\n\n\
[[File:Sample.png|thumb|200px|A [[Topic|link]] <nowiki>|</nowiki> a caption]]",
    );
    let tree = doc.tree.as_ref().unwrap();
    let code: Vec<_> = tree
        .items
        .iter()
        .filter_map(|i| match &i.kind {
            TreeKind::Code { language, text, .. } => Some((language.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(code.len(), 1);
    assert_eq!(code[0].1, "print(1)");
    assert!(code[0]
        .0
        .as_deref()
        .is_some_and(|l| l.eq_ignore_ascii_case("python")));
    let captions: Vec<String> = tree
        .items
        .iter()
        .filter_map(|i| match &i.kind {
            TreeKind::Picture { captions, .. } => Some(captions.clone()),
            _ => None,
        })
        .flatten()
        .filter_map(|c| match &tree.items[c].kind {
            TreeKind::Text { label, text, .. } if label == "caption" => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(captions, vec!["A link | a caption".to_string()]);
}

#[test]
fn picture_in_a_list_item_keeps_its_owner() {
    let doc = convert_string(
        &converter(options()),
        "* Illustration [[File:Sample.png|thumb|A caption]]",
    );
    let tree = doc.tree.as_ref().unwrap();
    let (pid, _) = tree
        .items
        .iter()
        .enumerate()
        .find(|(_, i)| matches!(i.kind, TreeKind::Picture { .. }))
        .expect("picture");
    let parent = tree.items[pid].parent.expect("parent");
    assert!(
        matches!(&tree.items[parent].kind, TreeKind::Text { label, .. } if label == "list_item"),
        "{:?}",
        tree.items[parent].kind
    );
    assert_eq!(doc.export_to_markdown().matches("A caption").count(), 1);
}

#[test]
fn inline_reference_budget_counts_each_reuse() {
    let one = "<ref name=\"a\">A named reference</ref>";
    let repeat = "<ref name=\"a\"/>";
    let mut o = options();
    o.reference_mode = MediaWikiReferenceMode::Inline;
    o.max_inline_reference_bytes = 60;
    let conv = converter(o);
    let doc = convert_string(&conv, &format!("{one}{repeat}"));
    assert_eq!(
        doc.export_to_markdown()
            .matches("A named reference")
            .count(),
        2
    );
    let err = convert_named(
        &conv,
        "cited.wiki",
        format!("{one}{repeat}{repeat}").into_bytes(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("max_inline_reference_bytes"),
        "{err}"
    );

    let pages: String = ["First", "Second"]
        .iter()
        .map(|t| {
            format!(
                "<page><title>{t}</title><revision><text>&lt;ref&gt;Source for this page&lt;/ref&gt;</text></revision></page>"
            )
        })
        .collect();
    let mut o = options();
    o.reference_mode = MediaWikiReferenceMode::Inline;
    o.max_inline_reference_bytes = 40;
    let err = convert_named(
        &converter(o),
        "references.xml",
        format!("<mediawiki>{pages}</mediawiki>").into_bytes(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("max_inline_reference_bytes"),
        "{err}"
    );
}

#[test]
fn tokenizer_work_budget_applies_to_the_whole_export() {
    let mut o = options();
    o.max_total_tokenizer_work = 75;
    let conv = converter(o);
    convert_string(&conv, "Ordinary text.");
    let pages: String = ["First", "Second", "Third"]
        .iter()
        .map(|t| {
            format!(
                "<page><title>{t}</title><revision><text>Ordinary text.</text></revision></page>"
            )
        })
        .collect();
    let err = convert_named(
        &conv,
        "pages.xml.gz",
        gzip(format!("<mediawiki>{pages}</mediawiki>").as_bytes()),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("max_total_tokenizer_work"),
        "{err}"
    );
}

#[test]
fn mediawiki_preserves_entity_text() {
    let doc = convert_string(&converter(options()), "A &amp; B &#00065; &#x42; &unknown;");
    assert_eq!(texts(&doc), vec!["A & B A B &unknown;".to_string()]);
}

#[test]
fn mediawiki_preserves_pitch_class_vectors_in_tables() {
    let vector = "<0,0,0,0,0,0>";
    let row = format!("|-\n| {{{{Small|{{{{Mono|{vector}}}}}}}}} <ref>Source</REF >\n");
    let source = format!(
        "{{|\n! Interval vector\n{}|}}\n\n== After the table ==\n\nTail.",
        row.repeat(64)
    );
    let doc = convert_string(&converter(options()), &source);
    let tables: Vec<&docling_core::Table> = doc
        .nodes()
        .iter()
        .filter_map(|n| match n {
            docling_core::Node::Table(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tables.len(), 1);
    let cells: Vec<String> = tables[0].rows.iter().map(|r| r[0].clone()).collect();
    let mut want = vec!["Interval vector".to_string()];
    want.extend(std::iter::repeat_n(vector.to_string(), 64));
    assert_eq!(cells, want);
    let texts = texts(&doc);
    assert!(texts.iter().any(|t| t == "After the table"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Tail."), "{texts:?}");
}

#[test]
fn mediawiki_parser_limits_recover_per_page() {
    let ambiguous = format!("{}</p>", "<p>text\n".repeat(1000));
    for marker in [":", ";", "*", "#"] {
        let deep = format!("{} list content.", marker.repeat(34));
        let pages = [
            ("First", "First paragraph.".to_string()),
            ("Deep list", deep),
            ("Ambiguous markup", ambiguous.clone()),
            ("Last", "Last paragraph with ''emphasis''.".to_string()),
        ];
        let body: String = pages
            .iter()
            .map(|(t, b)| {
                format!(
                    "<page><title>{t}</title><revision><text>{}</text></revision></page>",
                    xml_escape(b)
                )
            })
            .collect();
        let doc = convert_named(
            &converter(options()),
            "pages.xml.gz",
            gzip(format!("<mediawiki>{body}</mediawiki>").as_bytes()),
        )
        .unwrap();
        let texts = texts(&doc);
        let at = |s: &str| {
            texts
                .iter()
                .position(|t| t == s)
                .unwrap_or_else(|| panic!("{s}: {texts:?}"))
        };
        assert!(at("First") < at("Deep list"));
        assert!(at("Deep list") < at("Ambiguous markup"));
        assert!(at("Ambiguous markup") < at("Last"));
        at("First paragraph.");
        at(&format!("{} list content.", marker.repeat(2)));
        at(&ambiguous);
        assert!(doc
            .export_to_markdown()
            .contains("Last paragraph with *emphasis*."));
    }
}
