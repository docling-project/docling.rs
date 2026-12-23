//! Ports of the renderer- and tokenizer-level cases of upstream's
//! `tests/test_backend_mediawiki.py` (docling#5536); the conversion-level
//! ones are in `tests/suite/mediawiki.rs`.

use super::render::{build_tree, render_wikitext};
use super::tokenizer::{TokenizeError, Tokenizer, MAX_WORK_PER_CHAR};
use super::*;

/// A revision timestamp's offset is matched with `\d`, which takes every
/// Unicode digit: `+٠٢٠٠` reached the parser with no ASCII digit in it and
/// `digits[..2]` panicked. It is no offset — the stamp does not parse.
#[test]
fn a_timestamp_offset_in_other_digits_does_not_parse() {
    assert_eq!(
        parse_timestamp("2026-01-02T03:04:05Z"),
        parse_timestamp("2026-01-02T03:04:05")
    );
    assert!(parse_timestamp("2026-01-02T03:04:05+02:00").is_some());
    assert_eq!(parse_timestamp("2026-01-02T03:04:05+٠٢٠٠"), None);
    assert_eq!(parse_timestamp("2026-01-02T03:04:05+٠٢:٠٠"), None);
    assert_eq!(parse_timestamp("٢٠٢٦-٠١-٠٢"), None);
}

fn render(source: &str, mode: ReferenceMode) -> String {
    let (tokens, _) = Tokenizer::tokenize(source, MAX_WORK_PER_CHAR, None).expect("tokenize");
    let tree = build_tree(tokens).expect("tree");
    let mut budget = ReferenceBudget {
        limit: 16 * 1024 * 1024,
        used: 0,
    };
    render_wikitext(&tree, None, mode, true, true, &mut budget).expect("render")
}

fn work(source: &str) -> usize {
    Tokenizer::tokenize(source, MAX_WORK_PER_CHAR, None)
        .expect("tokenize")
        .1
}

#[test]
fn reference_groups_and_forward_definitions() {
    let source = "One<ref name=\"later\"/> two<ref group=\"note\">A note</ref>\n\
three<ref name=\"later\"/> unresolved<ref name=\"missing\"/>.\n\
== Notes ==\n\
{{reflist|group=note}}\n\
== References ==\n\
<references><ref name=\"later\">A source</ref></references>";
    let html = render(source, ReferenceMode::List);
    assert_eq!(html.matches("<sup>[1]</sup>").count(), 2, "{html}");
    assert!(html.contains("<sup>[note 1]</sup>"), "{html}");
    assert!(!html.contains("missing"), "{html}");
    assert_eq!(html.matches("<li>A source</li>").count(), 1, "{html}");
    assert_eq!(html.matches("<li>A note</li>").count(), 1, "{html}");
    assert!(html.find("<h2>Notes</h2>") < html.find("<li>A note</li>"));
    assert!(html.find("<h2>References</h2>") < html.find("<li>A source</li>"));
}

#[test]
fn headings_before_lists_and_empty_descendants() {
    let html = render(
        "== Parent ==\n=== Empty ===\n=== Populated ===\n* Item\n== Final ==",
        ReferenceMode::Omit,
    );
    assert!(!html.contains("Empty") && !html.contains("Final"), "{html}");
    assert!(html.find("<h2>Parent</h2>").unwrap() < html.find("<h3>Populated</h3>").unwrap());
    assert!(html.find("<h3>Populated</h3>").unwrap() < html.find("<ul>").unwrap());
}

#[test]
fn emphasis_keeps_inline_boundaries_and_other_styles() {
    let source = "<b>one</b> <span><b>two</b></span> <a href='/x'><b>link</b></a><br><b>next</b>";
    assert_eq!(
        render(source, ReferenceMode::Omit),
        "<p><b>one two</b> <a href=\"/x\"><b>link</b></a><br><b>next</b></p>"
    );
}

#[test]
fn structure_renders_like_upstream() {
    let html = render(
        "A line with ''emphasis'', '''bold''', and [[Target page|a link]].\n\n== Topic ==\n\n\
# First\n#* Nested\n# Second\n\n{| class=\"wikitable\"\n|+ Values\n! Left !! Right\n|-\n\
| One || Two\n|}\n\n{{Box|text={{Nested|x}}}}<nowiki>[[literal]]</nowiki>\n",
        ReferenceMode::Omit,
    );
    assert_eq!(
        html,
        "<p>A line with <i>emphasis</i>, <b>bold</b>, and <a href=\"Target_page\">a link</a>.</p>\
<h2>Topic</h2><ol><li>First<ul><li>Nested</li></ul></li><li>Second</li></ol>\
<table><caption>Values</caption><tr><th> Left </th><th> Right\n</th></tr><tr><td> One </td><td> Two\n</td></tr></table>\
<p>[[literal]]</p>"
    );
}

#[test]
fn file_links_become_figures() {
    let html = render(
        "[[File:Sample.png|thumb|200px|A [[Topic|link]] <nowiki>|</nowiki> a caption]]",
        ReferenceMode::Omit,
    );
    assert_eq!(
        html,
        "<figure><img alt=\"Sample.png\"><figcaption>A <a href=\"Topic\">link</a> | a caption</figcaption></figure>"
    );
}

#[test]
fn math_code_and_entities() {
    assert_eq!(
        render("Before <math>x^2</math> after.", ReferenceMode::Omit),
        "<p>Before <span data-math-tex=\"x^2\">x^2</span> after.</p>"
    );
    assert_eq!(
        render(
            "<syntaxhighlight lang=\"python\">print(1)</syntaxhighlight>",
            ReferenceMode::Omit
        ),
        "<pre class=\"language-python\">print(1)</pre>"
    );
    assert_eq!(
        render("A &amp; B &#00065; &#x42; &unknown;", ReferenceMode::Omit),
        "<p>A &amp; B A B &amp;unknown;</p>"
    );
}

