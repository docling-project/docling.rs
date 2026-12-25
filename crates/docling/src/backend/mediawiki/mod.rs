//! MediaWiki input (#1301): XML dumps (`Special:Export` / `dumpBackup.php`,
//! the latest revision of each page) and standalone wikitext (`.wiki`,
//! `.wikitext`), either of them gzip-compressed — docling's
//! `MediaWikiDocumentBackend` (docling#5536), ported.
//!
//! The pipeline is upstream's: the wikitext tokenizer ([`tokenizer`], an
//! mwparserfromhell port) → a balanced syntax tree → HTML ([`render`]) →
//! the HTML backend (`add_title=False`, `infer_furniture=False`, no image
//! fetching). An export's pages become one document, each under an `<h1>`
//! of its title, in export order (docling's `DoclingDocument.concatenate`).
//! Nothing is fetched or expanded: templates render only for the few kinds
//! upstream understands; references are omitted, inlined or listed
//! ([`ReferenceMode`]). Every input is bounded ([`MediaWikiOptions`]'s
//! limits); a page whose markup would cost the tokenizer more than its
//! share of reads is kept as plain text with a warning, as upstream does.

pub(crate) mod render;
pub(crate) mod tokenizer;

use std::io::Read;

use docling_core::tree::{ItemTree, TreeKind};
use docling_core::{DoclingDocument, Node};

use crate::backend::images::NoFetch;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// How `<ref>` citations render (docling's `reference_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaWikiReferenceMode {
    /// Dropped (the default).
    #[default]
    Omit,
    /// Each citation's text in place, as a superscript.
    Inline,
    /// Numbered `[n]` markers in place and a numbered list under a
    /// `References` heading (per `group`), where `{{reflist}}` /
    /// `<references/>` stands or at the end of the page.
    List,
}

pub(crate) use MediaWikiReferenceMode as ReferenceMode;

impl MediaWikiReferenceMode {
    /// `omit` / `inline` / `list` (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "omit" => Some(Self::Omit),
            "inline" => Some(Self::Inline),
            "list" => Some(Self::List),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Omit => "omit",
            Self::Inline => "inline",
            Self::List => "list",
        }
    }
}

/// docling's `MediaWikiBackendOptions`: how references and emphasis render
/// and how much of the input may be read. The limits default to upstream's
/// and can be overridden from the environment
/// (`DOCLING_RS_MEDIAWIKI_MAX_TOTAL_BYTES`, `_MAX_FILE_BYTES`,
/// `_MAX_PAGE_CHARS`, `_MAX_TOTAL_TOKENIZER_WORK`,
/// `_MAX_INLINE_REFERENCE_BYTES`; [`Self::from_env`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaWikiOptions {
    pub reference_mode: MediaWikiReferenceMode,
    /// Keep bold formatting (`'''…'''`, `<b>`, `<strong>`, HTML-derived
    /// bold such as a definition term). Default `true`.
    pub preserve_bold: bool,
    /// Keep italic formatting. Default `true`.
    pub preserve_italic: bool,
    /// Decompressed input size, bytes (512 MiB).
    pub max_total_bytes: usize,
    /// A standalone wikitext file's size, bytes (16 MiB).
    pub max_file_bytes: usize,
    /// One page revision's wikitext, characters (4 Mi).
    pub max_page_chars: usize,
    /// Tokenizer reads across the whole input (32 Mi).
    pub max_total_tokenizer_work: usize,
    /// Rendered inline references across the whole input, bytes (16 MiB):
    /// a named reference reused a thousand times costs a thousand times.
    pub max_inline_reference_bytes: usize,
}

impl Default for MediaWikiOptions {
    fn default() -> Self {
        MediaWikiOptions {
            reference_mode: MediaWikiReferenceMode::Omit,
            preserve_bold: true,
            preserve_italic: true,
            max_total_bytes: 512 * 1024 * 1024,
            max_file_bytes: 16 * 1024 * 1024,
            max_page_chars: 4 * 1024 * 1024,
            max_total_tokenizer_work: 32 * 1024 * 1024,
            max_inline_reference_bytes: 16 * 1024 * 1024,
        }
    }
}

