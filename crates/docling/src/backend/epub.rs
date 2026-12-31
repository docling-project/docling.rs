//! EPUB backend — a port of docling's `EpubDocumentBackend`.
//!
//! EPUB is a ZIP of XHTML. `META-INF/container.xml` points at the OPF package;
//! the OPF's `<spine>` gives the reading order over `<manifest>` items. Each
//! spine document's `<body>` is concatenated into one HTML document which is
//! then converted by the HTML backend — docling's approach. The links between
//! the files become links within that page (docling's `*.xhtml#anchor` →
//! `#anchor`), told apart by file where docling's are not ([`BookLinks`]).

use std::collections::{HashMap, HashSet};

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
        let body_re = cached_regex!(r"(?is)<body([^>]*)>(.*?)</body>");
        // Images extracted from the archive, keyed by their resolved in-archive
        // path (which each `<img src>` is rewritten to during concatenation).
        let mut images: HashMap<String, PictureImage> = HashMap::new();
        let mut chapters: Vec<Chapter> = Vec::with_capacity(spine.len());
        for file in &spine {
            let Some(xhtml) = read_content(&mut pkg, file) else {
                continue;
            };
            // Before the bodies are joined: a `<script/>` HTML's rules leave
            // open hides every later chapter (#1508).
            let xhtml = super::xhtml::to_html(&xhtml);
            let (tag, body) = body_re
                .captures(&xhtml)
                .map(|c| (c[1].to_string(), c[2].to_string()))
                .unwrap_or_else(|| (String::new(), xhtml.into_owned()));
            chapters.push(Chapter::new(file, &tag, body));
        }
        link_chapters(&mut chapters);
        for Chapter { file, body, .. } in chapters {
            // Each `<img src>` is relative to *this* spine file's directory, so
            // resolve + extract here, before the bodies are flattened together.
            let body = if self.images.sources.embedded() {
                let dir = file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                extract_images(&body, dir, &mut pkg, &mut images)
            } else {
                body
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

/// One content document of the book, on its way into the joined page.
struct Chapter {
    /// Its archive path.
    file: String,
    body: String,
    /// The identifiers a link can name: every `id`, an `<a name>`.
    ids: HashSet<String>,
    /// The `id` of `<body>` itself, whose tag is not joined.
    body_id: Option<String>,
}

impl Chapter {
    fn new(file: &str, body_tag: &str, body: String) -> Self {
        let body_id = attribute(body_tag, "id").map(str::to_string);
        let mut ids: HashSet<String> = body_id.iter().cloned().collect();
        for tag in START_TAG.find_iter(&body) {
            ids.extend(attribute(tag.as_str(), "id").map(str::to_string));
            if is_a_tag(tag.as_str()) {
                ids.extend(attribute(tag.as_str(), "name").map(str::to_string));
            }
        }
        Self {
            file: file.to_string(),
            body,
            ids,
            body_id,
        }
    }
}

fn is_a_tag(tag: &str) -> bool {
    matches!(tag.as_bytes(), [b'<', b'a' | b'A', c, ..] if c.is_ascii_whitespace())
}

/// The value of attribute `name` (`id` or `name`) of a tag, as written.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let re = cached_regex!(r#"\s(id|name)\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
    re.captures_iter(tag)
        .find(|c| &c[1] == name)
        .and_then(|c| c.get(2).or_else(|| c.get(3)))
        .map(|m| m.as_str().trim())
        .filter(|v| !v.is_empty())
}

/// The names of the places the book's links lead to once its files are one
/// page (#1629). An `id` is unique in its file, not in the book — every
/// chapter of many books has its own `fn1`, `page1`, `calibre_link-0` — so
/// the first file with one keeps it and another file's is named after the
/// file too, `chapter2.xhtml_fn1`; the start of a file is named after it,
/// `chapter2.xhtml`. Both are the names Pandoc's EPUB reader gives, there to
/// every `id`; here only to one that would be ambiguous, so that the other
/// links stay docling's.
#[derive(Default)]
struct BookLinks {
    /// The first chapter of each archive path.
    files: HashMap<String, usize>,
    /// The first chapter with each identifier.
    ids: HashMap<String, usize>,
    /// The names given, by chapter and identifier (`None`: its start).
    given: HashMap<(usize, Option<String>), String>,
    /// The names given, and how often each was asked for.
    taken: HashMap<String, usize>,
    /// The chapters whose `<body>` a link names by its `id`.
    bodies: HashSet<usize>,
}

impl BookLinks {
    fn new(chapters: &[Chapter]) -> Self {
        let mut links = Self::default();
        for (i, chapter) in chapters.iter().enumerate() {
            links.files.entry(chapter.file.clone()).or_insert(i);
            for id in &chapter.ids {
                links.ids.entry(id.clone()).or_insert(i);
            }
        }
        links
    }

    fn name(&mut self, chapters: &[Chapter], chapter: usize, id: Option<&str>) -> String {
        if id.is_some() && id == chapters[chapter].body_id.as_deref() {
            self.bodies.insert(chapter);
        }
        if let Some(id) = id.filter(|id| self.ids.get(*id) == Some(&chapter)) {
            return id.to_string();
        }
        let key = (chapter, id.map(str::to_string));
        if let Some(name) = self.given.get(&key) {
            return name.clone();
        }
        let file = &chapters[chapter].file;
        let mut base: String = file
            .rsplit('/')
            .next()
            .unwrap_or(file)
            .chars()
            .map(|c| match c {
                c if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') => c,
                _ => '-',
            })
            .collect();
        if let Some(id) = id {
            base = format!("{base}_{id}");
        }
        // Two files of one name in two directories, or an `id` spelled so.
        let mut name = base.clone();
        while self.ids.contains_key(&name) || self.taken.contains_key(&name) {
            let n = self.taken.entry(base.clone()).or_insert(1);
            *n += 1;
            name = format!("{base}-{n}");
        }
        self.taken.insert(name.clone(), 1);
        self.given.insert(key, name.clone());
        name
    }

    /// The place a link written in chapter `from` leads to, as `#name`;
    /// `None` leaves the link as it is.
    fn target(&mut self, chapters: &[Chapter], from: usize, href: &str) -> Option<String> {
        if is_external_href(href) {
            return None;
        }
        let (path, frag) = match href.split_once('#') {
            Some((path, frag)) => (path, frag.trim()),
            None => (href, ""),
        };
        let chapter = if path.is_empty() {
            Some(from)
        } else {
            let file = &chapters[from].file;
            let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
            self.files
                .get(&ooxml::resolve(dir, &percent_decode(path)))
                .copied()
        };
        // A fragment is percent-encoded, an `id` is not.
        let decoded = percent_decode(frag);
        let id = |c: usize| {
            [frag, &decoded]
                .into_iter()
                .find(|id| chapters[c].ids.contains(*id) && !id.contains(['"', '\'']))
        };
        match chapter {
            Some(c) => match id(c) {
                Some(id) => Some(format!("#{}", self.name(chapters, c, Some(id)))),
                // A fragment its own file does not have leads nowhere.
                None if path.is_empty() => None,
                // The file alone, or a place it does not have: its start.
                None => Some(format!("#{}", self.name(chapters, c, None))),
            },
            // Not a file of the reading order: docling's address.
            None if !frag.is_empty() && is_content_path(path) => Some(format!("#{frag}")),
            None => None,
        }
    }
}

fn is_content_path(path: &str) -> bool {
    [".xhtml", ".xht", ".html", ".htm"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// The links between the book's files, made links within the one page they
/// are joined into: each `href` that names a place in the book becomes
/// `#name` ([`BookLinks`]), and the place takes the name.
///
/// docling reduces a link to its fragment (docling#4293), whose place may be
/// in two chapters, and leaves one without a fragment (`chapter2.xhtml`) the
/// name of a file its output does not have. A content document is XHTML by
/// its manifest media-type, not its name; a link with a scheme or a
/// protocol-relative one belongs to a host and is left alone. An attribute
/// value is as legal in single quotes as in double ones, so both are matched
/// and the link keeps its own quote (docling#5170).
///
/// Only inside start tags (docling#5227, #1181): a book about HTML shows
/// `href="chapter2.xhtml#note2"` in its listings and prose, where `<` is
/// escaped but the quotes are not, and rewriting the text there showed the
/// reader a link the book does not hold.
fn link_chapters(chapters: &mut [Chapter]) {
    let link_re = cached_regex!(r#"href=(?:"([^"]*)"|'([^']*)')"#);
    let mut links = BookLinks::new(chapters);
    for i in 0..chapters.len() {
        let mut target = |href: &str| links.target(chapters, i, href);
        let body = START_TAG.replace_all(&chapters[i].body, |tag: &regex::Captures| {
            link_re
                .replace_all(&tag[0], |caps: &regex::Captures| {
                    let (q, href) = match caps.get(1) {
                        Some(href) => ('"', href.as_str()),
                        None => ('\'', &caps[2]),
                    };
                    match target(href.trim()) {
                        Some(to) => format!("href={q}{to}{q}"),
                        None => caps[0].to_string(),
                    }
                })
                .into_owned()
        });
        if let std::borrow::Cow::Owned(body) = body {
            chapters[i].body = body;
        }
    }
    let mut renamed: Vec<HashMap<&str, &str>> = vec![HashMap::new(); chapters.len()];
    for ((chapter, id), name) in &links.given {
        renamed[*chapter].insert(id.as_deref().unwrap_or(""), name);
    }
    let id_re = cached_regex!(r#"(\s(?:id|name)\s*=\s*)(?:"([^"]*)"|'([^']*)')"#);
    for (i, (chapter, renamed)) in chapters.iter_mut().zip(renamed).enumerate() {
        if renamed.keys().any(|id| !id.is_empty()) {
            let body = START_TAG.replace_all(&chapter.body, |tag: &regex::Captures| {
                let is_a = is_a_tag(&tag[0]);
                id_re
                    .replace_all(&tag[0], |caps: &regex::Captures| {
                        let id = caps.get(2).or_else(|| caps.get(3));
                        let id = id.map_or("", |m| m.as_str().trim());
                        let is_id = is_a || !caps[1].trim_start().starts_with("name");
                        match renamed.get(id).filter(|_| is_id && !id.is_empty()) {
                            Some(name) => format!("{}\"{name}\"", &caps[1]),
                            None => caps[0].to_string(),
                        }
                    })
                    .into_owned()
            });
            chapter.body = body.into_owned();
        }
        // The start of the file, under its own name and its `<body>`'s.
        let mut start = String::new();
        if let Some(name) = renamed.get("") {
            start.push_str(&format!("<a id=\"{name}\"></a>"));
        }
        if let Some(id) = chapter
            .body_id
            .as_ref()
            .filter(|_| links.bodies.contains(&i))
        {
            let name = renamed.get(id.as_str()).copied().unwrap_or(id);
            start.push_str(&format!("<a id=\"{name}\"></a>"));
        }
        chapter.body.insert_str(0, &start);
    }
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

    /// The bodies of `files` with the links between them made.
    fn linked(files: &[(&str, &str)]) -> Vec<String> {
        let mut chapters: Vec<Chapter> = files
            .iter()
            .map(|(file, body)| Chapter::new(file, "", body.to_string()))
            .collect();
        link_chapters(&mut chapters);
        chapters.into_iter().map(|c| c.body).collect()
    }

    /// #1629: an `id` two files have is told apart by the file, as Pandoc
    /// names it; one that is the book's only one keeps its name, and so does
    /// the first of several. A link to a file, or to a place the file does
    /// not have, leads to the file's start.
    #[test]
    fn links_are_matched_by_file_and_id() {
        let out = linked(&[
            (
                "text/a.xhtml",
                r##"<p>A<a href="#fn1">1</a> <a href="b.xhtml#fn1">b1</a> <a href="b.xhtml#only">o</a></p>
                <p id="fn1">Note A</p>"##,
            ),
            (
                "text/b.xhtml",
                r##"<p id="only">B<a href='#fn1'>1</a> <a href="../text/b.xhtml#fn1">1</a></p>
                <p><a name='fn1'></a>Note B <img name="fn1"/></p>"##,
            ),
            (
                "c d.xhtml",
                r##"<p><a href="text/a.xhtml">A</a> <a href="text/b.xhtml#gone">B</a>
                <a href="c%20d.xhtml#">C</a> <a href="#gone">x</a> <a href="x/b.xhtml">none</a></p>"##,
            ),
        ]);
        assert_eq!(
            out[0],
            r##"<a id="a.xhtml"></a><p>A<a href="#fn1">1</a> <a href="#b.xhtml_fn1">b1</a> <a href="#only">o</a></p>
                <p id="fn1">Note A</p>"##
        );
        assert_eq!(
            out[1],
            r##"<a id="b.xhtml"></a><p id="only">B<a href='#b.xhtml_fn1'>1</a> <a href="#b.xhtml_fn1">1</a></p>
                <p><a name="b.xhtml_fn1"></a>Note B <img name="fn1"/></p>"##
        );
        assert_eq!(
            out[2],
            r##"<a id="c-d.xhtml"></a><p><a href="#a.xhtml">A</a> <a href="#b.xhtml">B</a>
                <a href="#c-d.xhtml">C</a> <a href="#gone">x</a> <a href="x/b.xhtml">none</a></p>"##
        );
        // One name in two directories; an `id` that is a file's name.
        let out = linked(&[
            (
                "a/x.htm",
                r##"<p id="x.htm-2"><a href="x.htm">1</a><a href="../b/x.htm">2</a></p>"##,
            ),
            ("b/x.htm", "<p>B</p>"),
        ]);
        assert!(out[0].starts_with(r##"<a id="x.htm"></a>"##), "{}", out[0]);
        assert_eq!(out[1], r##"<a id="x.htm-3"></a><p>B</p>"##);
        assert!(out[0].contains(r##"<a href="#x.htm-3">2"##), "{}", out[0]);
    }

    /// #1629, on a whole book: the links lead to their own chapter's note,
    /// the `id` of a `<body>` is a place, and nothing is added to the text.
    #[test]
    fn a_books_links_lead_somewhere() {
        let epub = build_epub(
            "OEBPS/package.opf",
            "OEBPS/package.opf",
            &[
                (
                    "toc.xhtml",
                    r#"<ul><li><a href="one.xhtml">One</a></li><li><a href="two.xhtml">Two</a></li></ul>"#,
                ),
                (
                    "one.xhtml",
                    r##"<h1>One</h1><p>Text<a href="#fn1">1</a></p><p id="fn1">First note.</p>"##,
                ),
                (
                    "two.xhtml",
                    r##"<h1>Two</h1><p>Text<a href="#fn1">1</a></p><ol><li id="fn1">Second note.</li></ol>"##,
                ),
            ],
        );
        let doc = convert_epub(epub).unwrap();
        let html = doc.export_to_html();
        for want in [
            r##"<a href="#one.xhtml">One</a>"##,
            r##"<h1 id="one.xhtml">One</h1>"##,
            r##"<h1 id="two.xhtml">Two</h1>"##,
            r##"<p><span id="fn1"></span>First note.</p>"##,
            r##"<a href="#two.xhtml_fn1">1</a>"##,
            r##"<li><span id="two.xhtml_fn1"></span>Second note.</li>"##,
        ] {
            assert!(html.contains(want), "{want} in {html}");
        }
    }

    /// docling#4293: a cross-document link is reduced to its anchor whatever
    /// the content document's extension; a link to a host is left alone.
    #[test]
    fn internal_links_of_every_extension_become_anchors() {
        let fix = |html: &str| -> String { linked(&[("text/ch1.xhtml", html)]).remove(0) };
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
            linked(&[("a.xhtml", "<a href='../t/ch2.html#n1'>")])[0],
            "<a href='#n1'>"
        );
        assert_eq!(
            linked(&[("a.xhtml", "<a href='//example.com/p.htm#x'>")])[0],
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
