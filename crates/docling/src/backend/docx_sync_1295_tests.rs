//! The DOCX cases of the 2026-12 upstream sync (#1295), ported from
//! docling's `tests/test_backend_msword_heading_numbers.py` (docling#5555),
//! `test_backend_msword_outline.py` (docling#5522) and
//! `test_backend_msword.py` (docling#5461). Each test asserts on both walks:
//! the flat chain through the Markdown, the item tree through the JSON.

use serde_json::Value;

use super::docx_sync_tests::{convert, docx, json, p, W};

const STYLES_REL: &str = r#"<Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#;
const NUMBERING_REL: &str = r#"<Relationship Id="rIdN" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>"#;
const NUM_ID: u32 = 91;

/// Upstream's `_numbered_headings_docx`: `Heading N` styles numbered by one
/// definition — level N-1 of `levels` (`(numFmt, lvlText)`; `None` leaves
/// `w:lvlText` out), `starts` overriding a level's `w:start` — and the
/// `headings` as `(text, heading level)`, 0 meaning a body paragraph.
fn numbered_headings(
    levels: &[(&str, Option<&str>)],
    headings: &[(&str, u8)],
    starts: &[(usize, i64)],
) -> Vec<u8> {
    let mut lvls = String::new();
    for (ilvl, (fmt, text)) in levels.iter().enumerate() {
        let start = starts.iter().find(|s| s.0 == ilvl).map_or(1, |s| s.1);
        let text = text.map_or(String::new(), |t| format!(r#"<w:lvlText w:val="{t}"/>"#));
        lvls += &format!(
            r#"<w:lvl w:ilvl="{ilvl}"><w:start w:val="{start}"/><w:numFmt w:val="{fmt}"/>{text}</w:lvl>"#
        );
    }
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W}"><w:abstractNum w:abstractNumId="90">{lvls}</w:abstractNum><w:num w:numId="{NUM_ID}"><w:abstractNumId w:val="90"/></w:num></w:numbering>"#
    );
    let mut styles = String::from(
        r#"<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>"#,
    );
    for n in 1..=3 {
        let num = if n <= levels.len() {
            format!(
                r#"<w:numPr><w:ilvl w:val="{}"/><w:numId w:val="{NUM_ID}"/></w:numPr>"#,
                n - 1
            )
        } else {
            String::new()
        };
        styles += &format!(
            r#"<w:style w:type="paragraph" w:styleId="Heading{n}"><w:name w:val="heading {n}"/><w:basedOn w:val="Normal"/><w:pPr>{num}<w:outlineLvl w:val="{}"/></w:pPr></w:style>"#,
            n - 1
        );
    }
    let styles = format!(r#"<w:styles xmlns:w="{W}">{styles}</w:styles>"#);
    let body: String = headings
        .iter()
        .map(|(text, level)| match level {
            0 => p(text),
            l => format!(
                r#"<w:p><w:pPr><w:pStyle w:val="Heading{l}"/></w:pPr><w:r><w:t xml:space="preserve">{text}</w:t></w:r></w:p>"#
            ),
        })
        .collect();
    docx(
        &body,
        &format!("{STYLES_REL}{NUMBERING_REL}"),
        &[
            ("word/styles.xml", styles),
            ("word/numbering.xml", numbering),
        ],
    )
}

/// The section headers of the JSON (the tree) and of the Markdown (the flat
/// chain), each in document order; asserted equal, then returned once.
fn heading_texts(bytes: Vec<u8>) -> Vec<String> {
    let doc = convert(bytes);
    let tree: Vec<String> = json(&doc)["texts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["label"] == "section_header")
        .map(|t| t["text"].as_str().unwrap().to_string())
        .collect();
    let flat: Vec<String> = doc
        .export_to_markdown()
        .lines()
        .filter(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .collect();
    assert_eq!(tree, flat, "the walks disagree");
    tree
}

#[test]
fn heading_number_keeps_the_text_of_the_level_template() {
    let got = heading_texts(numbered_headings(
        &[
            ("decimal", Some("%1")),
            ("decimal", Some("1.1.%2")),
            ("decimal", Some("1.1.%2.%3")),
        ],
        &[
            ("Purpose", 2),
            ("Scope", 2),
            ("Vessels", 3),
            ("Offices", 3),
            ("Language", 2),
            ("Records", 3),
        ],
        &[],
    ));
    assert_eq!(
        got,
        [
            "1.1.1 Purpose",
            "1.1.2 Scope",
            "1.1.2.1 Vessels",
            "1.1.2.2 Offices",
            "1.1.3 Language",
            "1.1.3.1 Records",
        ]
    );
}

#[test]
fn heading_number_reads_one_digit_after_the_percent_sign() {
    let got = heading_texts(numbered_headings(
        &[
            ("none", Some("13.1")),
            ("decimal", Some("%113.1.%2")),
            ("decimal", Some("%113.1.%2.%3")),
        ],
        &[
            ("Objectives", 2),
            ("Governance", 2),
            ("Leadership", 3),
            ("Policy", 3),
        ],
        &[(0, 20)],
    ));
    assert_eq!(
        got,
        [
            "13.1.1 Objectives",
            "13.1.2 Governance",
            "13.1.2.1 Leadership",
            "13.1.2.2 Policy",
        ]
    );
}

#[test]
fn heading_number_keeps_a_word_in_the_level_template() {
    let got = heading_texts(numbered_headings(
        &[("decimal", Some("Chapter %1:")), ("decimal", Some("%1.%2"))],
        &[
            ("Safety", 1),
            ("Drills", 2),
            ("Navigation", 1),
            ("Passage plan", 2),
        ],
        &[],
    ));
    assert_eq!(
        got,
        [
            "Chapter 1: Safety",
            "1.1 Drills",
            "Chapter 2: Navigation",
            "2.1 Passage plan",
        ]
    );
}

#[test]
fn heading_number_names_only_the_levels_in_the_template() {
    let got = heading_texts(numbered_headings(
        &[("decimal", Some("%1")), ("decimal", Some("%2"))],
        &[
            ("Deck", 1),
            ("Mooring", 2),
            ("Anchoring", 2),
            ("Engine", 1),
            ("Fuel", 2),
        ],
        &[],
    ));
    assert_eq!(
        got,
        ["1 Deck", "1 Mooring", "2 Anchoring", "2 Engine", "1 Fuel"]
    );
}

#[test]
fn heading_number_uses_the_number_format_of_each_level() {
    let got = heading_texts(numbered_headings(
        &[
            ("upperLetter", Some("%1")),
            ("decimal", Some("%1.%2")),
            ("lowerRoman", Some("%1.%2.%3")),
        ],
        &[
            ("Annex", 1),
            ("Forms", 2),
            ("Checklists", 2),
            ("Bridge", 3),
            ("Engine room", 3),
            ("Second annex", 1),
            ("Contacts", 2),
        ],
        &[],
    ));
    assert_eq!(
        got,
        [
            "A Annex",
            "A.1 Forms",
            "A.2 Checklists",
            "A.2.i Bridge",
            "A.2.ii Engine room",
            "B Second annex",
            "B.1 Contacts",
        ]
    );
}

#[test]
fn heading_number_shows_the_start_value_of_a_level_without_a_heading() {
    let got = heading_texts(numbered_headings(
        &[
            ("decimal", Some("Part %1")),
            ("decimal", Some("Part %1, section %2")),
        ],
        &[("Scope", 2), ("Terms", 2)],
        &[(0, 4)],
    ));
    assert_eq!(got, ["Part 4, section 1 Scope", "Part 4, section 2 Terms"]);
}

#[test]
fn heading_number_starts_a_skipped_level_again_after_its_parent() {
    let got = heading_texts(numbered_headings(
        &[
            ("decimal", Some("%1")),
            ("decimal", Some("%2")),
            ("decimal", Some("%2.%3")),
        ],
        &[
            ("Deck", 1),
            ("Mooring", 2),
            ("Anchoring", 2),
            ("Lines", 2),
            ("Ropes", 3),
            ("Engine", 1),
            ("Wires", 3),
        ],
        &[],
    ));
    assert_eq!(
        got,
        [
            "1 Deck",
            "1 Mooring",
            "2 Anchoring",
            "3 Lines",
            "3.1 Ropes",
            "2 Engine",
            "1.1 Wires",
        ]
    );
}

#[test]
fn heading_template_without_a_placeholder_is_the_heading_number() {
    let got = heading_texts(numbered_headings(
        &[("decimal", Some("Annex")), ("decimal", Some(""))],
        &[("Deck", 1), ("Mooring", 2), ("Engine", 1)],
        &[],
    ));
    assert_eq!(got, ["Annex Deck", "Mooring", "Annex Engine"]);
}

#[test]
fn heading_level_without_a_template_shows_no_number() {
    let got = heading_texts(numbered_headings(
        &[("decimal", None)],
        &[("Deck", 1), ("Engine", 1)],
        &[],
    ));
    assert_eq!(got, ["Deck", "Engine"]);
}

#[test]
fn plain_decimal_template_gives_the_counters_joined_with_dots() {
    let got = heading_texts(numbered_headings(
        &[("decimal", Some("%1.")), ("decimal", Some("%1.%2."))],
        &[
            ("Deck", 1),
            ("Mooring", 2),
            ("Anchoring", 2),
            ("Engine", 1),
            ("Fuel", 2),
        ],
        &[],
    ));
    assert_eq!(
        got,
        [
            "1 Deck",
            "1.1 Mooring",
            "1.2 Anchoring",
            "2 Engine",
            "2.1 Fuel"
        ]
    );
}

#[test]
fn heading_without_a_number_stays_between_template_numbers() {
    let got = heading_texts(numbered_headings(
        &[
            ("decimal", Some("%1")),
            ("decimal", Some("1.1.%2")),
            ("none", Some("")),
        ],
        &[("Purpose", 2), ("Note", 3), ("Body text.", 0), ("Scope", 2)],
        &[],
    ));
    assert_eq!(got, ["1.1.1 Purpose", "Note", "1.1.2 Scope"]);
}

/// docling#5522 (`test_empty_headings_preserve_parent_chunk_headings_and_list`):
/// empty headings make no item, keep the body under the last real heading
/// and do not split a list.
#[test]
fn empty_headings_preserve_parent_and_list() {
    let heading = |l: u8, t: &str| {
        format!(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading{l}"/></w:pPr><w:r><w:t xml:space="preserve">{t}</w:t></w:r></w:p>"#
        )
    };
    let bullet = |t: &str| {
        format!(
            r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>{t}</w:t></w:r></w:p>"#
        )
    };
    let body = [
        heading(1, "Introduction"),
        heading(2, ""),
        heading(2, "   "),
        p("Body text."),
        bullet("Item 1"),
        heading(2, ""),
        bullet("Item 2"),
    ]
    .concat();
    let styles = format!(
        r#"<w:styles xmlns:w="{W}"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style><w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/></w:style></w:styles>"#
    );
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W}"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="&#8226;"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#
    );
    let doc = convert(docx(
        &body,
        &format!("{STYLES_REL}{NUMBERING_REL}"),
        &[
            ("word/styles.xml", styles),
            ("word/numbering.xml", numbering),
        ],
    ));
    let v = json(&doc);
    let texts = v["texts"].as_array().unwrap();
    let headers: Vec<&str> = texts
        .iter()
        .filter(|t| t["label"] == "section_header")
        .map(|t| t["text"].as_str().unwrap())
        .collect();
    assert_eq!(headers, ["Introduction"]);
    let resolve = |r: &Value| -> Value {
        let path = r["$ref"].as_str().unwrap();
        let mut parts = path.trim_start_matches("#/").split('/');
        let (kind, idx) = (parts.next().unwrap(), parts.next());
        match idx {
            Some(i) => v[kind][i.parse::<usize>().unwrap()].clone(),
            None => v[kind].clone(),
        }
    };
    let body_text = texts.iter().find(|t| t["text"] == "Body text.").unwrap();
    assert_eq!(resolve(&body_text["parent"])["text"], "Introduction");
    let items: Vec<&Value> = texts.iter().filter(|t| t["label"] == "list_item").collect();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["parent"], items[1]["parent"], "one list");
    // The flat chain: no empty heading, and the two items in one list.
    let md = doc.export_to_markdown();
    assert_eq!(md, "## Introduction\n\nBody text.\n\n- Item 1\n- Item 2\n");
}