impl MediaWikiOptions {
    /// The defaults with the `DOCLING_RS_MEDIAWIKI_*` limits applied (a
    /// value that is not a positive integer is ignored).
    pub fn from_env() -> Self {
        let mut o = Self::default();
        let read = |name: &str, slot: &mut usize| {
            if let Some(v) = docling_core::env::parse::<usize>(name).filter(|&v| v > 0) {
                *slot = v;
            }
        };
        read(
            "DOCLING_RS_MEDIAWIKI_MAX_TOTAL_BYTES",
            &mut o.max_total_bytes,
        );
        read("DOCLING_RS_MEDIAWIKI_MAX_FILE_BYTES", &mut o.max_file_bytes);
        read("DOCLING_RS_MEDIAWIKI_MAX_PAGE_CHARS", &mut o.max_page_chars);
        read(
            "DOCLING_RS_MEDIAWIKI_MAX_TOTAL_TOKENIZER_WORK",
            &mut o.max_total_tokenizer_work,
        );
        read(
            "DOCLING_RS_MEDIAWIKI_MAX_INLINE_REFERENCE_BYTES",
            &mut o.max_inline_reference_bytes,
        );
        o
    }
}

/// The tokenizer reads charged across one input (`TokenizerWorkBudget`).
pub(crate) struct WorkBudget {
    limit: usize,
    used: usize,
}

#[derive(Debug)]
pub(crate) struct BudgetExceeded(pub(crate) String);

impl WorkBudget {
    pub(crate) fn remaining(&self) -> usize {
        self.limit - self.used
    }
    pub(crate) fn charge(&mut self, work: usize) -> Result<(), BudgetExceeded> {
        if work > self.remaining() {
            return Err(BudgetExceeded(format!(
                "MediaWiki input exceeds max_total_tokenizer_work ({}).",
                self.limit
            )));
        }
        self.used += work;
        Ok(())
    }
}

/// Rendered inline-reference bytes charged across one input
/// (`InlineReferenceBudget`).
pub(crate) struct ReferenceBudget {
    limit: usize,
    used: usize,
}

impl ReferenceBudget {
    pub(crate) fn charge(&mut self, size: usize) -> Result<(), render::RenderError> {
        if size > self.limit - self.used {
            return Err(render::RenderError(format!(
                "MediaWiki inline references exceed max_inline_reference_bytes ({}).",
                self.limit
            )));
        }
        self.used += size;
        Ok(())
    }
}

fn load_error(message: impl Into<String>) -> ConversionError {
    ConversionError::Parse(message.into())
}

// ---- recognizing the input ---------------------------------------------

const HEAD_BYTES: usize = 8192;
const GZIP_PROBE_BYTES: usize = 64 * 1024;
const GZIP_MAGIC: &[u8] = b"\x1f\x8b";

/// What a MediaWiki source holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Xml,
    Wikitext,
}

/// `is_mediawiki_xml_name` over a resolved name.
fn is_mediawiki_name(namespace: &str, local: &str) -> bool {
    local == "mediawiki"
        && (namespace.is_empty()
            || namespace.starts_with("http://www.mediawiki.org/xml/export-")
            || namespace.starts_with("https://www.mediawiki.org/xml/export-"))
}

/// `is_mediawiki_xml`: the document's root element (or its DOCTYPE's name,
/// which upstream stops at so a DTD is reported by the reader, not here)
/// is `mediawiki` in no namespace or an export schema's.
pub(crate) fn is_mediawiki_xml(head: &[u8]) -> bool {
    use quick_xml::events::Event;
    use quick_xml::name::ResolveResult;
    if !head.contains(&b'<') {
        return false;
    }
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    // A head cut inside a character is still a valid prefix up to it.
    let text = match std::str::from_utf8(head) {
        Ok(t) => t,
        Err(e) => match std::str::from_utf8(&head[..e.valid_up_to()]) {
            Ok(t) if e.error_len().is_none() => t,
            _ => return false,
        },
    };
    let mut reader = quick_xml::NsReader::from_str(text);
    loop {
        match reader.read_resolved_event() {
            Ok((ns, Event::Start(e))) | Ok((ns, Event::Empty(e))) => {
                let namespace = match ns {
                    ResolveResult::Bound(n) => String::from_utf8_lossy(n.as_ref()).into_owned(),
                    ResolveResult::Unbound => String::new(),
                    ResolveResult::Unknown(_) => return false,
                };
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                return is_mediawiki_name(&namespace, &local);
            }
            Ok((_, Event::DocType(d))) => {
                let raw = String::from_utf8_lossy(d.as_ref()).into_owned();
                let name = raw.split_whitespace().next().unwrap_or("");
                let name = name.split('[').next().unwrap_or("");
                return is_mediawiki_name("", name);
            }
            Ok((_, Event::Text(t))) => {
                if !t.iter().all(u8::is_ascii_whitespace) {
                    return false;
                }
            }
            Ok((_, Event::Decl(_))) | Ok((_, Event::Comment(_))) | Ok((_, Event::PI(_))) => {}
            _ => return false,
        }
    }
}

