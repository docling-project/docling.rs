//! EPUB backend — a port of docling's `EpubDocumentBackend`.
//!
//! EPUB is a ZIP of XHTML. `META-INF/container.xml` points at the OPF package;
//! the OPF's `<spine>` gives the reading order over `<manifest>` items. Each
//! spine document's `<body>` is concatenated into one HTML document (internal
//! `*.xhtml#anchor` links rewritten to `#anchor`) which is then converted by the
//! HTML backend — exactly docling's approach.

use std::collections::HashMap;

use roxmltree::Document;

use crate::backend::images::ImagePolicy;
use crate::backend::ooxml::{self, Package};
use crate::backend::{
    html::convert_html_with, maybe_prerender_html, DeclarativeBackend, MapImageResolver, NoFetch,
};
use crate::error::ConversionError;
use crate::source::SourceDocument;
use docling_core::{DoclingDocument, PictureImage};

#[derive(Default)]
pub struct EpubBackend {
    /// Under [`ImageSources::Embedded`] and above, `<img>` sources are read
    /// out of the EPUB archive and embedded as [`PictureImage`]s (the
    /// analogue of docling's image fetch; #646 — an archive entry is a part
    /// of the same container, no filesystem or network is touched).
    pub images: ImagePolicy,
    /// Pre-render the concatenated spine HTML in a headless browser first
    /// (mirrors [`crate::DocumentConverter::use_web_browser`]).
    pub use_web_browser: bool,
}

impl DeclarativeBackend for EpubBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let mut pkg = Package::open(&source.bytes)
            .ok_or_else(|| ConversionError::Parse("epub: not a zip".into()))?;
        // docling#5602: the package limits the other OOXML-style readers
        // apply (EPUB never checked them), and the spine counted once per
        // entry — a chapter listed 10 000 times is read 10 000 times.
        let limits = super::ooxml::PackageLimits::from_env();
        pkg.check_limits(&limits)
            .map_err(|e| ConversionError::with_source("epub", e))?;

        let container = pkg
            .read("META-INF/container.xml")
            .ok_or_else(|| ConversionError::Parse("epub: no container.xml".into()))?;
        let (opf_path, opf) = read_package_document(&mut pkg, &container)?;
        let opf_dir = opf_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");

        let spine =
            spine_files(&opf, opf_dir).map_err(|e| ConversionError::Parse(format!("epub: {e}")))?;
        pkg.check_reference_total(&spine, &limits)
            .map_err(|e| ConversionError::with_source("epub", e))?;

        let mut combined =
            String::from("<!DOCTYPE html><html><head><meta charset=\"utf-8\"/></head><body>");
        let body_re = cached_regex!(r"(?is)<body[^>]*>(.*?)</body>");
        // Images extracted from the archive, keyed by their resolved in-archive
        // path (which each `<img src>` is rewritten to during concatenation).
        let mut images: HashMap<String, PictureImage> = HashMap::new();
        for file in &spine {
            let Some(xhtml) = read_content(&mut pkg, file) else {
                continue;
            };
            // Before the bodies are joined: a `<script/>` HTML's rules leave
            // open hides every later chapter (#1508).
            let xhtml = super::xhtml::to_html(&xhtml);
            let body = body_re
                .captures(&xhtml)
                .map(|c| c[1].to_string())
                .unwrap_or_else(|| xhtml.into_owned());
            let body = rewrite_internal_links(&body);
            // Each `<img src>` is relative to *this* spine file's directory, so
            // resolve + extract here, before the bodies are flattened together.
            let body = if self.images.sources.embedded() {
                let dir = file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                extract_images(&body, dir, &mut pkg, &mut images)
            } else {
                body.into_owned()
            };
            combined.push('\n');
            combined.push_str(&body);
        }
        combined.push_str("\n</body></html>");

        let combined = maybe_prerender_html(&combined, self.use_web_browser)?;
        // docling's `infer_furniture=False` (#1506): what comes before a web
        // page's first heading is site navigation, what comes before a book's
        // is the book — a dedication, an untitled first chapter.
        let doc = if self.images.sources.embedded() {
            let resolver = MapImageResolver::new(images, &self.images);
            convert_html_with(&source.name, &combined, &resolver, false)
        } else {
            convert_html_with(&source.name, &combined, &NoFetch, false)
        };
        Ok(doc)
    }
}

