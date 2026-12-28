//! XHTML on its way to the HTML parser (#1508).
//!
//! The HTML backend reads every page with html5ever, by HTML's rules. Three
//! things mean something else in XML, and cost text there: `<script/>` is a
//! complete element in XML and an open one in HTML, which hides everything
//! up to a `</script>` that never comes (`<iframe/>`, `<title/>`, `<a/>` and
//! the rest swallow or wrap what follows likewise); a CDATA section is text
//! in XML and a comment in HTML; `<br></br>` is one line break in XML and
//! two in HTML.
//! [`to_html`] writes them the HTML way.
//!
//! It is a scan, not an XML parse: a page that declares XHTML is often not
//! well-formed, and one stray `&` must not bring the lost text back. Nothing
//! but those three constructs is touched, so a page without them is the same
//! page.

use std::borrow::Cow;

/// `html` as an HTML parser should read it: [`to_html`] when it declares
/// itself XHTML — an XML declaration, or the XHTML namespace on its root —
/// and as it is otherwise. In plain HTML a browser ignores the slash.
pub(crate) fn if_declared(html: &str) -> Cow<'_, str> {
    let root = cached_regex!(
        r#"(?is)^\s*(?:<!--.*?-->\s*|<!DOCTYPE[^>]*>\s*)*<html\b[^>]*\bxmlns\s*=\s*["']http://www\.w3\.org/1999/xhtml["']"#
    );
    let page = html.trim_start_matches('\u{feff}').trim_start();
    if page.starts_with("<?xml") || root.is_match(page) {
        to_html(html)
    } else {
        Cow::Borrowed(html)
    }
}

/// XHTML markup, a page or a piece of one, in HTML's syntax.
pub(crate) fn to_html(xhtml: &str) -> Cow<'_, str> {
    // What is matched only to be stepped over comes with the rest: a comment,
    // a processing instruction, a script's or stylesheet's body and a tag's
    // quoted attribute values may all hold what looks like markup.
    let token = cached_regex!(
        r#"(?isx)
        <!--.*?--> | <\?.*?\?>
        | <!\[CDATA\[ (?<cdata>.*?) \]\]>
        | <(?<empty>[a-z_][^\s/>"'<]*) (?<attrs>(?:[^<>"']|"[^"]*"|'[^']*')*?) /\s*>
        | <script\b (?:[^<>"']|"[^"]*"|'[^']*')* > .*? </script\s*>
        | <style\b (?:[^<>"']|"[^"]*"|'[^']*')* > .*? </style\s*>
        | <[a-z_] (?:[^<>"']|"[^"]*"|'[^']*')* >
        | (?<br></br\s*>)"#
    );
    token.replace_all(xhtml, |c: &regex::Captures| {
        if let Some(text) = c.name("cdata") {
            return text
                .as_str()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
        }
        match (c.name("empty"), c.name("br")) {
            (Some(name), _) if !is_void(name.as_str()) => {
                let name = name.as_str();
                format!("<{name}{}></{name}>", &c["attrs"])
            }
            (_, Some(_)) => String::new(),
            _ => c[0].to_string(),
        }
    })
}

/// An element HTML gives no end tag.
fn is_void(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

#[cfg(test)]
mod tests {
    use super::{if_declared, to_html};
    use crate::backend::{convert_html, NoFetch};

    #[test]
    fn what_xml_and_html_read_differently_is_written_the_html_way() {
        for (xhtml, html) in [
            ("<script src='x.js'/>a", "<script src='x.js'></script>a"),
            ("<iframe src=\"a>b\" />a", "<iframe src=\"a>b\" ></iframe>a"),
            ("<a id=\"p1\"/>a<td/>", "<a id=\"p1\"></a>a<td></td>"),
            ("a<br/><IMG src='x'/><hr />b", "a<br/><IMG src='x'/><hr />b"),
            ("a<br></br>b", "a<br>b"),
            (
                "<![CDATA[1 < 2 && <b/>]]>",
                "1 &lt; 2 &amp;&amp; &lt;b/&gt;",
            ),
        ] {
            assert_eq!(to_html(xhtml), html);
        }
        // Not markup, whatever it looks like.
        for same in [
            "<!-- <p/> <![CDATA[x]]> -->",
            "<?php '<p/>' ?>",
            "<script>if (a<b) w('<p/>')</script>",
            "<style>/* <p/> */</style>",
            "<p title=\"<i/>\">a &amp; b</p>",
            "1 < 2 / 3 > 1",
            "<p title='unclosed>é/ >",
        ] {
            assert_eq!(to_html(same), same);
        }
    }

    #[test]
    fn plain_html_is_left_alone() {
        for html in [
            "<!DOCTYPE html><html><body><p/>a</body></html>",
            "<html><body><svg xmlns=\"http://www.w3.org/1999/xhtml\"/><p/></body></html>",
        ] {
            assert_eq!(if_declared(html), html);
        }
    }

    /// The issue's files, and one that is not well-formed.
    #[test]
    fn a_self_closed_element_does_not_swallow_the_page() {
        let xml = "<?xml version=\"1.0\"?>\n";
        let open = "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"x.dtd\">\n<html lang=\"en\" xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>Page</title>";
        for (head, body, expected) in [
            (
                "<script type=\"module\" src=\"x.js\"/>",
                "<h1>Title</h1><p>Body text.</p>",
                "# Title\n\nBody text.",
            ),
            (
                "",
                "<h1>Title</h1><p>Before <iframe src=\"v.html\"/> after.</p><p>Last paragraph.</p>",
                "# Title\n\nBefore after.\n\nLast paragraph.",
            ),
            (
                "",
                "<h1>Title</h1><p><![CDATA[Rule 1 < 2]]> holds.</p>",
                "# Title\n\nRule 1 &lt; 2 holds.",
            ),
            (
                "<script src=\"x.js\"/>",
                "<h1>Title</h1><p>AT&T<br>a<p>b",
                "# Title\n\nAT&amp;T  \na\n\nb",
            ),
        ] {
            for prolog in [xml, "", "\u{feff}"] {
                let page = format!("{prolog}{open}{head}</head><body>{body}</body></html>");
                let doc = convert_html("t", &page, &NoFetch);
                assert_eq!(doc.export_to_markdown().trim(), expected, "{page}");
            }
        }
    }
}