fn is_wikitext_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".wiki") || lower.ends_with(".wikitext")
}

/// `tarfile.TarInfo.frombuf` accepting the first block: a full, non-empty
/// 512-byte header whose checksum field matches.
pub(crate) fn is_tar_header(head: &[u8]) -> bool {
    let Some(block) = head.get(..512) else {
        return false;
    };
    if block.iter().all(|&b| b == 0) {
        return false;
    }
    let field = &block[148..156];
    let digits: String = field
        .iter()
        .map(|&b| b as char)
        .take_while(|&c| c != '\0')
        .collect();
    let Ok(stored) = i64::from_str_radix(digits.trim(), 8) else {
        return false;
    };
    let unsigned: i64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                i64::from(b)
            }
        })
        .sum();
    let signed: i64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                i64::from(b as i8)
            }
        })
        .sum();
    stored == unsigned || stored == signed
}

/// Up to [`HEAD_BYTES`] of a gzip stream's payload, reading at most
/// [`GZIP_PROBE_BYTES`] of it; `None` when the prefix is not gzip.
fn gzip_head(bytes: &[u8]) -> Option<Vec<u8>> {
    let compressed = &bytes[..bytes.len().min(GZIP_PROBE_BYTES)];
    let mut out = Vec::new();
    let mut decoder = flate2::read::MultiGzDecoder::new(compressed).take(HEAD_BYTES as u64);
    match decoder.read_to_end(&mut out) {
        Ok(_) => Some(out),
        // A truncated probe window still yields its head.
        Err(_) if !out.is_empty() => Some(out),
        Err(_) => None,
    }
}

fn source_kind(name: &str, head: &[u8]) -> Option<SourceKind> {
    if is_mediawiki_xml(head) {
        Some(SourceKind::Xml)
    } else if is_wikitext_name(name) {
        Some(SourceKind::Wikitext)
    } else {
        None
    }
}

/// Whether a source named `name` (its full file name, `.gz` included) is
/// MediaWiki input: a gzip stream holding a MediaWiki export or named
/// `*.wiki.gz` / `*.wikitext.gz` (but never a tar archive — those stay
/// METS/GBS packages), or an XML export. The converter's routing.
pub(crate) fn probe(name: &str, bytes: &[u8]) -> bool {
    if bytes.starts_with(GZIP_MAGIC) {
        let Some(head) = gzip_head(bytes) else {
            return false;
        };
        if is_tar_header(&head) {
            return false;
        }
        let payload = name
            .strip_suffix(".gz")
            .or_else(|| name.strip_suffix(".GZ"))
            .unwrap_or(name);
        return source_kind(payload, &head).is_some();
    }
    is_mediawiki_xml(&bytes[..bytes.len().min(HEAD_BYTES)])
}

// ---- the XML export ------------------------------------------------------

const MAX_XML_DEPTH: usize = 256;
const MAX_XML_METADATA_CHARS: usize = 8 * 1024;

/// One page of an export: its title, its latest revision's wikitext and the
/// wiki's base URL.
#[derive(Debug, PartialEq)]
pub(crate) struct WikiPage {
    pub title: String,
    pub wikitext: String,
    pub wiki_base: Option<String>,
}

#[derive(Default)]
struct Fields {
    map: Vec<(String, Option<String>)>,
}