/// docling#5522 (`test_empty_numbered_headings_do_not_advance_numbering`).
#[test]
fn empty_numbered_headings_do_not_advance_numbering() {
    let got = heading_texts(numbered_headings(
        &[("decimal", Some("%1."))],
        &[("First", 1), ("", 1), ("   ", 1), ("Second", 1)],
        &[],
    ));
    assert_eq!(got, ["1 First", "2 Second"]);
}

/// docling#5461 (`test_image_paragraph_keeps_symbols_and_equations`): an
/// image does not hide a paragraph whose only text is a `w:sym` or an
/// `m:oMath`; a text box's equation stays its own paragraph's.
#[test]
fn image_paragraph_keeps_symbols_and_equations() {
    const M: &str = "http://schemas.openxmlformats.org/officeDocument/2006/math";
    const V: &str = "urn:schemas-microsoft-com:vml";
    let image = r#"<w:r><w:pict><v:shape style="width:10pt;height:10pt"><v:imagedata r:id="rIdImg"/></v:shape></w:pict></w:r>"#;
    for (content, want_label, want_text) in [
        (
            r#"<w:r><w:sym w:font="Symbol" w:char="F061"/></w:r>"#,
            "text",
            "\u{3b1}",
        ),
        (
            r#"<m:oMath><m:r><m:t>x=1</m:t></m:r></m:oMath>"#,
            "formula",
            "x=1",
        ),
    ] {
        let body = format!(r#"<w:p xmlns:v="{V}" xmlns:m="{M}">{image}{content}</w:p>"#);
        let doc = convert(docx(
            &body,
            r#"<Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/missing.png"/>"#,
            &[],
        ));
        let v = json(&doc);
        assert!(
            !v["pictures"].as_array().unwrap().is_empty(),
            "{want_text}: a picture"
        );
        let n = v["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["label"] == want_label && t["text"] == want_text)
            .count();
        assert_eq!(n, 1, "{want_text}: {}", v["texts"]);
        let md = doc.export_to_markdown();
        assert!(md.contains(want_text), "{want_text}: {md}");
    }
    // A text box's equation inside the image paragraph: one formula, not a
    // second one for the anchoring paragraph.
    let body = format!(
        r#"<w:p xmlns:v="{V}" xmlns:m="{M}">{image}<w:r><w:pict><v:shape style="width:144pt;height:72pt"><v:textbox><w:txbxContent><w:p><m:oMath><m:r><m:t>x=1</m:t></m:r></m:oMath></w:p></w:txbxContent></v:textbox></v:shape></w:pict></w:r></w:p>"#
    );
    let doc = convert(docx(
        &body,
        r#"<Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/missing.png"/>"#,
        &[],
    ));
    let v = json(&doc);
    let formulas: Vec<&str> = v["texts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["label"] == "formula")
        .map(|t| t["text"].as_str().unwrap())
        .collect();
    assert_eq!(formulas, ["x=1"]);
}