/// A link into another content document is reduced to its anchor: the file
/// it names is merged into this one. A content document is XHTML by its
/// manifest media-type, not its name, so `.xht`, `.htm` and `.html`
/// (Calibre's choice) count too (docling#4293); a link with a scheme or a
/// protocol-relative one belongs to a host and is left alone. An attribute
/// value is as legal in single quotes as in double ones, so both are matched
/// and the link keeps its own quote (docling#5170) — the `regex` crate has no
/// backreference for upstream's `(["'])…\1`, hence one alternative per quote.
///
/// Only inside start tags (docling#5227, #1181): a book about HTML shows
/// `href="chapter2.xhtml#note2"` in its listings and prose, where `<` is
/// escaped but the quotes are not, and rewriting the text there showed the
/// reader a link the book does not hold.
fn rewrite_internal_links(body: &str) -> std::borrow::Cow<'_, str> {
    let link_re = cached_regex!(
        r#"href=(?:"([^"]*\.(?:xhtml|xht|html?))(#[^"]*)"|'([^']*\.(?:xhtml|xht|html?))(#[^']*)')"#
    );
    START_TAG.replace_all(body, |tag: &regex::Captures| {
        link_re
            .replace_all(&tag[0], |caps: &regex::Captures| {
                let (q, file, frag) = match caps.get(1) {
                    Some(file) => ('"', file.as_str(), &caps[2]),
                    None => ('\'', &caps[3], &caps[4]),
                };
                if is_external_href(file) {
                    caps[0].to_string()
                } else {
                    format!("href={q}{frag}{q}")
                }
            })
            .into_owned()
    })
}

/// upstream's `_START_TAG`: a start tag, its attribute values quoted either
/// way and free to hold `>`.
static START_TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"<[A-Za-z](?:[^<>"']|"[^"<]*"|'[^'<]*')*>"#).expect("start tag regex")
});

/// The archive path an image `src` names, relative to the content document
/// in `dir` (docling#4636 / docling#4602, #1181): a src with a scheme
/// (`cid:`, `data:`, `https:`), a `//host` or no path (`#top`) is left as
/// is (`None`); otherwise the query and fragment are dropped, the path is
/// percent-decoded once (`map%231.png` → `map#1.png`, `%2520` → `%20`) and
/// resolved against `dir`.
fn archive_image_key(dir: &str, src: &str) -> Option<String> {
    if is_external_href(src) {
        return None;
    }
    let path = src.split(['?', '#']).next().unwrap_or("");
    if path.is_empty() {
        return None;
    }
    Some(ooxml::resolve(dir, &percent_decode(path)))
}

/// Rewrite each in-archive `<img src>` in `body` to its resolved archive path and
/// read the image bytes into `images`. `data:`/remote sources are left untouched
/// (they stay placeholders for EPUB). `dir` is the spine file's directory.
/// A spine content document as text: UTF-8, or UTF-16 when it opens with a
/// Whether an href leaves the book: a scheme (`https:`, `mailto:`) or a
/// protocol-relative `//host` — upstream's `(?!\w+:|//)`.
fn is_external_href(href: &str) -> bool {
    if href.starts_with("//") {
        return true;
    }
    let scheme_len = href
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    scheme_len > 0 && href[scheme_len..].starts_with(':')
}

/// UTF-16 byte order mark (docling#4351 — `xhtml_data.decode("utf-8")` used to
/// drop such a file). The BOM itself is not part of the text.
fn read_content(pkg: &mut Package, path: &str) -> Option<String> {
    let text = decode_content(pkg.read_bytes(path)?)?;
    if let Err(e) = super::xml_depth::check(&text, path) {
        eprintln!("docling: {e}; part skipped");
        return None;
    }
    Some(text)
}

/// docling's `_decode_content_file`: UTF-16 behind a UTF-16 BOM, else UTF-8.
fn decode_content(bytes: Vec<u8>) -> Option<String> {
    Some(match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] | [0xFE, 0xFF, rest @ ..] => {
            let big_endian = bytes[0] == 0xFE;
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|c| {
                    if big_endian {
                        u16::from_be_bytes([c[0], c[1]])
                    } else {
                        u16::from_le_bytes([c[0], c[1]])
                    }
                })
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8(bytes).ok()?,
    })
}