impl Fields {
    fn get(&self, k: &str) -> Option<&Option<String>> {
        self.map.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    fn value(&self, k: &str) -> Option<&str> {
        self.get(k).and_then(|v| v.as_deref())
    }
    fn contains(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
    fn set_default(&mut self, k: &str, v: Option<String>) {
        if !self.contains(k) {
            self.map.push((k.to_string(), v));
        }
    }
    fn remove(&mut self, k: &str) {
        self.map.retain(|(n, _)| n != k);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dest {
    Siteinfo,
    Page,
    Revision,
    Slot,
}

struct Field {
    name: String,
    depth: usize,
    dest: Dest,
    keep: bool,
    value: String,
    chars: usize,
    has_child: bool,
}

/// `_ExportReader`: the export's state machine, one event at a time.
struct ExportReader {
    pages: Vec<WikiPage>,
    depth: usize,
    namespace: String,
    field: Option<Field>,
    siteinfo: Option<Fields>,
    page: Option<Fields>,
    revision: Option<Fields>,
    slot: Option<Fields>,
    main_slot: Option<Fields>,
    wiki_base: Option<String>,
    latest: (Option<i64>, i64),
    wikitext: Option<Option<String>>,
    max_page_chars: usize,
    revision_chars: usize,
}

impl ExportReader {
    fn dest(&mut self, d: Dest) -> Option<&mut Fields> {
        match d {
            Dest::Siteinfo => self.siteinfo.as_mut(),
            Dest::Page => self.page.as_mut(),
            Dest::Revision => self.revision.as_mut(),
            Dest::Slot => self.slot.as_mut(),
        }
    }

    fn start(&mut self, ns: &str, local: &str, attrs: &[String]) -> Result<(), ConversionError> {
        self.depth += 1;
        if self.depth > MAX_XML_DEPTH {
            return Err(load_error("MediaWiki XML nesting exceeds the depth limit."));
        }
        if self.depth == 1 {
            if !is_mediawiki_name(ns, local) {
                return Err(load_error("Expected a MediaWiki XML export."));
            }
            self.namespace = ns.to_string();
            return Ok(());
        }
        if let Some(f) = self.field.as_mut() {
            f.has_child = true;
            return Ok(());
        }
        if ns != self.namespace {
            return Ok(());
        }
        match self.depth {
            2 => {
                if local == "page" {
                    self.page = Some(Fields::default());
                    self.latest = (None, -1);
                    self.wikitext = None;
                } else if local == "siteinfo" {
                    self.siteinfo = Some(Fields::default());
                }
            }
            3 => {
                if self.siteinfo.is_some() && local == "base" {
                    self.start_field(local, Dest::Siteinfo, attrs);
                } else if self.page.is_some() {
                    if local == "title" {
                        if let Some(p) = self.page.as_mut() {
                            p.remove("title");
                        }
                        self.start_field(local, Dest::Page, attrs);
                    } else if local == "revision" {
                        self.revision = Some(Fields::default());
                        self.main_slot = None;
                        self.revision_chars = 0;
                    }
                }
            }
            4 if self.revision.is_some() => {
                if local == "content" {
                    self.slot = Some(Fields::default());
                } else if matches!(local, "timestamp" | "id" | "model" | "text") {
                    self.start_field(local, Dest::Revision, attrs);
                }
            }
            5 if self.slot.is_some() => {
                if matches!(local, "role" | "model" | "text") {
                    self.start_field(local, Dest::Slot, attrs);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn start_field(&mut self, name: &str, dest: Dest, attrs: &[String]) {
        let present = self.dest(dest).is_some_and(|d| d.contains(name));
        if name != "text" && present {
            return;
        }
        // A suppressed revision's `<text deleted="deleted"/>` and a stub
        // dump's `<text location="…"/>` (stored outside the file) hold no
        // content to keep.
        let hidden = name == "text" && attrs.iter().any(|a| a == "deleted" || a == "location");
        let keep = !(present || hidden);
        self.field = Some(Field {
            name: name.to_string(),
            depth: self.depth,
            dest,
            keep,
            value: String::new(),
            chars: 0,
            has_child: false,
        });
    }

    fn end(&mut self) {
        let at_field = self.field.as_ref().is_some_and(|f| f.depth == self.depth);
        if at_field {
            let f = self.field.take().expect("field");
            let value = f.keep.then_some(f.value);
            if let Some(d) = self.dest(f.dest) {
                d.set_default(&f.name, value);
            }
        } else if self.depth == 4 && self.slot.is_some() {
            let slot = self.slot.take().expect("slot");
            if self.main_slot.is_none() && slot.value("role") == Some("main") {
                self.main_slot = Some(slot);
            }
        } else if self.depth == 3 && self.revision.is_some() {
            let revision = self.revision.take().expect("revision");
            self.read_revision(&revision);
            self.main_slot = None;
        } else if self.depth == 2 {
            if let Some(site) = self.siteinfo.take() {
                self.read_base(site.value("base").unwrap_or(""));
            } else if let Some(page) = self.page.take() {
                if let Some(Some(text)) = self.wikitext.take() {
                    self.pages.push(WikiPage {
                        title: page.value("title").unwrap_or("").to_string(),
                        wikitext: text,
                        wiki_base: self.wiki_base.clone(),
                    });
                }
            }
        }
        self.depth -= 1;
    }

    fn title(&self) -> String {
        self.page
            .as_ref()
            .and_then(|p| p.value("title"))
            .unwrap_or("")
            .to_string()
    }

    fn data(&mut self, data: &str) -> Result<(), ConversionError> {
        let Some(f) = self.field.as_ref() else {
            return Ok(());
        };
        let n = data.chars().count();
        if f.name == "text" {
            self.revision_chars += n;
            if self.revision_chars > self.max_page_chars {
                return Err(load_error(format!(
                    "MediaWiki revision for {} exceeds max_page_chars ({}).",
                    py_repr(&self.title()),
                    self.max_page_chars
                )));
            }
        }
        let f = self.field.as_mut().expect("field");
        if !f.keep || f.has_child {
            return Ok(());
        }
        if f.name != "text" && f.chars + n > MAX_XML_METADATA_CHARS {
            return Err(load_error(format!(
                "MediaWiki XML field {} exceeds the metadata limit ({MAX_XML_METADATA_CHARS} characters).",
                py_repr(&f.name)
            )));
        }
        f.chars += n;
        f.value.push_str(data);
        Ok(())
    }

    fn read_base(&mut self, base: &str) {
        let base = base.trim();
        let lower = base.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("http://")
            .or_else(|| lower.strip_prefix("https://"));
        if rest.is_some_and(|r| !r.split(['/', '?', '#']).next().unwrap_or("").is_empty()) {
            self.wiki_base = Some(render::urljoin(base, "./"));
        }
    }

    fn read_revision(&mut self, revision: &Fields) {
        let stamp = revision.value("timestamp").unwrap_or("").trim();
        let timestamp = parse_timestamp(stamp);
        let identifier = revision
            .value("id")
            .unwrap_or("")
            .trim()
            .parse::<i64>()
            .unwrap_or(-1);
        let rank = (timestamp, identifier);
        if rank >= self.latest {
            self.latest = rank;
            let source = if revision.contains("text") {
                Some(revision)
            } else {
                self.main_slot.as_ref()
            };
            self.wikitext = Some(None);
            if let Some(source) = source {
                let model = source.value("model").unwrap_or("").trim();
                if model.is_empty() || model == "wikitext" {
                    self.wikitext = Some(source.value("text").map(str::to_string));
                }
            }
        }
    }
}

/// An ISO 8601 revision timestamp as seconds (UTC); `None` (= the
/// earliest) when it does not parse, as upstream ranks it.
fn parse_timestamp(stamp: &str) -> Option<i64> {
    let re = cached_regex!(
        r"^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?)?(Z|[+-]\d{2}:?\d{2})?$"
    );
    let c = re.captures(stamp)?;
    let num = |i: usize| c.get(i).map_or(Ok(0), |m| m.as_str().parse::<i64>()).ok();
    let (y, mo, d) = (num(1)?, num(2)?, num(3)?);
    let (h, mi, s) = (num(4)?, num(5)?, num(6)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let offset = match c.get(7).map(|m| m.as_str()) {
        None | Some("Z") => 0,
        Some(o) => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            // `\d` matches every Unicode digit: an offset written `+٠٢٠٠`
            // leaves no ASCII digit here, and `digits[..2]` panicked.
            let digits: String = o[1..].chars().filter(char::is_ascii_digit).collect();
            let hh: i64 = digits.get(..2)?.parse().ok()?;
            let mm: i64 = digits.get(2..)?.parse().ok()?;
            sign * (hh * 3600 + mm * 60)
        }
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let (yy, m) = if mo <= 2 {
        (y - 1, mo + 9)
    } else {
        (y, mo - 3)
    };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + s - offset)
}

/// Python's `repr` of a string, as upstream's messages quote names.
fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// `read_wiki_pages`: every page with a wikitext latest revision, in order.
pub(crate) fn read_wiki_pages(
    xml: &str,
    max_page_chars: usize,
) -> Result<Vec<WikiPage>, ConversionError> {
    use quick_xml::events::Event;
    use quick_xml::name::ResolveResult;
    let mut reader = quick_xml::NsReader::from_str(xml);
    let mut target = ExportReader {
        pages: Vec::new(),
        depth: 0,
        namespace: String::new(),
        field: None,
        siteinfo: None,
        page: None,
        revision: None,
        slot: None,
        main_slot: None,
        wiki_base: None,
        latest: (None, -1),
        wikitext: None,
        max_page_chars,
        revision_chars: 0,
    };
    let parse_error =
        |e: &dyn std::fmt::Display| load_error(format!("Could not parse the MediaWiki XML: {e}"));
    let mut seen_root = false;
    loop {
        let (ns, event) = reader.read_resolved_event().map_err(|e| parse_error(&e))?;
        let namespace = match ns {
            ResolveResult::Bound(n) => String::from_utf8_lossy(n.as_ref()).into_owned(),
            _ => String::new(),
        };
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::DocType(_) => {
                return Err(load_error("MediaWiki XML exports cannot contain a DTD."));
            }
            Event::Start(e) | Event::Empty(e) => {
                if seen_root && target.depth == 0 {
                    return Err(parse_error(&"junk after document element"));
                }
                seen_root = true;
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let attrs: Vec<String> = e
                    .attributes()
                    .flatten()
                    .map(|a| String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned())
                    .collect();
                target.start(&namespace, &local, &attrs)?;
                if empty {
                    target.end();
                }
            }
            Event::End(_) => target.end(),
            Event::Text(t) => {
                let text = t.decode().map_err(|e| parse_error(&e))?;
                target.data(&text)?;
            }
            Event::CData(t) => {
                let text = t.decode().map_err(|e| parse_error(&e))?;
                target.data(&text)?;
            }
            Event::GeneralRef(r) => {
                let ch = match r.resolve_char_ref().map_err(|e| parse_error(&e))? {
                    Some(c) => c.to_string(),
                    None => match &*r {
                        b"lt" => "<".into(),
                        b"gt" => ">".into(),
                        b"amp" => "&".into(),
                        b"apos" => "'".into(),
                        b"quot" => "\"".into(),
                        other => {
                            return Err(parse_error(&format!(
                                "undefined entity &{};",
                                String::from_utf8_lossy(other)
                            )))
                        }
                    },
                };
                target.data(&ch)?;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !seen_root {
        return Err(parse_error(&"no element found"));
    }
    if target.depth != 0 {
        return Err(parse_error(&"unclosed token"));
    }
    Ok(target.pages)
}

// ---- conversion --------------------------------------------------------

/// The MediaWiki backend, with its options.
pub struct MediaWikiBackend {
    pub options: MediaWikiOptions,
}

/// Read at most `limit` bytes of `reader`, failing past it.
fn read_bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>, ConversionError> {
    let mut out = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| load_error(format!("Could not read MediaWiki input: {e}")))?;
    if out.len() > limit {
        return Err(load_error(format!(
            "MediaWiki input exceeds max_total_bytes ({limit})."
        )));
    }
    Ok(out)
}

impl MediaWikiBackend {
    /// The source's file name as written (`page.wiki.gz`): the stem plus
    /// the extension the format came from.
    fn file_name(source: &SourceDocument) -> String {
        match &source.extension {
            Some(ext) => format!("{}.{ext}", source.name),
            None => source.name.clone(),
        }
    }

    pub fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let o = &self.options;
        let mut name = Self::file_name(source);
        let raw = &source.bytes;
        let compressed = raw.starts_with(GZIP_MAGIC);
        let kind = if compressed {
            name = name
                .strip_suffix(".gz")
                .or_else(|| name.strip_suffix(".GZ"))
                .unwrap_or(&name)
                .to_string();
            gzip_head(raw)
                .filter(|h| !is_tar_header(h))
                .and_then(|h| source_kind(&name, &h).or(Some(SourceKind::Wikitext)))
        } else {
            let head = &raw[..raw.len().min(HEAD_BYTES)];
            if is_tar_header(head) {
                None
            } else {
                // Routed here by name, by content or by the caller's
                // explicit format: what is not an export is wikitext.
                source_kind(&name, head).or(Some(SourceKind::Wikitext))
            }
        };
        let Some(kind) = kind else {
            return Err(load_error(
                "Expected one MediaWiki XML export or wikitext file.",
            ));
        };
        let data = if compressed {
            read_bounded(
                flate2::read::MultiGzDecoder::new(&raw[..]),
                o.max_total_bytes,
            )?
        } else {
            read_bounded(&raw[..], o.max_total_bytes)?
        };
        let mut work = WorkBudget {
            limit: o.max_total_tokenizer_work,
            used: 0,
        };
        let mut refs = ReferenceBudget {
            limit: o.max_inline_reference_bytes,
            used: 0,
        };
        let mut parts: Vec<DoclingDocument> = Vec::new();
        match kind {
            SourceKind::Xml => {
                let text = crate::backend::html::decode_html_bytes(&data);
                for page in read_wiki_pages(&text, o.max_page_chars)? {
                    parts.push(self.convert_page(
                        &page.wikitext,
                        &page.title,
                        page.wiki_base.as_deref(),
                        &name,
                        &mut work,
                        &mut refs,
                    )?);
                }
            }
            SourceKind::Wikitext => {
                if data.len() > o.max_file_bytes {
                    return Err(load_error(format!(
                        "Wikitext input {} exceeds max_file_bytes ({}).",
                        py_repr(&name),
                        o.max_file_bytes
                    )));
                }
                let text = crate::source::decode_text(&data)?;
                parts.push(self.convert_page(&text, "", None, &name, &mut work, &mut refs)?);
            }
        }
        if parts.is_empty() {
            return Err(load_error(format!(
                "No MediaWiki content found in {}.",
                py_repr(&name)
            )));
        }
        let mut doc = concatenate(parts);
        doc.name = if source.name.is_empty() {
            "MediaWiki".into()
        } else {
            source.name.clone()
        };
        Ok(doc)
    }

    /// `_convert_page`: one page, or its source as plain text when the
    /// tokenizer spends the page's read budget.
    fn convert_page(
        &self,
        wikitext: &str,
        title: &str,
        wiki_base: Option<&str>,
        file_name: &str,
        work: &mut WorkBudget,
        refs: &mut ReferenceBudget,
    ) -> Result<DoclingDocument, ConversionError> {
        let o = &self.options;
        if wikitext.chars().count() > o.max_page_chars {
            return Err(load_error(format!(
                "Wikitext page {} exceeds max_page_chars ({}).",
                py_repr(title),
                o.max_page_chars
            )));
        }
        let normalized = wikitext.replace("\r\n", "\n").replace('\r', "\n");
        let tokens = match tokenizer::Tokenizer::tokenize(
            &normalized,
            tokenizer::MAX_WORK_PER_CHAR,
            Some(work),
        ) {
            Ok((tokens, _)) => tokens,
            Err(tokenizer::TokenizeError::WorkLimit) => {
                eprintln!(
                    "docling: MediaWiki page {} exceeded the tokenizer work limit. Keeping the page as plain text.",
                    py_repr(if title.is_empty() { file_name } else { title })
                );
                return Ok(plain_page(title, wikitext));
            }
            Err(tokenizer::TokenizeError::Budget(m)) => return Err(load_error(m)),
            Err(tokenizer::TokenizeError::Parser(m)) => {
                return Err(load_error(format!(
                    "Could not read MediaWiki input {}: {m}",
                    py_repr(file_name)
                )))
            }
        };
        let tree = render::build_tree(tokens).map_err(|m| {
            load_error(format!(
                "Could not read MediaWiki input {}: {m}",
                py_repr(file_name)
            ))
        })?;
        let mut html = render::render_wikitext(
            &tree,
            wiki_base,
            o.reference_mode,
            o.preserve_bold,
            o.preserve_italic,
            refs,
        )
        .map_err(|e| load_error(e.0))?;
        if !title.is_empty() {
            html = format!("<h1>{}</h1>{html}", render::escape(title, true));
        }
        let mut doc = crate::backend::html::convert_html_opts(
            "wiki-page",
            &format!("<html><body>{html}</body></html>"),
            &NoFetch,
            false,
            false,
        );
        if !o.preserve_bold || !o.preserve_italic {
            filter_formatting(&mut doc, o.preserve_bold, o.preserve_italic);
        }
        Ok(doc)
    }
}

/// A page kept as its source: its title, then the wikitext as one text.
fn plain_page(title: &str, wikitext: &str) -> DoclingDocument {
    let mut doc = if title.is_empty() {
        let mut d = DoclingDocument::new("wiki-page");
        d.tree = Some(ItemTree::default());
        d
    } else {
        crate::backend::html::convert_html_opts(
            "wiki-page",
            &format!(
                "<html><body><h1>{}</h1></body></html>",
                render::escape(title, true)
            ),
            &NoFetch,
            false,
            false,
        )
    };
    doc.nodes_mut().push(Node::Paragraph {
        text: crate::backend::markdown::escape_text(wikitext),
    });
    if let Some(tree) = doc.tree.as_mut() {
        tree.add(
            None,
            None,
            TreeKind::Text {
                label: "text".into(),
                text: wikitext.to_string(),
                orig: None,
                formatting: None,
                hyperlink: None,
                level: None,
                list: None,
            },
        );
    }
    doc
}

/// `_filter_inferred_formatting`: drop the bold / italic the HTML walk
/// inferred (a definition term, a header cell) when the options say so —
/// the wiki's own emphasis is already gone from the HTML.
fn filter_formatting(doc: &mut DoclingDocument, bold: bool, italic: bool) {
    // The flat nodes carry the HTML walk's inferred bold in the Markdown
    // text itself: a definition term is the whole item wrapped in `**`.
    // The wiki's own bold never reaches here (the renderer dropped it), so
    // that wrapper is the inference.
    if !bold {
        for node in doc.nodes_mut() {
            if let Node::ListItem { text, .. } = node {
                if let Some(inner) = text.strip_prefix("**").and_then(|t| t.strip_suffix("**")) {
                    if !inner.is_empty() && !inner.contains("**") {
                        *text = inner.to_string();
                    }
                }
            }
        }
    }
    if let Some(tree) = doc.tree.as_mut() {
        for item in &mut tree.items {
            let formatting = match &mut item.kind {
                TreeKind::Text { formatting, .. } | TreeKind::Code { formatting, .. } => formatting,
                _ => continue,
            };
            if let Some(f) = formatting.as_mut() {
                f.bold &= bold;
                f.italic &= italic;
                if *f == docling_core::tree::Formatting::default() {
                    *formatting = None;
                }
            }
        }
    }
}

/// docling's `DoclingDocument.concatenate` over the per-page documents: the
/// flat nodes in order and the item trees appended (the JSON keeps one
/// tree only when every page has one).
fn concatenate(parts: Vec<DoclingDocument>) -> DoclingDocument {
    let mut parts = parts.into_iter();
    let mut doc = parts.next().expect("at least one page");
    for mut part in parts {
        doc.nodes_mut().extend(part.take_nodes());
        doc.links.extend(part.links);
        doc.notices.extend(part.notices);
        match (doc.tree.as_mut(), part.tree) {
            (Some(tree), Some(other)) => tree.append(other),
            _ => doc.tree = None,
        }
    }
    doc
}

#[cfg(test)]
mod tests;