#[test]
fn quote_state_is_line_scoped() {
    let html = render(
        "''[[The Daily Telegraph]]'''s text.\n\n== New section ==\n\nNormal text and ''real italics''.",
        ReferenceMode::Omit,
    );
    assert_eq!(
        html,
        // The normalizer closes emphasis at every other tag and reopens it
        // inside: upstream's `[*The Daily Telegraph*](…)`.
        "<p><a href=\"The_Daily_Telegraph\"><i>The Daily Telegraph</i></a>'s text.</p>\
<h2>New section</h2><p>Normal text and <i>real italics</i>.</p>"
    );
}

#[test]
fn incomplete_markup_work_grows_linearly() {
    for opener in [
        "<p>text\n",
        "<small>text\n",
        "<a ",
        "[https://example.com ",
        "{{{key|",
        "{|\n",
        "{{name|[[",
        "<!--",
    ] {
        let one = work(&opener.repeat(1000));
        let two = work(&opener.repeat(2000));
        assert!(two <= 2 * one + 16, "{opener:?}: {one} → {two}");
    }
}

#[test]
fn ambiguous_markup_hits_the_work_limit() {
    let source = format!("{}</p>", "<p>text\n".repeat(1000));
    assert!(matches!(
        Tokenizer::tokenize(&source, MAX_WORK_PER_CHAR, None),
        Err(TokenizeError::WorkLimit)
    ));
}

#[test]
fn unrelated_tag_closers_are_skipped() {
    let one = work(&format!("{}</different>", "<p>text\n".repeat(1000)));
    let two = work(&format!("{}</different>", "<p>text\n".repeat(2000)));
    assert!(two <= 2 * one, "{one} → {two}");
}

#[test]
fn xml_reader_checks_limits_and_skips_unknown_elements() {
    let err = read_wiki_pages("<mediawiki><page><revision><text>0123456789", 8).unwrap_err();
    assert!(err.to_string().contains("max_page_chars"), "{err}");
    for (prefix, field) in [
        ("<siteinfo><base>", "base"),
        ("<page><title>", "title"),
        ("<page><revision><timestamp>", "timestamp"),
        ("<page><revision><id>", "id"),
        ("<page><revision><model>", "model"),
        ("<page><revision><content><role>", "role"),
        ("<page><revision><content><model>", "model"),
    ] {
        let xml = format!("<mediawiki>{prefix}{}", "x".repeat(8193));
        let err = read_wiki_pages(&xml, 16).unwrap_err().to_string();
        assert!(
            err.contains(&format!("'{field}'")) && err.contains("metadata limit"),
            "{err}"
        );
    }
    let ignored = "<unknown/>".repeat(2000);
    let xml = format!(
        "<mediawiki><siteinfo><base>https://wiki.example/wiki/Main_Page</base>{ignored}</siteinfo>\
<page><title>Article</title><revision><text>Article text.</text>{ignored}</revision></page></mediawiki>"
    );
    assert_eq!(
        read_wiki_pages(&xml, 16).unwrap(),
        vec![WikiPage {
            title: "Article".into(),
            wikitext: "Article text.".into(),
            wiki_base: Some("https://wiki.example/wiki/".into()),
        }]
    );
}

#[test]
fn xml_reader_takes_the_latest_main_slot_revision() {
    let xml = "<mediawiki xmlns=\"http://www.mediawiki.org/xml/export-0.11/\">\
<page><title>A</title>\
<revision><id>2</id><timestamp>2025-01-02T00:00:00Z</timestamp><text>New</text></revision>\
<revision><id>1</id><timestamp>2025-01-01T00:00:00Z</timestamp><text>Old</text></revision></page>\
<page><title>B</title><revision><content><role>other</role><text>Other</text></content>\
<content><role>main</role><model>wikitext</model><text>Main</text></content></revision></page>\
<page><title>C</title><revision><id>2</id><text deleted=\"deleted\">Gone</text></revision>\
<revision><id>1</id><text>Superseded</text></revision></page></mediawiki>";
    let pages = read_wiki_pages(xml, 1000).unwrap();
    let got: Vec<(&str, &str)> = pages
        .iter()
        .map(|p| (p.title.as_str(), p.wikitext.as_str()))
        .collect();
    assert_eq!(got, vec![("A", "New"), ("B", "Main")]);
}

#[test]
fn recognizes_exports_and_tar_headers() {
    assert!(is_mediawiki_xml(
        b"<?xml version=\"1.0\"?>\n<mediawiki xmlns=\"http://www.mediawiki.org/xml/export-0.11/\">"
    ));
    assert!(is_mediawiki_xml(b"<mediawiki><page>"));
    assert!(is_mediawiki_xml(
        b"<!DOCTYPE mediawiki [<!ENTITY a \"b\">]><mediawiki/>"
    ));
    assert!(!is_mediawiki_xml(b"<root>Other XML</root>"));
    assert!(!is_mediawiki_xml(b"<mediawiki xmlns=\"urn:other\"/>"));
    let mut fake = b"Article text.<!--".to_vec();
    fake.resize(257, b' ');
    fake.extend_from_slice(b"ustar-->");
    fake.resize(600, b' ');
    assert!(!is_tar_header(&fake));
    let mut header = vec![0u8; 512];
    header[..12].copy_from_slice(b"article.wiki");
    header[257..262].copy_from_slice(b"ustar");
    header[148..156].copy_from_slice(b"        ");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    assert!(is_tar_header(&header));
}