fn extract_images(
    body: &str,
    dir: &str,
    pkg: &mut Package,
    images: &mut HashMap<String, PictureImage>,
) -> String {
    // An `<img>` start tag only, never text that looks like one
    // (docling#5227); its `src` in either quote style (docling#4602).
    let img_re = cached_regex!(r#"(?i)<img\b(?:[^<>"']|"[^"<]*"|'[^'<]*')*>"#);
    let src_re = cached_regex!(r#"(?is)\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
    img_re
        .replace_all(body, |caps: &regex::Captures| {
            let tag = &caps[0];
            let Some(raw) = src_re
                .captures(tag)
                .and_then(|m| m.get(1).or_else(|| m.get(2)))
                .map(|m| m.as_str().to_string())
            else {
                return tag.to_string();
            };
            let Some(archive_path) = archive_image_key(dir, &raw) else {
                return tag.to_string();
            };
            if !images.contains_key(&archive_path) {
                if let Some(pic) = pkg
                    .read_bytes(&archive_path)
                    .and_then(|bytes| ooxml::picture_image(&archive_path, bytes))
                {
                    images.insert(archive_path.clone(), pic);
                }
            }
            let escaped = archive_path.replace('&', "&amp;").replace('"', "&quot;");
            src_re
                .replace(tag, regex::NoExpand(&format!(r#"src="{escaped}""#)))
                .into_owned()
        })
        .into_owned()
}

/// The OPF package named by `container.xml`, with the archive path it was
/// read from: the literal `full-path` first, its percent-decoded spelling
/// only when no member has the literal name (docling#5442 — an archive
/// whose package really is `my%20book.opf` was unreadable since #5168's
/// decoding).
pub(crate) fn read_package_document<B: AsRef<[u8]>>(
    pkg: &mut Package<B>,
    container: &str,
) -> Result<(String, String), ConversionError> {
    let raw = rootfile_raw(container).map_err(|e| ConversionError::Parse(format!("epub: {e}")))?;
    if let Some(opf) = pkg.read(&raw) {
        return Ok((raw, opf));
    }
    let decoded = percent_decode(&raw);
    match pkg.read(&decoded) {
        Some(opf) => Ok((decoded, opf)),
        None => Err(ConversionError::Parse(format!("epub: missing {decoded}"))),
    }
}

/// Parse one of the package's own XML files (`container.xml`, the package
/// document). Some books declare a DOCTYPE there — OEB 1.2 packages always
/// do (`oebpkg12.dtd`), and a few EPUB 2 tools write one into
/// `container.xml` (#1607) — which roxmltree refuses by default; docling's
/// lxml and Pandoc read them. The DTD is external and never fetched, so
/// allowing it only lets the declaration through. No tool writes entity
/// declarations there, and an entity's content escapes the nesting cap the
/// part was checked against on `Package::read`: a file with one is still
/// refused, as the ODF reader does (#1546).
fn parse_package_xml(xml: &str) -> Result<Document<'_>, roxmltree::Error> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: !xml.contains("<!ENTITY"),
        ..Default::default()
    };
    Document::parse_with_options(xml, opts)
}

/// The `full-path` of the first `rootfile`, as written. A `container.xml`
/// that does not parse says so instead of "no rootfile" (#1607).
fn rootfile_raw(container: &str) -> Result<String, String> {
    let dom = parse_package_xml(container).map_err(|e| format!("container.xml: {e}"))?;
    dom.descendants()
        .find(|n| n.has_tag_name("rootfile"))
        .and_then(|n| n.attribute("full-path"))
        .map(str::to_string)
        .ok_or_else(|| "no rootfile".to_string())
}

/// `full-path` of the OPF package from `META-INF/container.xml`. It is a
/// URL (a relative IRI reference inside the container) while the archive
/// stores the literal file name, so its percent-escapes are decoded like the
/// manifest hrefs' (docling#5168): `OEBPS/my%20book.opf` names
/// `OEBPS/my book.opf`.
#[cfg(test)]
fn rootfile_path(container: &str) -> Option<String> {
    rootfile_raw(container).ok().as_deref().map(percent_decode)
}

/// Spine reading order resolved to archive paths (`opf_dir/href`).
fn spine_files(opf: &str, opf_dir: &str) -> Result<Vec<String>, String> {
    let dom = parse_package_xml(opf).map_err(|e| e.to_string())?;
    let mut id_to_href = std::collections::HashMap::new();
    for item in dom.descendants().filter(|n| n.has_tag_name("item")) {
        if let (Some(id), Some(href)) = (item.attribute("id"), item.attribute("href")) {
            // A manifest href is a URL while the archive stores the literal
            // file name, so percent-escapes are decoded here (docling#4199).
            id_to_href.insert(id.to_string(), percent_decode(href));
        }
    }
    let mut files = Vec::new();
    for itemref in dom.descendants().filter(|n| n.has_tag_name("itemref")) {
        if let Some(href) = itemref.attribute("idref").and_then(|id| id_to_href.get(id)) {
            // `posixpath.normpath(posixpath.join(opf_dir, href))` (docling#4261,
            // 2.129): an href that steps out of the package directory
            // (`../Text/ch1.xhtml` from `OEBPS/`) resolves to the archive
            // path it names instead of a literal `OEBPS/../Text/…` no entry
            // matches.
            files.push(normpath(&if opf_dir.is_empty() {
                href.clone()
            } else {
                format!("{opf_dir}/{href}")
            }));
        }
    }
    Ok(files)
}

/// Python's `posixpath.normpath`: collapse `//` and `.`, resolve `..` against
/// the preceding segment (a leading `..` that cannot be resolved is kept, as
/// is a leading `/`).
fn normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => match out.last() {
                Some(&last) if last != ".." => {
                    out.pop();
                }
                _ if absolute => {}
                _ => out.push(".."),
            },
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// Decode `%XX` escapes (UTF-8 bytes) in a manifest href — `urllib.parse.unquote`
/// for the escapes that matter to an archive path; a malformed escape is kept
/// verbatim, and invalid UTF-8 is replaced rather than rejected.
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use crate::backend::images::ImageSources;

    /// #1297 (docling#5602): a spine listing one chapter many times counts
    /// the chapter once per listing against `max_total_bytes`.
    #[test]
    fn repeated_spine_entries_count_once_per_reference() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("OEBPS/c.xhtml", opts).unwrap();
            std::io::Write::write_all(&mut zip, &[b'x'; 1000]).unwrap();
            zip.finish().unwrap();
        }
        let mut pkg = crate::backend::ooxml::Package::open(&buf.into_inner()).unwrap();
        let limits = crate::backend::ooxml::PackageLimits {
            max_member_bytes: 1 << 20,
            max_total_bytes: 10_000,
            max_members: 10,
        };
        assert_eq!(pkg.check_limits(&limits), Ok(()));
        let spine = |n: usize| vec!["OEBPS/c.xhtml".to_string(); n];
        assert_eq!(pkg.check_reference_total(&spine(10), &limits), Ok(()));
        let err = pkg.check_reference_total(&spine(11), &limits).unwrap_err();
        assert_eq!((err.limit, err.actual), (10_000, 11_000));
    }
    #[test]
    fn utf16_content_documents_decode_behind_their_bom() {
        // docling#4351: a UTF-16 content document used to be dropped.
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("<p>hé</p>".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(super::decode_content(le).as_deref(), Some("<p>hé</p>"));
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain("<p>x</p>".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(super::decode_content(be).as_deref(), Some("<p>x</p>"));
        assert_eq!(
            super::decode_content(b"<p>y</p>".to_vec()).as_deref(),
            Some("<p>y</p>")
        );
        assert_eq!(super::decode_content(vec![0xC3, 0x28]), None);
    }

    use super::*;

    /// docling#4261 (2.129): a manifest href stepping out of the OPF directory
    /// resolves like `posixpath.normpath`.
    #[test]
    fn manifest_hrefs_stepping_out_of_the_opf_dir_normalize() {
        assert_eq!(normpath("OEBPS/../Text/ch1.xhtml"), "Text/ch1.xhtml");
        assert_eq!(normpath("OEBPS/./a//b.xhtml"), "OEBPS/a/b.xhtml");
        assert_eq!(normpath("../x.xhtml"), "../x.xhtml");
        assert_eq!(normpath("a/.."), ".");
        let opf = r#"<package><manifest><item id="a" href="../Text/ch1.xhtml"/></manifest>
                     <spine><itemref idref="a"/></spine></package>"#;
        assert_eq!(
            spine_files(opf, "OEBPS").unwrap(),
            vec!["Text/ch1.xhtml".to_string()]
        );
    }

    /// docling#4199: manifest hrefs are URLs, the archive holds the literal
    /// names — `chapter%201.xhtml` is `chapter 1.xhtml` in the zip.
    #[test]
    fn manifest_hrefs_are_percent_decoded() {
        let opf = r#"<package xmlns="http://www.idpf.org/2007/opf">
            <manifest>
              <item id="a" href="chapter%201.xhtml"/>
              <item id="b" href="%C3%A9pilogue.xhtml"/>
              <item id="c" href="plain.xhtml"/>
              <item id="d" href="odd%2.xhtml"/>
            </manifest>
            <spine><itemref idref="a"/><itemref idref="b"/><itemref idref="c"/><itemref idref="d"/></spine>
          </package>"#;
        assert_eq!(
            spine_files(opf, "").unwrap(),
            vec![
                "chapter 1.xhtml",
                "\u{e9}pilogue.xhtml",
                "plain.xhtml",
                "odd%2.xhtml"
            ]
        );
    }

    #[test]
    fn spine_order_resolves_manifest_hrefs() {
        let opf = r#"<package xmlns="http://www.idpf.org/2007/opf">
            <manifest>
              <item id="c2" href="text/two.xhtml"/>
              <item id="c1" href="text/one.xhtml"/>
              <item id="css" href="x.css"/>
            </manifest>
            <spine><itemref idref="c1"/><itemref idref="c2"/></spine>
          </package>"#;
        // reading order follows the spine, not the manifest, with opf_dir joined
        assert_eq!(
            spine_files(opf, "epub").unwrap(),
            vec!["epub/text/one.xhtml", "epub/text/two.xhtml"]
        );
    }

    #[test]
    fn finds_opf_rootfile() {
        let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
            <rootfiles><rootfile full-path="epub/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
          </container>"#;
        assert_eq!(
            rootfile_path(container).as_deref(),
            Some("epub/content.opf")
        );
    }

    /// docling#4293: a cross-document link is reduced to its anchor whatever
    /// the content document's extension; a link to a host is left alone.
    #[test]
    fn internal_links_of_every_extension_become_anchors() {
        let fix = |html: &str| -> String { rewrite_internal_links(html).into_owned() };
        for ext in ["xhtml", "html", "htm", "xht"] {
            assert_eq!(
                fix(&format!("<a href=\"../text/ch2.{ext}#n1\">")),
                "<a href=\"#n1\">"
            );
        }
        assert_eq!(
            fix("<a href=\"https://example.com/page.html#about\">"),
            "<a href=\"https://example.com/page.html#about\">"
        );
        assert_eq!(
            fix("<a href=\"//example.com/page.html#about\">"),
            "<a href=\"//example.com/page.html#about\">"
        );
        assert_eq!(
            fix("<a href=\"mailto:a@example.com\">"),
            "<a href=\"mailto:a@example.com\">"
        );
    }

    #[test]
    fn extracts_archive_images_only_when_fetching() {
        use crate::format::InputFormat;
        use docling_core::{DoclingDocument, Node};

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/data/epub/sources/epub_purvis_poetry.epub"
        );
        // The corpus lives outside the packaged crate; skip if it isn't present.
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let src = SourceDocument::from_bytes("epub_purvis_poetry", InputFormat::Epub, bytes);

        let embedded = |doc: &DoclingDocument| {
            doc.nodes()
                .iter()
                .filter_map(|n| match n {
                    Node::Picture {
                        image: Some(img), ..
                    } => Some(img),
                    _ => None,
                })
                .cloned()
                .collect::<Vec<_>>()
        };

        // Default: pictures stay placeholders (no archive reads).
        let plain = EpubBackend::default().convert(&src).unwrap();
        assert!(embedded(&plain).is_empty());

        // Fetching: real image bytes are pulled out of the archive.
        let fetched = EpubBackend {
            images: ImagePolicy::new(ImageSources::Embedded),
            ..Default::default()
        }
        .convert(&src)
        .unwrap();
        let imgs = embedded(&fetched);
        assert!(!imgs.is_empty(), "expected extracted archive images");
        assert!(imgs
            .iter()
            .all(|img| img.width > 0 && img.height > 0 && !img.data.is_empty()));
    }

    /// An in-memory EPUB: `container.xml` naming `opf_ref`, the package
    /// stored at `opf_name`, and one spine item per `(file, body)`.
    fn build_epub(opf_ref: &str, opf_name: &str, chapters: &[(&str, &str)]) -> Vec<u8> {
        build_epub_with(opf_ref, opf_name, chapters, &[])
    }

    /// [`build_epub`] plus `files`, binary parts at their archive paths.
    fn build_epub_with(
        opf_ref: &str,
        opf_name: &str,
        chapters: &[(&str, &str)],
        files: &[(&str, &[u8])],
    ) -> Vec<u8> {
        use std::io::Write;
        let mut out = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in files {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        let mut put = |name: &str, body: &str| {
            w.start_file(name, opts).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        };
        put("mimetype", "application/epub+zip");
        put(
            "META-INF/container.xml",
            &format!(
                r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="{opf_ref}" media-type="application/oebps-package+xml"/></rootfiles></container>"#
            ),
        );
        let dir = opf_name.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let (mut manifest, mut spine) = (String::new(), String::new());
        for (i, (file, body)) in chapters.iter().enumerate() {
            manifest.push_str(&format!(
                r#"<item id="c{i}" href="{file}" media-type="application/xhtml+xml"/>"#
            ));
            spine.push_str(&format!(r#"<itemref idref="c{i}"/>"#));
            put(
                &format!("{dir}/{file}"),
                &format!(
                    r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body>{body}</body></html>"#
                ),
            );
        }
        put(
            opf_name,
            &format!(
                r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata/><manifest>{manifest}</manifest><spine>{spine}</spine></package>"#
            ),
        );
        w.finish().unwrap();
        out.into_inner()
    }

    fn png() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 3, image::Rgb([255, 0, 0]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// An EPUB converted with its archive images read.
    fn convert_epub_images(bytes: Vec<u8>) -> serde_json::Value {
        use crate::format::InputFormat;
        let src = SourceDocument::from_bytes("book", InputFormat::Epub, bytes);
        let doc = EpubBackend {
            images: ImagePolicy::new(ImageSources::Embedded),
            ..Default::default()
        }
        .convert(&src)
        .unwrap();
        serde_json::from_str(&doc.export_to_json()).unwrap()
    }

    fn json_texts(v: &serde_json::Value) -> Vec<String> {
        v["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["text"].as_str().unwrap().to_string())
            .collect()
    }

    fn pictures_with_data(v: &serde_json::Value) -> (usize, usize) {
        let pics = v["pictures"].as_array().unwrap();
        (
            pics.len(),
            pics.iter().filter(|p| p["image"].is_object()).count(),
        )
    }

    /// One chapter `Text/ch1.xhtml`: `Start.`, an image of `src`, `End.`;
    /// `archive_images` are PNGs under `OEBPS/`.
    fn one_image_epub(src: &str, archive_images: &[&str]) -> serde_json::Value {
        let png = png();
        let names: Vec<String> = archive_images
            .iter()
            .map(|n| format!("OEBPS/{n}"))
            .collect();
        let files: Vec<(&str, &[u8])> =
            names.iter().map(|n| (n.as_str(), png.as_slice())).collect();
        let body = format!(r#"<p>Start.</p><img src="{src}" alt="img"/><p>End.</p>"#);
        convert_epub_images(build_epub_with(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[("Text/ch1.xhtml", &body)],
            &files,
        ))
    }

    /// docling#4636 (#1181, `test_epub_image_source_ignores_query_and_fragment`):
    /// a query or fragment is not part of the file name; an escaped `#` is;
    /// the src is decoded once.
    #[test]
    fn image_source_ignores_query_and_fragment() {
        for (src, archive) in [
            ("../Images/map.png?v=1", "Images/map.png"),
            ("../Images/map.png#top", "Images/map.png"),
            ("../Images/map%231.png", "Images/map#1.png"),
            ("../Images/map%2520one.png", "Images/map%20one.png"),
        ] {
            let v = one_image_epub(src, &[archive]);
            assert_eq!(pictures_with_data(&v), (1, 1), "{src}");
            let texts = json_texts(&v);
            assert_eq!(texts.first().map(String::as_str), Some("Start."), "{src}");
            assert_eq!(texts.last().map(String::as_str), Some("End."), "{src}");
        }
    }

    /// `test_epub_image_source_that_is_not_a_relative_path_is_not_loaded`.
    #[test]
    fn image_source_that_is_not_a_relative_path_is_not_loaded() {
        for src in ["cid:foo.png", "foo://[bad/x.png", "#top"] {
            let v = one_image_epub(src, &["Text/foo.png", "Text/x.png", "Text/top"]);
            assert_eq!(pictures_with_data(&v).1, 0, "{src}");
            let texts = json_texts(&v);
            assert_eq!(texts.first().map(String::as_str), Some("Start."), "{src}");
            assert_eq!(texts.last().map(String::as_str), Some("End."), "{src}");
        }
    }

    /// docling#4602 (`test_epub_image_sources_in_either_quote_style_and_percent_escaped`).
    #[test]
    fn image_sources_in_either_quote_style_and_percent_escaped() {
        let png = png();
        let body = r#"<p>Cover.</p><img src="../Images/cover%20art.png" alt="cover"/><img src='../Images/map.png' alt='map'/>"#;
        let v = convert_epub_images(build_epub_with(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[("Text/ch1.xhtml", body)],
            &[
                ("OEBPS/Images/cover art.png", &png),
                ("OEBPS/Images/map.png", &png),
            ],
        ));
        assert_eq!(pictures_with_data(&v), (2, 2));
    }

    /// docling#5227 (`test_epub_image_source_rewrite_leaves_text_alone`): only
    /// an image src of the markup is resolved, not one in a code listing.
    #[test]
    fn image_source_rewrite_leaves_text_alone() {
        let png = png();
        let body = r#"<pre><code>&lt;img src="../Images/logo.png"/&gt;</code></pre><img src="../Images/logo.png" alt="logo"/>"#;
        let v = convert_epub_images(build_epub_with(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[("Text/ch1.xhtml", body)],
            &[("OEBPS/Images/logo.png", &png)],
        ));
        assert!(json_texts(&v).contains(&r#"<img src="../Images/logo.png"/>"#.to_string()));
        assert_eq!(pictures_with_data(&v), (1, 1));
    }

    /// docling#5227 (`test_epub_internal_link_rewrite_leaves_text_alone`):
    /// only a link of the markup is reduced to its anchor.
    #[test]
    fn internal_link_rewrite_leaves_text_alone() {
        let bytes = build_epub(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[
                (
                    "chapter1.xhtml",
                    concat!(
                        r#"<pre><code>&lt;a href="chapter2.xhtml#note2"&gt;note 2&lt;/a&gt;</code></pre>"#,
                        r#"<p>Write <code>href="chapter2.xhtml#note2"</code> to link it.</p>"#,
                        r##"<p>See <a href="chapter2.xhtml#note2">note 2</a>.</p>"##
                    ),
                ),
                ("chapter2.xhtml", r#"<p id="note2">Note 2.</p>"#),
            ],
        );
        let doc = convert_epub(bytes).unwrap();
        let v: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let texts = json_texts(&v);
        assert!(
            texts.contains(&r#"<a href="chapter2.xhtml#note2">note 2</a>"#.to_string()),
            "{texts:?}"
        );
        assert!(
            texts.contains(&r#"href="chapter2.xhtml#note2""#.to_string()),
            "{texts:?}"
        );
        let links: Vec<&str> = v["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["hyperlink"].as_str())
            .collect();
        assert_eq!(links, ["#note2"]);
    }

    fn convert_epub(bytes: Vec<u8>) -> Result<DoclingDocument, ConversionError> {
        use crate::format::InputFormat;
        let src = SourceDocument::from_bytes("book", InputFormat::Epub, bytes);
        EpubBackend::default().convert(&src)
    }

    /// docling#5170 (`test_epub_internal_links_in_either_quote_style`): a
    /// single-quoted cross-chapter link is reduced to its anchor like a
    /// double-quoted one, and a single-quoted absolute URL keeps its host.
    /// #1508: a content document is XML, where `<script/>` is complete, and
    /// CDATA text that looks like the end of the body is text.
    #[test]
    fn a_self_closed_script_does_not_hide_the_next_chapter() {
        let doc = convert_epub(build_epub(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[
                (
                    "a.xhtml",
                    "<h1>One</h1><p>First <![CDATA[</body>]]> chapter.</p><script src=\"x.js\"/>",
                ),
                ("b.xhtml", "<h1>Two</h1><p>Second chapter.</p>"),
            ],
        ))
        .unwrap();
        assert_eq!(
            doc.export_to_markdown().trim(),
            "# One\n\nFirst &lt;/body&gt; chapter.\n\n# Two\n\nSecond chapter."
        );
    }

    /// #1506: a chapter before the first heading is text, not navigation.
    #[test]
    fn a_chapter_before_the_first_heading_is_kept() {
        let doc = convert_epub(build_epub(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[
                ("a.xhtml", "<p>A first chapter without a heading.</p>"),
                ("b.xhtml", "<h1>Two</h1><p>Second chapter.</p>"),
            ],
        ))
        .unwrap();
        assert_eq!(
            doc.export_to_markdown().trim(),
            "A first chapter without a heading.\n\n# Two\n\nSecond chapter."
        );
    }

    #[test]
    fn internal_links_in_either_quote_style() {
        let abs = "https://example.com/page.html#about";
        let bytes = build_epub(
            "OEBPS/content.opf",
            "OEBPS/content.opf",
            &[
                (
                    "chapter1.xhtml",
                    &format!(
                        "<p>See <a href='chapter2.xhtml#note2'>single</a>.</p>\
                         <p>See <a href=\"chapter2.xhtml#note2\">double</a>.</p>\
                         <p>Read <a href='{abs}'>about</a>.</p>"
                    ),
                ),
                ("chapter2.xhtml", r#"<p id="note2">Note 2.</p>"#),
            ],
        );
        let md = convert_epub(bytes).unwrap().export_to_markdown();
        assert!(md.contains("[single](#note2)"), "{md}");
        assert!(md.contains("[double](#note2)"), "{md}");
        assert!(md.contains(&format!("[about]({abs})")), "{md}");
        assert!(!md.contains("chapter2.xhtml"), "{md}");

        assert_eq!(
            rewrite_internal_links("<a href='../t/ch2.html#n1'>"),
            "<a href='#n1'>"
        );
        assert_eq!(
            rewrite_internal_links("<a href='//example.com/p.htm#x'>"),
            "<a href='//example.com/p.htm#x'>"
        );
    }

    /// docling#5168 (`test_epub_percent_encoded_package_path_is_read`): the
    /// rootfile's `full-path` is a URL, so `my%20book.opf` reads the
    /// archive's `my book.opf` instead of failing the conversion.
    #[test]
    fn percent_encoded_package_path_is_read() {
        let bytes = build_epub(
            "OEBPS/my%20book.opf",
            "OEBPS/my book.opf",
            &[("chapter-0.xhtml", "<p>Chapter 0 body.</p>")],
        );
        let md = convert_epub(bytes).unwrap().export_to_markdown();
        assert!(md.contains("Chapter 0 body."), "{md}");
        assert_eq!(
            rootfile_path(
                r#"<container><rootfiles><rootfile full-path="OEBPS/my%20book.opf"/></rootfiles></container>"#
            )
            .as_deref(),
            Some("OEBPS/my book.opf")
        );
    }

    /// docling#5442 (#1303): a package whose member name literally holds
    /// `%20` is read by that name — the literal `full-path` is tried
    /// before its percent-decoded spelling.
    #[test]
    fn literal_package_path_is_tried_first() {
        let bytes = build_epub(
            "OEBPS/my%20book.opf",
            "OEBPS/my%20book.opf",
            &[("chapter-0.xhtml", "<p>Literal body.</p>")],
        );
        let md = convert_epub(bytes).unwrap().export_to_markdown();
        assert!(md.contains("Literal body."), "{md}");
    }

    /// An EPUB whose `container.xml` and package document are given as is,
    /// with one chapter `OEBPS/c.xhtml`.
    fn build_epub_raw(container: &str, opf: &str) -> Vec<u8> {
        use std::io::Write;
        let mut out = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("mimetype", "application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            (
                "OEBPS/c.xhtml",
                r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><h1>Apples</h1><p>They are red.</p></body></html>"#,
            ),
        ] {
            w.start_file(name, opts).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        out.into_inner()
    }

    const CONTAINER: &str = r#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    const OPF: &str = r#"<package xmlns="http://www.idpf.org/2007/opf" version="2.0"><metadata/><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#;

    /// #1607: a DOCTYPE in `container.xml` or in the package document (OEB
    /// 1.2 packages always have one) no longer refuses the book.
    #[test]
    fn a_doctype_in_the_package_files_is_read() {
        let expected = "# Apples\n\nThey are red.";
        let container_dt = format!(
            r#"<?xml version="1.0"?><!DOCTYPE container PUBLIC "-//OASIS//DTD Container//EN" "container.dtd">{CONTAINER}"#
        );
        let opf_dt = format!(
            r#"<?xml version="1.0"?><!DOCTYPE package PUBLIC "+//ISBN 0-9673008-1-9//DTD OEB 1.2 Package//EN" "http://openebook.org/dtds/oeb-1.2/oebpkg12.dtd">{OPF}"#
        );
        for (container, opf) in [
            (CONTAINER.to_string(), OPF.to_string()),
            (container_dt, OPF.to_string()),
            (CONTAINER.to_string(), opf_dt),
        ] {
            let doc = convert_epub(build_epub_raw(&container, &opf)).unwrap();
            assert_eq!(doc.export_to_markdown().trim(), expected);
        }
    }

    /// #1607: an unparsable `container.xml` says why instead of "no
    /// rootfile"; an internal entity declaration is still refused.
    #[test]
    fn a_container_that_does_not_parse_says_so() {
        let container =
            format!(r#"<?xml version="1.0"?><!DOCTYPE container [<!ENTITY a "x">]>{CONTAINER}"#);
        let err = convert_epub(build_epub_raw(&container, OPF))
            .unwrap_err()
            .to_string();
        assert!(err.contains("container.xml"), "{err}");
        assert!(!err.contains("no rootfile"), "{err}");
        let err = convert_epub(build_epub_raw(
            r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"/>"#,
            OPF,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("no rootfile"), "{err}");
    }

    /// #1606: EPUB chapters keep description lists grouped by <div>.
    #[test]
    fn dl_div_groups_are_kept_in_epub() {
        let convert = |body: &str| {
            let bytes = build_epub(
                "OEBPS/content.opf",
                "OEBPS/content.opf",
                &[("ch1.xhtml", body)],
            );
            EpubBackend::default()
                .convert(&SourceDocument::from_bytes(
                    "book",
                    crate::format::InputFormat::Epub,
                    bytes,
                ))
                .unwrap()
                .export_to_markdown()
        };
        let grouped = convert(
            "<h1>Terms</h1><dl><div><dt>Apple</dt><dd>A red fruit.</dd></div><div><dt>Pear</dt><dd>A green fruit.</dd></div></dl>",
        );
        let plain = convert(
            "<h1>Terms</h1><dl><dt>Apple</dt><dd>A red fruit.</dd><dt>Pear</dt><dd>A green fruit.</dd></dl>",
        );
        assert!(
            grouped.contains("- **Apple**\n    - A red fruit."),
            "{grouped}"
        );
        assert_eq!(grouped, plain);
    }
}
