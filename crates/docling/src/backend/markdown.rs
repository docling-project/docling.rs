//! Markdown backend (CommonMark via `pulldown-cmark`).
//!
//! Two output modes, selected by [`MarkdownBackend::strict`]:
//!
//! * **legacy** (`strict = false`, the default) reproduces docling's
//!   `MarkdownDocumentBackend` (marko) + docling-core serializer round-trip,
//!   quirks and all: inline content split into "runs" that keep their own
//!   boundary whitespace (docling#3891, `***x***.` stays `***x***.`),
//!   `_`/`&<>` escaping, HTML entities decoded then re-escaped.
//! * **strict** (`strict = true`) emits cleaner, more conformant Markdown:
//!   inline text is kept verbatim (no run-spacing, no escaping), inline code is
//!   left literal.
//!
//! Table cells keep their inline formatting in both modes — `**bold**`,
//! `*italic*`, `~~struck~~`, `` `code` ``, links — as docling prints a
//! formatted cell since 2.135 (docling#4488); pipe/newline escaping is done by
//! the serializer.

use crate::backend::images::{FsImageResolver, ImagePolicy, ImageResolver, NoFetch};
use docling_core::tree::TreeFlavor;
use docling_core::{DoclingDocument, DocumentMetadata, Node, Table};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Tag, TagEnd};

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// An image [`MarkdownBackend::collect_inline`] met inside a paragraph or a
/// table cell (#1346): its destination and title, resolved by the caller,
/// which holds the image policy.
struct InlineImage {
    dest: String,
    title: String,
}

thread_local! {
    /// The images of the paragraph or table cell being collected — `None`
    /// outside [`collect_images`], where an inline image keeps its source
    /// syntax (a heading, a list item).
    static INLINE_IMAGES: std::cell::RefCell<Option<Vec<InlineImage>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with the inline-image collector on, returning what it gathered.
/// The previous collector is restored afterwards, so a nested collection
/// (none today) could not steal the outer one's images.
fn collect_images<R>(f: impl FnOnce() -> R) -> (R, Vec<InlineImage>) {
    let outer = INLINE_IMAGES.with(|c| c.replace(Some(Vec::new())));
    let r = f();
    let got = INLINE_IMAGES.with(|c| c.replace(outer)).unwrap_or_default();
    (r, got)
}

/// Record an inline image with the active collector; `false` when none is on.
fn record_image(dest: &str, title: &str) -> bool {
    INLINE_IMAGES.with(|c| match c.borrow_mut().as_mut() {
        Some(v) => {
            v.push(InlineImage {
                dest: dest.to_string(),
                title: title.to_string(),
            });
            true
        }
        None => false,
    })
}

/// A picture's text in a table cell (#760, docling#4777): docling's rich
/// cell prints it with its title caption ahead of the placeholder; the alt
/// text is not part of it.
fn cell_image_text(title: &str) -> String {
    if title.is_empty() {
        "<!-- image -->".to_string()
    } else {
        format!("{title}  <!-- image -->")
    }
}

/// The picture of an inline image, as [`MarkdownBackend::lone_image_picture`]
/// builds a lone one's: the title its caption, the bytes when the policy
/// resolves the destination (#646, #1276's in-memory assets).
fn inline_picture(img: &InlineImage, images: &dyn ImageResolver) -> Node {
    Node::Picture {
        caption: Some(escape_text(&img.title)).filter(|t| !t.is_empty()),
        caption_href: None,
        image: images.resolve(&img.dest),
        classification: None,
        description: None,
        caption_parent: docling_core::CaptionParent::Container,
        caption_location: None,
    }
}

#[derive(Default)]
pub struct MarkdownBackend {
    /// Emit cleaner, more conformant Markdown rather than docling-legacy output.
    pub strict: bool,
    /// Which image destinations resolve to bytes (#646): `data:` URIs under
    /// `Embedded`, paths under the file's directory under `Local`, URLs
    /// under `Remote`; the default resolves none (upstream fetches none).
    /// A raw-HTML block's `<img>` goes through the same policy.
    pub images: ImagePolicy,
}

/// docling's `_GfmStrikethrough`, `(?<!~)~~([^~]+)~~(?!~)`: two tildes on
/// each side, none inside or around, with no flanking rule. pulldown's GFM
/// strikethrough also takes one (`~x~`) and a run with a tilde inside; such
/// a span goes back to the text it was, its tildes contiguous with the runs
/// around them. The other way round, a run of plain text holding the
/// pattern where pulldown saw no delimiters (`~~ spaced ~~`) is struck.
/// Used by both parsers, ahead of [`fold_math_into_text`].
pub(super) fn marko_strikethrough<'a>(
    raw: Vec<(Event<'a>, std::ops::Range<usize>)>,
    text: &'a str,
) -> Vec<(Event<'a>, std::ops::Range<usize>)> {
    let mut kept: Vec<bool> = Vec::new();
    let tildes = |r: std::ops::Range<usize>| (Event::Text(text[r.clone()].into()), r);
    let raw: Vec<_> = raw
        .into_iter()
        .map(|(event, range)| match event {
            Event::Start(Tag::Strikethrough) => {
                let src = &text[range.clone()];
                let keep = src.len() > 4
                    && src.starts_with("~~")
                    && src.ends_with("~~")
                    && !src[2..src.len() - 2].contains('~')
                    && !text[..range.start].ends_with('~')
                    && !text[range.end..].starts_with('~');
                kept.push(keep);
                if keep {
                    (event, range)
                } else {
                    let n = src.len() - src.trim_start_matches('~').len();
                    tildes(range.start..range.start + n)
                }
            }
            Event::End(TagEnd::Strikethrough) => {
                if kept.pop().unwrap_or(true) {
                    (event, range)
                } else {
                    let src = &text[range.clone()];
                    let n = src.len() - src.trim_end_matches('~').len();
                    tildes(range.end - n..range.end)
                }
            }
            _ => (event, range),
        })
        .collect();

    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut opaque = 0usize;
    let mut k = 0;
    while k < raw.len() {
        match &raw[k].0 {
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::MetadataBlock(_)) => opaque += 1,
            Event::End(TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::MetadataBlock(_)) => {
                opaque = opaque.saturating_sub(1)
            }
            _ => {}
        }
        if opaque > 0 || !matches!(raw[k].0, Event::Text(_)) {
            out.push(raw[k].clone());
            k += 1;
            continue;
        }
        // A run of contiguous text whose source is its text: no escape or
        // resolved reference for a span to cut through.
        let (start, mut end, first) = (raw[k].1.start, raw[k].1.start, k);
        while let Some((Event::Text(t), r)) = raw.get(k) {
            if r.start != end || text.get(r.clone()) != Some(&**t) {
                break;
            }
            end = r.end;
            k += 1;
        }
        if k == first {
            out.push(raw[k].clone());
            k += 1;
            continue;
        }
        let mut spans = Vec::new();
        let mut i = start;
        while i + 1 < end {
            if bytes[i] == b'~' && bytes[i + 1] == b'~' && (i == 0 || bytes[i - 1] != b'~') {
                let mut j = i + 2;
                while j < end && bytes[j] != b'~' {
                    j += 1;
                }
                if j > i + 2
                    && j + 1 < end
                    && bytes[j + 1] == b'~'
                    && bytes.get(j + 2) != Some(&b'~')
                {
                    spans.push((i, j + 2));
                    i = j + 2;
                    continue;
                }
            }
            i += 1;
        }
        if spans.is_empty() {
            out.extend(raw[first..k].iter().cloned());
            continue;
        }
        let piece = |r: std::ops::Range<usize>| (Event::Text(text[r.clone()].into()), r);
        let mut at = start;
        for (s, e) in spans {
            if s > at {
                out.push(piece(at..s));
            }
            out.push((Event::Start(Tag::Strikethrough), s..e));
            out.push(piece(s + 2..e - 2));
            out.push((Event::End(TagEnd::Strikethrough), s..e));
            at = e;
        }
        if end > at {
            out.push(piece(at..end));
        }
    }
    out
}

/// What a GFM bare URL links to: marko's `gfm_el.Url` (an `AutoLink`).
#[derive(Clone, Copy, PartialEq)]
enum BareUrl {
    /// `http(s)://` or `ftp://`, linked as written.
    Url,
    /// `www.…`, linked with an `http://` prefix.
    Www,
    /// An e-mail address, a `mailto:` link.
    Email,
}

/// marko's GFM `Url.find` over the source text of one run of contiguous text
/// events (`run`, a byte range of `text`): the bare URLs it links, as
/// `(start, end, kind)` byte ranges of `text` (docling#4791, #773).
///
/// The edges are the GFM specification's ("Autolinks (extension)"), not
/// marko's (#1502). marko matches over the paragraph's whole inline source
/// and trims one trailing character: a URL that closes an emphasis takes its
/// `**` along and is no link then, and the `.` or `)` before the end stays
/// in the address. Here the search ends with the run where an emphasis
/// closes (`closed`), and the trailing punctuation is trimmed until none is
/// left. A run that ends anywhere else — at an opening delimiter, a code
/// span — is still matched past its end, and a URL going on there is not
/// linked rather than cut short.
fn find_bare_urls(
    text: &str,
    run: std::ops::Range<usize>,
    in_table: bool,
    closed: bool,
) -> Vec<(usize, usize, BareUrl)> {
    // A URL holds no whitespace: nothing past the next one can be part of a
    // match that starts inside the run.
    let hay_end = if closed {
        run.end
    } else {
        text[run.end..]
            .find(|c: char| c.is_whitespace() || c == '<')
            .map_or(text.len(), |k| run.end + k)
    };
    // Each pattern needs a literal — `://`, `www.`, `@` — inside its match,
    // and every match lies in `run.start..hay_end`: a pattern whose literal
    // is absent there cannot match, so it is neither compiled nor run. The
    // Unicode `\w` / `\s` classes make these four regexes ~20M
    // instructions to build — 5 ms, a third of a small Markdown file's
    // whole conversion — which a document without a bare URL never pays.
    let scope = &text[run.start..hay_end];
    let (has_url, has_www, has_email) = (
        scope.contains("://"),
        scope.contains("www."),
        scope.contains('@'),
    );
    if !(has_url || has_www || has_email) {
        return Vec::new();
    }
    let url = || cached_regex!(r"(?:https?|ftp)://([\w.\-]*?\.[\w.\-]+)[^<\s]*");
    let www = || cached_regex!(r"www\.([\w.\-]*?\.[\w.\-]+)[^<\s]*");
    let email = || cached_regex!(r"[\w.\-+]+@[\w.\-]*?\.[\w.\-]*[a-zA-Z0-9]");
    let email_whole = || cached_regex!(r"^[\w.\-+]+@[\w.\-]*?\.[\w.\-]*[a-zA-Z0-9]$");
    let entity_tail = cached_regex!(r"&[a-zA-Z]+;$");
    // The lookbehind `(?:^|(?<=[\s*_~(\uff00-\uffef]))`; a table cell's text
    // starts after its `|`.
    let starts_ok = |at: usize| match text[..at].chars().next_back() {
        // A link destination (`](https://…`) is no bare URL: marko reads the
        // link whole, which pulldown's math pass can keep it from seeing
        // (`[$$x$$](url)`).
        Some('(') if text[..at - 1].ends_with(']') => false,
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(c, '*' | '_' | '~' | '(')
                || ('\u{ff00}'..='\u{ffef}').contains(&c)
                || (in_table && c == '|')
        }
    };
    // The email alternative's lookahead `(?=[\s.<]|\Z)`, backtracking to a
    // shorter address as Python's regex engine would.
    let email_end = |start: usize, end: usize| -> Option<usize> {
        (start + 1..=end).rev().find(|&e| {
            text.is_char_boundary(e)
                && email_whole().is_match(&text[start..e])
                && text[e..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c == '.' || c == '<')
        })
    };
    let domain_ok = |domain: &str| {
        let parts: Vec<&str> = domain.split('.').collect();
        parts.len() >= 2 && !parts[parts.len() - 2..].iter().any(|p| p.contains('_'))
    };
    let mut found = Vec::new();
    let mut pos = run.start;
    while pos < run.end {
        let hay = &text[pos..hay_end];
        // The leftmost candidate of the three patterns (an `http` URL before
        // an address at the same spot, as the alternation orders them).
        let candidates = [
            has_url.then(|| url().captures(hay)).flatten().map(|c| {
                (
                    c.get(0).unwrap(),
                    c.get(1).map(|d| d.as_str()),
                    BareUrl::Url,
                )
            }),
            has_www.then(|| www().captures(hay)).flatten().map(|c| {
                (
                    c.get(0).unwrap(),
                    c.get(1).map(|d| d.as_str()),
                    BareUrl::Www,
                )
            }),
            has_email
                .then(|| email().find(hay))
                .flatten()
                .map(|m| (m, None, BareUrl::Email)),
        ];
        let Some((m, domain, kind)) = candidates
            .into_iter()
            .flatten()
            .min_by_key(|(m, _, kind)| (m.start(), *kind != BareUrl::Url))
        else {
            break;
        };
        let start = pos + m.start();
        if start >= run.end {
            break;
        }
        let next = |at: usize| at + text[at..].chars().next().map_or(1, char::len_utf8);
        if !starts_ok(start) {
            // Python's `finditer` retries one character on.
            pos = next(start);
            continue;
        }
        let mut full_end = pos + m.end();
        if kind == BareUrl::Email {
            match email_end(start, full_end) {
                Some(e) => full_end = e,
                None => {
                    pos = next(start);
                    continue;
                }
            }
        }
        pos = full_end;
        if domain.is_some_and(|d| !domain_ok(d)) {
            continue;
        }
        // The trailing trim, until it finds nothing: `?!.,:*_~`, a `)`
        // without its `(`, an entity.
        let whole = &text[start..full_end];
        let mut link = whole;
        let mut unmatched = (whole.matches(')').count()).saturating_sub(whole.matches('(').count());
        loop {
            if let Some(rest) = link.strip_suffix(['?', '!', '.', ',', ':', '*', '_', '~']) {
                link = rest;
            } else if let Some(rest) = link.strip_suffix(')').filter(|_| unmatched > 0) {
                unmatched -= 1;
                link = rest;
            } else if let Some(m) = entity_tail.find(link) {
                link = link.get(..m.start()).unwrap_or_default();
            } else {
                break;
            }
        }
        let end = start + link.len();
        if end <= run.end && end > start {
            found.push((start, end, kind));
        }
    }
    found
}

/// Link the GFM bare URLs (`https://…`, `www.…`, an address) of the text
/// runs, as marko's `gfm_el.Url` does and docling keeps since docling#4791
/// (#773): each becomes a link around its text — `Autolink` to the URL
/// (`http://` before a `www.`), or `Email` to the address. Text inside a
/// link, an image, a code or HTML block is left alone; a run is the
/// contiguous text events the parsers merge, so an escape (whose backslash
/// leaves a gap) ends one. Used by both parsers, after
/// [`fold_math_into_text`].
pub(super) fn link_bare_urls<'a>(
    raw: Vec<(Event<'a>, std::ops::Range<usize>)>,
    text: &'a str,
) -> Vec<(Event<'a>, std::ops::Range<usize>)> {
    let mut out = Vec::with_capacity(raw.len());
    let mut opaque = 0usize;
    let mut in_table = false;
    let mut k = 0;
    while k < raw.len() {
        match &raw[k].0 {
            Event::Start(
                Tag::Link { .. }
                | Tag::Image { .. }
                | Tag::CodeBlock(_)
                | Tag::HtmlBlock
                | Tag::MetadataBlock(_),
            ) => opaque += 1,
            Event::End(
                TagEnd::Link
                | TagEnd::Image
                | TagEnd::CodeBlock
                | TagEnd::HtmlBlock
                | TagEnd::MetadataBlock(_),
            ) => opaque = opaque.saturating_sub(1),
            Event::Start(Tag::Table(_)) => in_table = true,
            Event::End(TagEnd::Table) => in_table = false,
            _ => {}
        }
        if opaque > 0 || !matches!(raw[k].0, Event::Text(_)) {
            out.push(raw[k].clone());
            k += 1;
            continue;
        }
        let first = k;
        let mut run_end = raw[k].1.start;
        while let Some((Event::Text(_), r)) = raw.get(k) {
            if r.start != run_end {
                break;
            }
            run_end = r.end;
            k += 1;
        }
        let run = &raw[first..k];
        let closed = matches!(
            raw.get(k),
            Some((
                Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough),
                _
            ))
        );
        let urls = find_bare_urls(text, run[0].1.start..run_end, in_table, closed);
        // A span must not cut through a resolved reference (`&amp;`), whose
        // text is not its source.
        let plain = |t: &str, r: &std::ops::Range<usize>| text.get(r.clone()) == Some(t);
        let urls: Vec<_> = urls
            .into_iter()
            .filter(|&(s, e, _)| {
                run.iter().all(|(ev, r)| match ev {
                    Event::Text(t) if !plain(t, r) => {
                        let inside = |c: usize| r.start < c && c < r.end;
                        !inside(s) && !inside(e)
                    }
                    _ => true,
                })
            })
            .collect();
        if urls.is_empty() {
            out.extend(run.iter().cloned());
            continue;
        }
        // Re-emit the run, cut at the spans' edges.
        let mut pieces: Vec<(String, std::ops::Range<usize>)> = Vec::new();
        for (ev, r) in run {
            let Event::Text(t) = ev else { continue };
            if !plain(t, r) {
                pieces.push((t.to_string(), r.clone()));
                continue;
            }
            let mut cuts: Vec<usize> = urls
                .iter()
                .flat_map(|&(s, e, _)| [s, e])
                .filter(|&c| r.start < c && c < r.end)
                .collect();
            cuts.sort_unstable();
            let mut at = r.start;
            for c in cuts.into_iter().chain([r.end]) {
                if c > at {
                    pieces.push((text[at..c].to_string(), at..c));
                }
                at = c;
            }
        }
        let mut p = 0;
        for &(s, e, kind) in &urls {
            while p < pieces.len() && pieces[p].1.end <= s {
                out.push((Event::Text(pieces[p].0.clone().into()), pieces[p].1.clone()));
                p += 1;
            }
            let inner: Vec<_> = pieces[p..]
                .iter()
                .take_while(|(_, r)| r.end <= e)
                .cloned()
                .collect();
            p += inner.len();
            let label: String = inner.iter().map(|(t, _)| t.as_str()).collect();
            let (link_type, dest) = match kind {
                BareUrl::Url => (pulldown_cmark::LinkType::Autolink, label.clone()),
                BareUrl::Www => (
                    pulldown_cmark::LinkType::Autolink,
                    format!("http://{label}"),
                ),
                BareUrl::Email => (pulldown_cmark::LinkType::Email, label.clone()),
            };
            out.push((
                Event::Start(Tag::Link {
                    link_type,
                    dest_url: dest.into(),
                    title: "".into(),
                    id: "".into(),
                }),
                s..e,
            ));
            for (t, r) in inner {
                out.push((Event::Text(t.into()), r));
            }
            out.push((Event::End(TagEnd::Link), s..e));
        }
        for (t, r) in &pieces[p..] {
            out.push((Event::Text(t.clone().into()), r.clone()));
        }
    }
    out
}

/// Opening / closing marks of an inline formula folded into a text event in
/// [`InlineMath::Mark`] mode (#1377): Unicode private-use characters no
/// source text carries, so [`escape_outside_math`] can tell the formula's
/// LaTeX — kept verbatim — from the prose around it, which is escaped.
pub(super) const MATH_OPEN: char = '\u{E000}';
pub(super) const MATH_CLOSE: char = '\u{E001}';

/// What [`fold_math_into_text`] makes of an inline formula (`$x$` that
/// passes [`tex_math_dollars`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineMath {
    /// Folded into the text, its source wrapped in [`MATH_OPEN`] /
    /// [`MATH_CLOSE`]: the flat walk, whose runs merge across it.
    Mark,
    /// Left an `InlineMath` event: the item tree, where it is a formula item.
    Keep,
}

/// Pandoc's `tex_math_dollars` rule for an inline `$…$` at `range` (its
/// delimiters included): a non-space right after the opening `$`, a
/// non-space right before the closing one, and no digit right after it —
/// what tells a formula from prices (`$9 million ($158 million today)` is
/// text). pulldown's own rule lacks the digit test. Neither delimiter may
/// touch another `$` outside the span either: pulldown pairs a price with
/// half of a `$$…$$` further on (`a price of $5 … [$$E=mc^2$$](…)`), which
/// is neither.
pub(super) fn tex_math_dollars(text: &str, range: &std::ops::Range<usize>) -> bool {
    let Some(src) = text.get(range.clone()) else {
        return false;
    };
    let Some(inner) = src
        .strip_prefix('$')
        .and_then(|s| s.strip_suffix('$'))
        .filter(|s| !s.is_empty() && !s.starts_with('$'))
    else {
        return false;
    };
    let edge = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace());
    edge(inner.chars().next())
        && edge(inner.chars().next_back())
        && !text[range.end..].starts_with(|c: char| c.is_ascii_digit() || c == '$')
        && !text[..range.start].ends_with('$')
}

/// The LaTeX of a `$$…$$` at `range` that shares its block with other
/// content — in a sentence, a list item, a heading, a table cell — when it
/// reads as a formula (#1501): [`tex_math_dollars`]' rule for `$$`, so
/// `$$ to $$$` and other runs of dollars stay the text they are.
fn running_display_math<'a>(text: &'a str, range: &std::ops::Range<usize>) -> Option<&'a str> {
    let inner = text
        .get(range.clone())?
        .strip_prefix("$$")?
        .strip_suffix("$$")?;
    let edge = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace() && c != '$');
    (edge(inner.chars().next())
        && edge(inner.chars().next_back())
        && !matches!(text.as_bytes().get(range.end), Some(b'0'..=b'9' | b'$'))
        && !text[..range.start].ends_with('$'))
    .then_some(inner)
}

/// Math (`ENABLE_MATH`): a display formula that is a paragraph of its own —
/// `Start(Paragraph) DisplayMath End(Paragraph)` — stays an event for the
/// block parser to make a formula item of; an inline formula `$x$` (#1377)
/// is marked or kept as `inline` says, and so is a `$$…$$` among other
/// content ([`running_display_math`]) — inline there, since the item model
/// has one kind of formula run; every other math event (a `$$…$$` in a
/// link's label, as upstream's corpus pins it, a `$` pulldown paired that
/// Pandoc's rule does not) is folded back into a text event spelled exactly
/// as the source — delimiters included — so the contiguity merge that
/// follows, and every output, see the text they always did (`costs $5 and
/// $6` is one run, not three). Used by both parsers.
///
/// Before #1377 inline formulas were folded too, as docling's marko does
/// (it has no math): the text was then Markdown-escaped like any other, so
/// `$H_2O$` reached every export as `$H\_2O$` and `->` as `-&gt;`, and the
/// LaTeX / Typst exporters' formula scan received corrupted LaTeX.
pub(super) fn fold_math_into_text<'a>(
    raw: Vec<(Event<'a>, std::ops::Range<usize>)>,
    text: &'a str,
    inline: InlineMath,
) -> Vec<(Event<'a>, std::ops::Range<usize>)> {
    let raw = split_display_math_paragraphs(raw);
    let standalone = |k: usize| {
        matches!(
            raw.get(k.wrapping_sub(1)),
            Some((Event::Start(Tag::Paragraph), _))
        ) && matches!(raw.get(k + 1), Some((Event::End(TagEnd::Paragraph), _)))
    };
    let marked = |source: String| Event::Text(format!("{MATH_OPEN}{source}{MATH_CLOSE}").into());
    let mut links = 0usize;
    raw.iter()
        .enumerate()
        .map(|(k, (event, range))| {
            let event = match event {
                Event::DisplayMath(_) if standalone(k) => event.clone(),
                Event::InlineMath(_) if tex_math_dollars(text, range) => match inline {
                    InlineMath::Keep => event.clone(),
                    InlineMath::Mark => {
                        marked(text.get(range.clone()).unwrap_or_default().to_string())
                    }
                },
                Event::InlineMath(_) | Event::DisplayMath(_) => {
                    let display = matches!(event, Event::DisplayMath(_)) && links == 0;
                    match running_display_math(text, range).filter(|_| display) {
                        Some(latex) => match inline {
                            InlineMath::Keep => Event::InlineMath(latex.into()),
                            InlineMath::Mark => marked(format!("${latex}$")),
                        },
                        None => Event::Text(text.get(range.clone()).unwrap_or("").into()),
                    }
                }
                _ => event.clone(),
            };
            match event {
                Event::Start(Tag::Link { .. }) => links += 1,
                Event::End(TagEnd::Link) => links = links.saturating_sub(1),
                _ => {}
            }
            (event, range.clone())
        })
        .collect()
}

/// docling-core's text escape (`\_`, `& < >`) applied outside the inline
/// formulas [`InlineMath::Mark`] wrapped; a formula is copied verbatim,
/// its marks dropped. `escape` is the escape the run would get whole.
pub(super) fn escape_outside_math(text: &str, escape: impl Fn(&str) -> String) -> String {
    if !text.contains(MATH_OPEN) {
        return escape(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(MATH_OPEN) {
        out.push_str(&escape(&rest[..open]));
        let after = &rest[open + MATH_OPEN.len_utf8()..];
        let close = after.find(MATH_CLOSE).unwrap_or(after.len());
        out.push_str(&after[..close]);
        rest = after.get(close + MATH_CLOSE.len_utf8()..).unwrap_or("");
    }
    out.push_str(&escape(rest));
    out
}

/// [`escape_outside_math`] with no escape: the marks dropped.
pub(super) fn strip_math_marks(text: &str) -> String {
    text.replace([MATH_OPEN, MATH_CLOSE], "")
}

/// #1344: a display formula on lines of its own inside a paragraph — the
/// `$$` / `\[` opener on the line right after a prose line, as LaTeX
/// exports, notebooks and LLM answers write it — ends that paragraph.
/// CommonMark has no such block (the line is a paragraph continuation, so
/// pulldown yields `Start(Paragraph) Text SoftBreak DisplayMath …`), and
/// [`fold_math_into_text`] would fold it back into `$$…$$` text. Here the
/// paragraph is cut around every `DisplayMath` that sits at the paragraph's
/// top level (not in emphasis or a link) with a line break or the
/// paragraph's edge on both sides: the prose before and after become
/// paragraphs of their own and the formula a standalone one, exactly the
/// events a blank-line-separated source gives. Math in the middle of a line
/// (`a $$x$$ b`) has text next to it and stays prose; a tight list item's
/// text has no paragraph and is left as it was. An extension, like the math
/// itself (`docs/MIGRATION.md`).
fn split_display_math_paragraphs<'a>(
    raw: Vec<(Event<'a>, std::ops::Range<usize>)>,
) -> Vec<(Event<'a>, std::ops::Range<usize>)> {
    type Seg<'a> = Vec<(Event<'a>, std::ops::Range<usize>)>;
    let is_break = |e: &Event| matches!(e, Event::SoftBreak | Event::HardBreak);
    if !raw.iter().any(|(e, _)| matches!(e, Event::DisplayMath(_))) {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() + 8);
    let mut it = raw.into_iter();
    while let Some((event, range)) = it.next() {
        if !matches!(event, Event::Start(Tag::Paragraph)) {
            out.push((event, range));
            continue;
        }
        // Paragraphs don't nest: collect the body up to its end.
        let mut body = Vec::new();
        let mut end = None;
        for (e, r) in it.by_ref() {
            if matches!(e, Event::End(TagEnd::Paragraph)) {
                end = Some((e, r));
                break;
            }
            body.push((e, r));
        }
        // The indices of the formulas that stand on lines of their own.
        let mut depth = 0usize;
        let mut cuts = Vec::new();
        for (k, (e, _)) in body.iter().enumerate() {
            match e {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                Event::DisplayMath(_)
                    if depth == 0
                        && (k == 0 || is_break(&body[k - 1].0))
                        && body.get(k + 1).is_none_or(|(n, _)| is_break(n)) =>
                {
                    cuts.push(k)
                }
                _ => {}
            }
        }
        if cuts.is_empty() || body.len() == 1 {
            out.push((event, range));
            out.extend(body);
            out.extend(end);
            continue;
        }
        // Emit `[from, to)` of the body as a paragraph, line breaks at its
        // edges dropped (a run of only breaks emits nothing).
        let emit = |seg: &mut Seg<'a>, out: &mut Seg<'a>| {
            while seg.first().is_some_and(|(e, _)| is_break(e)) {
                seg.remove(0);
            }
            while seg.last().is_some_and(|(e, _)| is_break(e)) {
                seg.pop();
            }
            if let (Some(first), Some(last)) = (seg.first(), seg.last()) {
                let span = first.1.start..last.1.end;
                out.push((Event::Start(Tag::Paragraph), span.clone()));
                out.append(seg);
                out.push((Event::End(TagEnd::Paragraph), span));
            }
            seg.clear();
        };
        let mut seg = Vec::new();
        let mut cut_iter = cuts.into_iter().peekable();
        for (k, item) in body.into_iter().enumerate() {
            if cut_iter.peek() == Some(&k) {
                cut_iter.next();
                emit(&mut seg, &mut out);
                seg.push(item);
                emit(&mut seg, &mut out);
            } else {
                seg.push(item);
            }
        }
        emit(&mut seg, &mut out);
    }
    out
}

/// Is this trimmed line a GFM table delimiter row (`--- | :---:` …)? Every
/// `|`-separated cell must be `-`s with optional edge colons, and at least one
/// pipe must be present (a bare `---` is a thematic break / setext underline).
fn is_delimiter_row(line: &str) -> bool {
    let line = line.trim();
    if !line.contains('|') {
        return false;
    }
    line.trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .all(|cell| {
            let dashes = cell.trim().trim_start_matches(':').trim_end_matches(':');
            !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
        })
}

/// GFM leaves a table row's edge pipes optional, but pulldown-cmark only
/// enters table mode on a leading one — a table written `Region | Q1` over a
/// `--- | ---` delimiter row came out as plain text (docling 2.122 reads it,
/// docling#3817). Detect that shape — a pipe-carrying line whose next line is
/// a delimiter row with the same cell count — and normalize the whole block's
/// edge pipes so pulldown parses it like the canonical spelling. Fenced code
/// is left untouched, and input with no such table borrows unchanged.
fn normalize_table_edge_pipes(text: &str) -> std::borrow::Cow<'_, str> {
    let cell_count = |line: &str| {
        line.trim()
            .trim_start_matches('|')
            .trim_end_matches('|')
            .split('|')
            .count()
    };
    let is_fence = |line: &str| {
        let t = line.trim_start();
        t.starts_with("```") || t.starts_with("~~~")
    };

    let lines: Vec<&str> = text.split('\n').collect();
    let mut needs_fix = false;
    {
        let mut in_fence = false;
        for w in lines.windows(2) {
            let head = w[0].trim_end_matches('\r');
            if is_fence(head) {
                in_fence = !in_fence;
                continue;
            }
            let delim = w[1].trim_end_matches('\r');
            if !in_fence
                && head.contains('|')
                && !head.trim_start().starts_with('|')
                && is_delimiter_row(delim)
                && cell_count(head) == cell_count(delim)
            {
                needs_fix = true;
                break;
            }
        }
    }
    if !needs_fix {
        return std::borrow::Cow::Borrowed(text);
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let head = lines[i].trim_end_matches('\r');
        if is_fence(head) {
            in_fence = !in_fence;
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        let is_table_start = !in_fence
            && head.contains('|')
            && !head.trim_start().starts_with('|')
            && lines
                .get(i + 1)
                .is_some_and(|d| is_delimiter_row(d.trim_end_matches('\r')))
            && cell_count(head) == cell_count(lines[i + 1].trim_end_matches('\r'));
        if !is_table_start {
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        // The block runs while lines keep carrying pipes; each gets both edge
        // pipes (rows already carrying one keep it).
        while i < lines.len() {
            let (body, cr) = match lines[i].strip_suffix('\r') {
                Some(b) => (b, "\r"),
                None => (lines[i], ""),
            };
            if !body.contains('|') || body.trim().is_empty() {
                break;
            }
            let t = body.trim();
            let mut fixed = String::with_capacity(t.len() + 4);
            if !t.starts_with('|') {
                fixed.push_str("| ");
            }
            fixed.push_str(t);
            if !t.ends_with('|') {
                fixed.push_str(" |");
            }
            fixed.push_str(cr);
            out.push(fixed);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out.join("\n"))
}

/// GFM lets spaces *or tabs* stand around a delimiter row's dashes;
/// pulldown-cmark (0.13) takes a tab for "no table", and the rows came out as
/// one paragraph (#1514). A tab in a delimiter row under a header with as
/// many cells becomes a space — in a quote or a list item too, outside code.
/// Input without one borrows unchanged.
fn untab_delimiter_rows(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\t') {
        return std::borrow::Cow::Borrowed(text);
    }
    let quote = [' ', '\t', '>'];
    let cells = |line: &str| line.trim().trim_matches('|').split('|').count();
    // The header's row without the quote and list markers it stands behind;
    // none when it is indented as code.
    let header = |line: &'_ str| -> Option<usize> {
        let columns: usize = (line.bytes())
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .map(|b| if b == b'\t' { 4 } else { 1 })
            .sum();
        let marker = cached_regex!(r"^(?:[-*+]|[0-9]{1,9}[.)])[ \t]+");
        let row = line.trim_start_matches(quote);
        let row = marker.replace(row, "");
        (columns < 4 && row.contains('|')).then(|| cells(&row))
    };
    let mut out: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut above: Option<usize> = None;
    let mut changed = false;
    for line in text.split('\n') {
        let body = line.trim_start_matches(quote);
        let mark = ["```", "~~~"].into_iter().find(|m| body.starts_with(m));
        let fenced = fence.is_some() || mark.is_some();
        match (fence, mark) {
            (None, Some(_)) => fence = mark,
            (Some(open), Some(m)) if open == m => fence = None,
            _ => {}
        }
        if !fenced && body.contains('\t') && is_delimiter_row(body) && above == Some(cells(body)) {
            let prefix = line.strip_suffix(body).unwrap_or_default();
            out.push(format!("{prefix}{}", body.replace('\t', " ")).into());
            changed = true;
        } else {
            out.push(line.into());
        }
        above = if fenced { None } else { header(line) };
    }
    if changed {
        out.join("\n").into()
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// TeX's own math delimiters (#1274): `\(…\)` is rewritten to `$…$` and a
/// `\[…\]` display — `\[` opening a line, `\]` closing one — to `$$…$$`, so
/// pulldown's `ENABLE_MATH` reads them exactly as the dollar spellings (a
/// standalone display is a formula item, inline math stays text spelled
/// `$…$`, which the Typst export reads as math). CommonMark itself takes
/// `\(` / `\[` for escaped punctuation, so the LaTeX, notebook and LLM
/// exports that write them came out as `(a^2 …)` with the math mangled by
/// emphasis. docling's marko has no math at all; this is an extension
/// (`docs/MIGRATION.md`). Left literal: fenced and indented code, code
/// spans, an escaped backslash (`\\(`), an opener with no closer in its
/// paragraph, a body holding `$`, and a mid-line `\[…\]` — Markdown's
/// escaped brackets (`\[1\]`, `\[x\]`), not a display. Input without a
/// `\(` / `\[` borrows unchanged.
fn normalize_tex_math(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("\\(") && !text.contains("\\[") {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut block = String::new();
    // An open fence: its character and length.
    let mut fence: Option<(char, usize)> = None;
    let mut prev_blank = true;
    let mut in_indented_code = false;
    let flush = |block: &mut String, out: &mut String| {
        if !block.is_empty() {
            out.push_str(&tex_math_block(block));
            block.clear();
        }
    };
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let indent = body.len() - body.trim_start_matches(' ').len();
        let trimmed = body.trim_start();
        let fence_run = |t: &str| -> Option<(char, usize)> {
            let c = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
            let n = t.chars().take_while(|&x| x == c).count();
            (n >= 3).then_some((c, n))
        };
        if let Some((c, n)) = fence {
            out.push_str(line);
            if indent <= 3 {
                if let Some((c2, n2)) = fence_run(trimmed) {
                    if c2 == c && n2 >= n && trimmed[n2..].trim().is_empty() {
                        fence = None;
                    }
                }
            }
            prev_blank = false;
            continue;
        }
        let blank = trimmed.is_empty();
        let opens_fence = indent <= 3 && fence_run(trimmed).is_some();
        let indented =
            !blank && (body.starts_with('\t') || indent >= 4) && (prev_blank || in_indented_code);
        if blank || opens_fence || indented {
            flush(&mut block, &mut out);
            if opens_fence {
                fence = fence_run(trimmed);
            }
            in_indented_code = indented || (in_indented_code && blank);
            out.push_str(line);
        } else {
            in_indented_code = false;
            block.push_str(line);
        }
        prev_blank = blank;
    }
    flush(&mut block, &mut out);
    std::borrow::Cow::Owned(out)
}

/// [`normalize_tex_math`] over one paragraph-like run of prose lines.
fn tex_math_block(block: &str) -> String {
    let b = block.as_bytes();
    let mut out = String::with_capacity(block.len());
    let mut i = 0;
    // `\` + `c` at `at`, the backslash itself unescaped (the scan below
    // steps over escape pairs, so a backslash it stops on starts one).
    let pair = |at: usize, c: u8| b.get(at) == Some(&b'\\') && b.get(at + 1) == Some(&c);
    // The unescaped `\` + `close` closing a span opened before `from`.
    let closer = |from: usize, close: u8| -> Option<usize> {
        let mut k = from;
        while k + 1 < b.len() {
            if b[k] == b'\\' {
                if b[k + 1] == close {
                    return Some(k);
                }
                k += 2;
            } else {
                k += 1;
            }
        }
        None
    };
    let line_start = |at: usize| {
        block[..at]
            .rsplit('\n')
            .next()
            .is_some_and(|l| l.trim().is_empty())
    };
    let line_end = |at: usize| {
        block[at..]
            .split('\n')
            .next()
            .is_some_and(|l| l.trim().is_empty())
    };
    while i < b.len() {
        match b[i] {
            b'`' => {
                // A code span: the run, its body and the closing run of the
                // same length are copied verbatim; an unclosed run is text.
                let n = b[i..].iter().take_while(|&&c| c == b'`').count();
                let mut k = i + n;
                let mut end = i + n;
                while k < b.len() {
                    if b[k] == b'`' {
                        let m = b[k..].iter().take_while(|&&c| c == b'`').count();
                        if m == n {
                            end = k + m;
                            break;
                        }
                        k += m;
                    } else {
                        k += 1;
                    }
                }
                out.push_str(&block[i..end]);
                i = end;
            }
            b'\\' if pair(i, b'(') || (pair(i, b'[') && line_start(i)) => {
                let display = b[i + 1] == b'[';
                let close = if display { b']' } else { b')' };
                let span = closer(i + 2, close).filter(|&k| {
                    let inner = &block[i + 2..k];
                    !inner.trim().is_empty()
                        && !inner.contains('$')
                        && (!display || line_end(k + 2))
                });
                match span {
                    Some(k) => {
                        let inner = block[i + 2..k].trim();
                        let delim = if display { "$$" } else { "$" };
                        out.push_str(delim);
                        out.push_str(inner);
                        out.push_str(delim);
                        i = k + 2;
                    }
                    None => {
                        out.push_str(&block[i..i + 2]);
                        i += 2;
                    }
                }
            }
            b'\\' => {
                // An escape pair (`\\`, `\*`, …) is copied whole, so an
                // escaped backslash never opens math (`\\(x\\)`).
                let n = block[i + 1..].chars().next().map_or(0, char::len_utf8);
                out.push_str(&block[i..i + 1 + n]);
                i += 1 + n;
            }
            _ => {
                let n = block[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&block[i..i + n]);
                i += n;
            }
        }
    }
    out
}

/// Whether the byte at `at` is a backslash escape's escaped character: an
/// odd number of backslashes right before it (an even run is escaped
/// backslashes, not an escape of what follows).
pub(super) fn escaped_at(text: &str, at: usize) -> bool {
    let run = text.as_bytes()[..at.min(text.len())]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    run % 2 == 1
}

/// docling's `_strip_frontmatter` (docling#4596): the text after a leading
/// `---` … `---` (or `...`) block that is a YAML *mapping*, else the text
/// unchanged. As in Pandoc, an opening `---` followed by a blank line is a
/// thematic break, and an empty block is not a mapping. Upstream asks
/// `yaml.safe_load`; [`is_yaml_mapping`] is a conservative stand-in, so no
/// YAML parser enters the library for one test.
fn strip_frontmatter(text: &str) -> &str {
    split_frontmatter(text).map_or(text, |(_, rest)| rest)
}

/// The leading frontmatter of `text` as `(YAML body, the text after it)`,
/// under [`strip_frontmatter`]'s rules; `None` when there is none.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    fn line_body(l: &str) -> &str {
        l.trim_end_matches('\n').trim_end_matches('\r')
    }
    if line_body(first).trim_end_matches([' ', '\t']) != "---" || !first.ends_with('\n') {
        return None;
    }
    let mut offset = first.len();
    let mut body_end = None;
    for (n, line) in lines.enumerate() {
        let content = line_body(line);
        if n == 0 && content.trim_matches([' ', '\t']).is_empty() {
            return None;
        }
        let fence = content.trim_end_matches([' ', '\t']);
        if fence == "---" || fence == "..." {
            body_end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (body_end, end) = body_end?;
    let body = &text[first.len()..body_end];
    is_yaml_mapping(body).then(|| (body, &text[end..]))
}

/// The document metadata a Markdown file's YAML frontmatter declares
/// (#1275) — Pandoc's metadata block, which docling drops (#1022): `title`,
/// `author` / `authors` (a name, a list of names, or Pandoc's list of
/// `name:` mappings), `date`, `lang` / `language`, `subject`, `description`
/// / `abstract`, `keywords` / `tags` (a list or a comma-separated string),
/// `publisher`, `rights` / `copyright`, `identifier`; any other key with a
/// plain value lands in `properties`. Read only into the in-memory
/// [`DocumentMetadata`] — the Pandoc export's `meta` (#836), and the JSON /
/// Markdown front matter when `metadata_output` asks — so the default
/// exports are unchanged. Like [`is_yaml_mapping`] this is a reader for the
/// block shapes frontmatter is written in (scalars — plain, quoted, `|` /
/// `>` blocks — flow `[…]` lists, `- ` lists, one level of mappings), not a
/// YAML parser; what it does not understand is skipped.
pub(crate) fn frontmatter_metadata(text: &str) -> DocumentMetadata {
    let mut m = DocumentMetadata::default();
    let Some((body, _)) = split_frontmatter(text) else {
        return m;
    };
    for (key, value) in yaml_entries(body) {
        let one = || value.first_scalar();
        match key.to_ascii_lowercase().as_str() {
            "title" => m.title = one(),
            "author" | "authors" => m.authors = value.names(),
            "date" => m.date = one(),
            "lang" | "language" => m.language = one(),
            "subject" => m.subject = one(),
            "description" | "abstract" if m.description.is_none() => m.description = one(),
            "keywords" | "tags" => {
                m.keywords = match value {
                    YamlValue::Scalar(s) => s
                        .split([',', ';'])
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(str::to_string)
                        .collect(),
                    v => v.names(),
                }
            }
            "publisher" => m.publisher = one(),
            "rights" | "copyright" => m.rights = one(),
            "identifier" => m.identifier = one(),
            other => {
                if let YamlValue::Scalar(s) = value {
                    if !s.is_empty() {
                        m.properties.insert(other.to_string(), s);
                    }
                }
            }
        }
    }
    m
}

/// A frontmatter value, as far as [`frontmatter_metadata`] reads one.
#[derive(Debug, PartialEq)]
enum YamlValue {
    Scalar(String),
    List(Vec<YamlValue>),
    Map(Vec<(String, YamlValue)>),
}

impl YamlValue {
    fn first_scalar(&self) -> Option<String> {
        match self {
            Self::Scalar(s) => (!s.is_empty()).then(|| s.clone()),
            Self::List(items) => items.iter().find_map(Self::first_scalar),
            Self::Map(_) => self.name(),
        }
    }

    /// A person or keyword: a scalar, or a mapping's `name` (Pandoc's
    /// `author: [{name: …, affiliation: …}]`).
    fn name(&self) -> Option<String> {
        match self {
            Self::Scalar(s) => (!s.is_empty()).then(|| s.clone()),
            Self::Map(entries) => entries
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                .and_then(|(_, v)| v.first_scalar()),
            Self::List(_) => None,
        }
    }

    fn names(&self) -> Vec<String> {
        match self {
            Self::List(items) => items.iter().filter_map(Self::name).collect(),
            v => v.name().into_iter().collect(),
        }
    }
}

/// The top-level `key: value` entries of a frontmatter body.
fn yaml_entries(body: &str) -> Vec<(String, YamlValue)> {
    let lines: Vec<&str> = body
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with('#')
        })
        .collect();
    let mut i = 0;
    yaml_mapping(&lines, &mut i, 0)
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// A block mapping whose keys sit at `indent`, from `lines[*i]` on.
fn yaml_mapping(lines: &[&str], i: &mut usize, indent: usize) -> Vec<(String, YamlValue)> {
    let mut out = Vec::new();
    while *i < lines.len() && indent_of(lines[*i]) == indent {
        let line = lines[*i].trim_start_matches(' ');
        if line.starts_with("- ") || line == "-" {
            break;
        }
        let Some((key, rest)) = split_key(line) else {
            *i += 1;
            continue;
        };
        *i += 1;
        out.push((key, yaml_value(rest, lines, i, indent)));
    }
    out
}

/// `key: rest` → `(key, rest)`, the key unquoted.
fn split_key(line: &str) -> Option<(String, &str)> {
    let (key, rest) = if let Some(q) = line.strip_prefix(['"', '\'']) {
        let quote = line.as_bytes()[0] as char;
        let close = q.find(quote)?;
        (&q[..close], q[close + 1..].trim_start().strip_prefix(':')?)
    } else {
        let colon = line
            .find(": ")
            .or_else(|| line.strip_suffix(':').map(|k| k.len()))?;
        (&line[..colon], &line[colon + 1..])
    };
    Some((key.trim().to_string(), rest.trim()))
}

/// The value after `key:` (`rest`, the line's remainder): inline, or the
/// block below it, deeper than the key (a `- ` list may sit at its depth).
fn yaml_value(rest: &str, lines: &[&str], i: &mut usize, indent: usize) -> YamlValue {
    let rest = strip_comment(rest);
    if rest.starts_with('|') || rest.starts_with('>') {
        let folded = rest.starts_with('>');
        let mut parts = Vec::new();
        while *i < lines.len() && indent_of(lines[*i]) > indent {
            parts.push(lines[*i].trim());
            *i += 1;
        }
        return YamlValue::Scalar(parts.join(if folded { " " } else { "\n" }));
    }
    if !rest.is_empty() {
        return flow_value(rest);
    }
    let Some(next) = lines.get(*i) else {
        return YamlValue::Scalar(String::new());
    };
    let next_indent = indent_of(next);
    let item = next.trim_start().starts_with("- ") || next.trim_start() == "-";
    if item && next_indent >= indent {
        return YamlValue::List(yaml_list(lines, i, next_indent));
    }
    if next_indent > indent {
        return YamlValue::Map(yaml_mapping(lines, i, next_indent));
    }
    YamlValue::Scalar(String::new())
}

/// A block list whose `- ` markers sit at `indent`.
fn yaml_list(lines: &[&str], i: &mut usize, indent: usize) -> Vec<YamlValue> {
    let mut out = Vec::new();
    while *i < lines.len() && indent_of(lines[*i]) == indent {
        let line = lines[*i].trim_start_matches(' ');
        let Some(rest) = line.strip_prefix('-') else {
            break;
        };
        if !(rest.is_empty() || rest.starts_with(' ')) {
            break;
        }
        let rest = rest.trim_start();
        *i += 1;
        // `- name: Ada` opens a mapping whose further keys line up with
        // `name`, two or more columns in.
        if let Some((key, value)) =
            split_key(rest).filter(|_| !rest.starts_with(['"', '\'', '[', '{']))
        {
            let key_indent = indent + (line.len() - rest.len());
            let mut entries = vec![(key, yaml_value(value, lines, i, key_indent))];
            entries.extend(yaml_mapping(lines, i, key_indent));
            out.push(YamlValue::Map(entries));
        } else {
            out.push(flow_value(strip_comment(rest)));
        }
    }
    out
}

/// A one-line value: a flow list `[a, "b, c"]`, else a scalar.
fn flow_value(s: &str) -> YamlValue {
    match s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(inner) => {
            let mut items = Vec::new();
            let (mut cur, mut quote) = (String::new(), None::<char>);
            for c in inner.chars() {
                match quote {
                    Some(q) if c == q => quote = None,
                    None if c == '"' || c == '\'' => quote = Some(c),
                    None if c == ',' => items.push(std::mem::take(&mut cur)),
                    _ => {}
                }
                cur.push(c);
            }
            items.push(cur);
            YamlValue::List(
                items
                    .iter()
                    .map(|t| t.trim().trim_start_matches(','))
                    .map(|t| YamlValue::Scalar(scalar(t.trim())))
                    .filter(|v| v != &YamlValue::Scalar(String::new()))
                    .collect(),
            )
        }
        None => YamlValue::Scalar(scalar(s)),
    }
}

/// A plain or quoted scalar's text.
fn scalar(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::new();
        let mut chars = s[1..s.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_string()
}

/// The value without a trailing ` # comment` (outside quotes).
fn strip_comment(s: &str) -> &str {
    let mut quote = None;
    let mut prev = ' ';
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' && (prev == ' ' || prev == '\t') => return s[..i].trim_end(),
            None => {}
        }
        prev = c;
    }
    s.trim()
}

/// Whether a frontmatter block reads as a YAML mapping: its first
/// significant line is a `key:` entry (or a `{…}` flow mapping), every line
/// at that indentation is another entry (or a `- ` item of the entry above,
/// which YAML allows unindented), deeper lines continue an entry, and the
/// flow brackets and quotes balance. A block of prose (`Just a sentence`,
/// a setext heading), a list or an unclosed `[` is not one — upstream's
/// `yaml.safe_load` gives a string, a list or an error for those. YAML that
/// this misjudges (a complex `?` key, tab indentation) keeps its text.
fn is_yaml_mapping(body: &str) -> bool {
    let key = cached_regex!(
        r#"^(?:"[^"]*"|'[^']*'|[^\s#\-?:,\[\]{}!&*|>'"%@`][^#]*?|-[^\s#][^#]*?)[ \t]*:(?:[ \t]|$)"#
    );
    let mut base: Option<usize> = None;
    let mut entries = 0usize;
    let (mut depth, mut quote) = (0i32, None::<char>);
    for raw in body.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim_start_matches(' ');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with('\t') {
            return false;
        }
        let indent = line.len() - trimmed.len();
        match base {
            None => {
                if trimmed.starts_with('{') {
                    entries += 1;
                } else if !key.is_match(trimmed) {
                    return false;
                }
                base = Some(indent);
                entries += 1;
            }
            Some(b) if indent == b && depth == 0 && quote.is_none() => {
                let item = trimmed == "-" || trimmed.starts_with("- ");
                if !(key.is_match(trimmed) || item) {
                    return false;
                }
                entries += usize::from(!item);
            }
            Some(b) if indent < b => return false,
            Some(_) => {}
        }
        // Flow brackets and quotes, outside comments.
        let mut prev = ' ';
        for ch in trimmed.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => {}
                None => match ch {
                    '#' if prev == ' ' || prev == '\t' => break,
                    '"' | '\'' if matches!(prev, ' ' | ':' | '[' | '{' | ',') => quote = Some(ch),
                    '[' | '{' => depth += 1,
                    ']' | '}' => depth -= 1,
                    _ => {}
                },
            }
            if depth < 0 {
                return false;
            }
            prev = ch;
        }
        // A single-quoted or double-quoted scalar may span lines; a quote
        // still open at the block's end is an error (checked below).
    }
    entries > 0 && depth == 0 && quote.is_none()
}

impl DeclarativeBackend for MarkdownBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        self.convert_with(source, true)
    }
}

impl MarkdownBackend {
    /// [`DeclarativeBackend::convert`]; `one_walk` off forces the flat walk
    /// for the nodes — what the tests compare the tree's lowering against.
    fn convert_with(
        &self,
        source: &SourceDocument,
        one_walk: bool,
    ) -> Result<DoclingDocument, ConversionError> {
        // GFM makes a table row's edge pipes optional, but pulldown-cmark only
        // recognizes a table whose header starts with one. docling 2.122
        // (docling#3817) reads the pipe-less spelling; normalizing the edges
        // up front lets pulldown parse the same tables. `text` stays borrowed
        // (no allocation) when nothing needs normalizing — the common case.
        let text = source.text()?;
        // docling#4596 (#1022): a leading YAML frontmatter block is metadata,
        // not content — dropped before either walk parses the text.
        let text = strip_frontmatter(&text);
        let untabbed = untab_delimiter_rows(text);
        let normalized = normalize_table_edge_pipes(untabbed.as_ref());
        let math = normalize_tex_math(normalized.as_ref());
        let text = math.as_ref();
        let mut opts = Options::empty();
        opts.insert(Options::ENABLE_TABLES);
        opts.insert(Options::ENABLE_STRIKETHROUGH);
        opts.insert(Options::ENABLE_MATH);

        // One resolver (and one per-document budget) for both walks; the
        // `None` tier keeps the no-op resolver, so the default path is the
        // pre-#646 one.
        // A source with in-memory assets (#1276) gets the resolver under
        // the `None` tier too, for those assets alone.
        let fs_resolver = FsImageResolver::for_source(source, self.images.clone());
        let images: &dyn ImageResolver = match &fs_resolver {
            Some(resolver) => resolver,
            None => &NoFetch,
        };
        let mut doc = DoclingDocument::new(&source.name);
        // Markdown is written in Pandoc's syntax: its `[@key]` citations are
        // `Cite`s in the Pandoc export (#1275).
        doc.pandoc_citations = true;
        // docling's item tree — marko's CommonMark view of the document,
        // walked as upstream does ([`super::md_tree`]) — is what the JSON
        // serializes, and for a document that is Markdown through and
        // through it is the only walk (#1426): the flat nodes every other
        // serializer reads are lowered from it ([`super::lower`]), so the
        // two descriptions cannot drift apart.
        //
        // The flat walk below still builds the nodes under `strict`, whose
        // nodes differ by design (inline code, hard breaks, a code block's
        // language as written).
        let tree = super::md_tree::build_tree(text, images);
        // Straight from the tree ([`super::tree_lower`]); a tree it does not
        // read is left to the flat walk.
        let one_walk =
            one_walk && !self.strict && super::tree_lower::reads(&tree, TreeFlavor::Markdown);
        doc.tree = Some(tree);
        if one_walk {
            // Owed, not built: a conversion to JSON never lowers them.
            super::lower::lower_tree(&mut doc, TreeFlavor::Markdown);
            return Ok(doc);
        }
        // The flat walk parses the text itself — only now, so the one walk
        // above does not pay for a parse it has no use for.
        let events = flat_events(text, opts);
        let mut i = 0;
        self.parse_blocks(&events, &mut i, doc.nodes_mut(), 0, Stop::Eof, 0, images);
        Ok(doc)
    }
}

/// The flat walk's events: pulldown's, with marko's strikethrough rule, math
/// and bare URLs folded in and neighbouring text events merged into one run.
fn flat_events(text: &str, opts: Options) -> Vec<Event<'_>> {
    // Merge neighbouring text events into one run. pulldown splits both
    // `[11]` (a failed link) and `2\.` (an escape) into several text
    // events; the escape leaves an offset gap — the backslash. docling
    // merges marko's neighbouring `RawText` and escaped `Literal` nodes
    // into one run too (docling#4991, #1022: `snake\_case here` is one
    // text, not `snake` / `_` / `case here`), as it always did for a
    // table cell's plain text (docling#4313: `a\|b` is the cell `a|b`).
    let raw = super::md_extensions::events(text, opts);
    let raw = marko_strikethrough(raw, text);
    let raw = link_bare_urls(fold_math_into_text(raw, text, InlineMath::Mark), text);
    let raw = super::md_extensions::footnote_markers(raw, text);
    let mut events: Vec<Event> = Vec::with_capacity(raw.len());
    let mut k = 0;
    while k < raw.len() {
        if matches!(raw[k].0, Event::Text(_)) {
            let mut merged = String::new();
            let mut end = raw[k].1.start;
            while let Some((Event::Text(t), range)) = raw.get(k) {
                let escape_gap = escaped_at(text, range.start) && range.start == end + 1;
                if range.start != end && !escape_gap {
                    break;
                }
                merged.push_str(t);
                end = range.end;
                k += 1;
            }
            events.push(Event::Text(merged.into()));
        } else {
            events.push(raw[k].0.clone());
            k += 1;
        }
    }
    events
}

/// What terminates a `parse_blocks` run.
#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Eof,
    BlockQuote,
    /// The blocks of a list item after its text: up to its `End(Item)`,
    /// left for `parse_item` to consume.
    Item,
}

/// Deepest block nesting (block quotes, lists) the parser descends into —
/// markdown-it's `maxNesting`, which is what docling's Markdown backend runs
/// on. Deeper structure is skipped: `parse_blocks`/`parse_list`/`parse_item`
/// recurse per level, and 50 000 `>` (48 KB) or a 5 000-level list overflowed
/// the stack — an abort, not an error.
const MAX_NESTING: u16 = 100;

/// Skip the balanced event subtree that starts at the `Start` event under
/// `*i` (inclusive of its `End`), without recursion.
pub(super) fn skip_subtree(events: &[Event], i: &mut usize) {
    let mut depth = 0usize;
    while *i < events.len() {
        match &events[*i] {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    *i += 1;
                    return;
                }
            }
            _ => {}
        }
        *i += 1;
    }
}

impl MarkdownBackend {
    // -----------------------------------------------------------------------
    // Block structure
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn parse_blocks(
        &self,
        events: &[Event],
        i: &mut usize,
        out: &mut Vec<Node>,
        list_level: u8,
        stop: Stop,
        depth: u16,
        images: &dyn ImageResolver,
    ) {
        while *i < events.len() {
            match &events[*i] {
                Event::Start(Tag::BlockQuote(_) | Tag::List(_)) if depth >= MAX_NESTING => {
                    skip_subtree(events, i);
                }
                Event::End(TagEnd::BlockQuote(_)) if stop == Stop::BlockQuote => {
                    *i += 1;
                    return;
                }
                Event::End(TagEnd::Item) if stop == Stop::Item => return,
                // Any other End belongs to a container handled elsewhere — skip
                // it rather than abandoning the rest of the document.
                Event::End(_) => {
                    *i += 1;
                }
                Event::Start(Tag::HtmlBlock) => {
                    *i += 1;
                    let mut html = String::new();
                    while *i < events.len() && !matches!(events[*i], Event::End(TagEnd::HtmlBlock))
                    {
                        if let Event::Html(t) = &events[*i] {
                            html.push_str(t);
                        }
                        *i += 1;
                    }
                    consume_end(events, i);
                    // docling parses embedded raw-HTML blocks; reuse the HTML
                    // backend, under the same image policy (#646).
                    super::html::append_fragment(&html, out, images);
                }
                Event::Start(Tag::BlockQuote(_)) => {
                    *i += 1;
                    self.parse_blocks(
                        events,
                        i,
                        out,
                        list_level,
                        Stop::BlockQuote,
                        depth + 1,
                        images,
                    );
                }
                Event::Start(Tag::Paragraph) => {
                    // A paragraph that is one display formula (`$$…$$` on
                    // its own, one line or several) is a formula item — what
                    // a Jupyter notebook's or a README's equations are;
                    // Markdown prints it `$$latex$$` again, JSON a `formula`
                    // item, HTML MathML. Math inside prose stays text.
                    if let Some(Event::DisplayMath(latex)) = events.get(*i + 1) {
                        if matches!(events.get(*i + 2), Some(Event::End(TagEnd::Paragraph))) {
                            let latex = latex.trim().to_string();
                            if !latex.is_empty() {
                                out.push(Node::Formula {
                                    orig: latex.clone(),
                                    latex,
                                    location: None,
                                });
                            }
                            *i += 3;
                            continue;
                        }
                    }
                    *i += 1;
                    // A paragraph that is one image is a picture — the flat
                    // chain's counterpart of the tree's `TreeKind::Picture`
                    // (#760, docling#4777): its title the caption, its bytes
                    // when the policy resolves the destination (#646), its
                    // alt text a paragraph after it.
                    if let Some(nodes) = self.lone_image_picture(events, *i, images) {
                        skip_subtree(events, i); // the image
                        consume_end(events, i); // the paragraph
                        out.extend(nodes);
                        continue;
                    }
                    // An image among other inline content (#1346) is a
                    // picture too: its alt text stays in the sentence where
                    // the image stood and the picture follows the paragraph —
                    // the HTML flat walk's rule for a `<p>`'s `<img>` (#1177).
                    // The item tree nests it in the paragraph's inline group,
                    // as docling 2.157's Markdown backend does; the flat
                    // nodes have no inline picture, and cutting the sentence
                    // around it would break the formatting markers it sits in.
                    let (runs, pictures) = collect_images(|| self.collect_inline(events, i, false));
                    consume_end(events, i);
                    let text = self.block_text(&runs);
                    if !text.is_empty() {
                        out.push(Node::Paragraph { text });
                    }
                    out.extend(pictures.iter().map(|p| inline_picture(p, images)));
                }
                Event::Start(Tag::Heading { level, .. }) => {
                    let lvl = heading_level(*level);
                    *i += 1;
                    let runs = self.collect_inline(events, i, false);
                    consume_end(events, i);
                    let text = self.block_text(&runs);
                    if !text.is_empty() {
                        out.push(Node::Heading { level: lvl, text });
                    }
                }
                Event::Start(Tag::List(start)) => {
                    let ordered = start.is_some();
                    let start_num = start.unwrap_or(1);
                    *i += 1;
                    self.parse_list(
                        events,
                        i,
                        out,
                        list_level,
                        ordered,
                        start_num,
                        depth + 1,
                        images,
                    );
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let lang = info.split_whitespace().next().unwrap_or("");
                            (!lang.is_empty()).then(|| lang.to_string())
                        }
                        CodeBlockKind::Indented => None,
                    };
                    *i += 1;
                    let mut code = String::new();
                    while *i < events.len() && !matches!(events[*i], Event::End(TagEnd::CodeBlock))
                    {
                        if let Event::Text(t) = &events[*i] {
                            code.push_str(t);
                        }
                        *i += 1;
                    }
                    consume_end(events, i);
                    let trimmed = code.trim_end();
                    // Code is literal: an entity in it stays as written.
                    let text = trimmed.to_string();
                    if !text.is_empty() {
                        out.push(Node::Code {
                            language,
                            text,
                            orig: None,
                            pretty: None,
                        });
                    }
                }
                Event::Start(Tag::Table(_)) => {
                    *i += 1;
                    self.parse_table(events, i, out, images);
                }
                _ => {
                    *i += 1;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_list(
        &self,
        events: &[Event],
        i: &mut usize,
        out: &mut Vec<Node>,
        level: u8,
        ordered: bool,
        start: u64,
        depth: u16,
        images: &dyn ImageResolver,
    ) {
        let mut number = start;
        let mut first = true;
        while *i < events.len() {
            match &events[*i] {
                Event::Start(Tag::Item) => {
                    *i += 1;
                    self.parse_item(events, i, out, level, ordered, number, first, depth, images);
                    number += 1;
                    first = false;
                }
                Event::End(TagEnd::List(_)) => {
                    *i += 1;
                    return;
                }
                _ => {
                    *i += 1;
                }
            }
        }
    }

    /// The nodes for a paragraph whose only content is an image at
    /// `events[start]`, as docling's `_iterate_elements` builds them (and
    /// keeps through its HTML round trip since docling#4777, #760): a picture
    /// captioned by the image's title — a caption item created ahead of it —
    /// carrying the bytes when `images` resolves the destination, then the
    /// alt text as a paragraph. `None` when the paragraph holds more than the
    /// image (it is parsed as text).
    fn lone_image_picture(
        &self,
        events: &[Event],
        start: usize,
        images: &dyn ImageResolver,
    ) -> Option<Vec<Node>> {
        let Some(Event::Start(Tag::Image {
            dest_url, title, ..
        })) = events.get(start)
        else {
            return None;
        };
        let mut end = start;
        skip_subtree(events, &mut end);
        if !matches!(events.get(end), Some(Event::End(TagEnd::Paragraph))) {
            return None;
        }
        let mut j = start + 1;
        let alt = self.block_text(&self.collect_inline(events, &mut j, false));
        let mut nodes = vec![Node::Picture {
            caption: Some(escape_text(title)).filter(|t| !t.is_empty()),
            caption_href: None,
            image: images.resolve(dest_url),
            classification: None,
            description: None,
            caption_parent: docling_core::CaptionParent::Container,
            caption_location: None,
        }];
        if !alt.is_empty() {
            nodes.push(Node::Paragraph { text: alt });
        }
        Some(nodes)
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_item(
        &self,
        events: &[Event],
        i: &mut usize,
        out: &mut Vec<Node>,
        level: u8,
        ordered: bool,
        number: u64,
        first_in_list: bool,
        depth: u16,
        images: &dyn ImageResolver,
    ) {
        let mut emitted = false;
        while *i < events.len() {
            match &events[*i] {
                Event::End(TagEnd::Item) => {
                    *i += 1;
                    break;
                }
                Event::Start(Tag::List(_) | Tag::BlockQuote(_)) if depth >= MAX_NESTING => {
                    skip_subtree(events, i);
                }
                Event::Start(Tag::List(start)) => {
                    let nested_ordered = start.is_some();
                    let nested_start = start.unwrap_or(1);
                    *i += 1;
                    self.parse_list(
                        events,
                        i,
                        out,
                        level + 1,
                        nested_ordered,
                        nested_start,
                        depth + 1,
                        images,
                    );
                }
                // The item's blocks after its text — another paragraph, a
                // code block, a quote, a table, raw HTML, a heading — follow
                // it as the blocks they are, as docling prints them below the
                // item line (they used to be dropped, all of them).
                Event::Start(Tag::Paragraph) if emitted => {
                    self.parse_blocks(events, i, out, level + 1, Stop::Item, depth + 1, images);
                }
                Event::Start(
                    Tag::CodeBlock(_)
                    | Tag::BlockQuote(_)
                    | Tag::Table(_)
                    | Tag::HtmlBlock
                    | Tag::Heading { .. },
                ) => {
                    self.parse_blocks(events, i, out, level + 1, Stop::Item, depth + 1, images);
                }
                Event::Start(Tag::Paragraph) => {
                    *i += 1;
                    let runs = self.collect_inline(events, i, false);
                    consume_end(events, i);
                    emit_item(
                        out,
                        &mut emitted,
                        ordered,
                        number,
                        first_in_list,
                        self.block_text(&runs),
                        level,
                    );
                }
                ev if is_inline_start(ev) => {
                    let runs = self.collect_inline(events, i, false);
                    emit_item(
                        out,
                        &mut emitted,
                        ordered,
                        number,
                        first_in_list,
                        self.block_text(&runs),
                        level,
                    );
                }
                _ => {
                    *i += 1;
                }
            }
        }
    }

    fn parse_table(
        &self,
        events: &[Event],
        i: &mut usize,
        out: &mut Vec<Node>,
        images: &dyn ImageResolver,
    ) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut blocks: Vec<Vec<Vec<Node>>> = Vec::new();
        while *i < events.len() {
            match &events[*i] {
                Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => {
                    *i += 1;
                    let (cells, cell_blocks) = self.parse_table_row(events, i, images);
                    rows.push(cells);
                    blocks.push(cell_blocks);
                }
                Event::End(TagEnd::Table) => {
                    *i += 1;
                    break;
                }
                _ => {
                    *i += 1;
                }
            }
        }
        if !rows.is_empty() {
            // A cell with an image is rich (#1346): its picture is a block of
            // the cell, as docling's `RichTableCell` holds it, so the exports
            // that render a cell's blocks (Typst, LaTeX, DocLang) carry the
            // image; the Markdown keeps the cell's `<!-- image -->` text. A
            // cell with an inline formula is rich too (#1377).
            let cell_blocks = blocks
                .iter()
                .flatten()
                .any(|b| !b.is_empty())
                .then_some(blocks);
            out.push(Node::Table(Table {
                exact_cell_boxes: None,
                cell_anchors: Vec::new(),
                footnotes: Vec::new(),
                footnotes_as_runs: false,
                rows,
                location: None,
                structure: None,
                cell_blocks,
                cells: None,
                caption: None,
                caption_parent: Default::default(),
                caption_location: None,
                document_index: false,
            }));
        }
    }

    /// One row's cell texts, and each cell's blocks: a
    /// [`docling_core::rich_cell_group`] of its text and pictures when it
    /// holds an image, else none.
    fn parse_table_row(
        &self,
        events: &[Event],
        i: &mut usize,
        images: &dyn ImageResolver,
    ) -> (Vec<String>, Vec<Vec<Node>>) {
        let mut cells = Vec::new();
        let mut blocks = Vec::new();
        while *i < events.len() {
            match &events[*i] {
                Event::Start(Tag::TableCell) => {
                    *i += 1;
                    // An inline formula in the cell (#1377): the exports
                    // that read a plain cell's text literally (LaTeX, Typst
                    // — a `$` in a docx cell is a price) render its blocks.
                    let formula = events[*i..]
                        .iter()
                        .take_while(|e| !matches!(e, Event::End(TagEnd::TableCell)))
                        .any(|e| matches!(e, Event::Text(t) if t.contains(MATH_OPEN)));
                    let (runs, pictures) = collect_images(|| self.collect_inline(events, i, true));
                    consume_end(events, i);
                    let text = self.join_runs(&runs, true);
                    blocks.push(if pictures.is_empty() && !formula {
                        Vec::new()
                    } else if pictures.is_empty() {
                        vec![docling_core::rich_cell_group(vec![Node::Paragraph {
                            text: text.clone(),
                        }])]
                    } else {
                        // The cell's text without its image placeholders,
                        // then its pictures.
                        let mut stripped = text.clone();
                        for p in &pictures {
                            stripped = stripped.replacen(&cell_image_text(&p.title), "\0", 1);
                        }
                        let rest = stripped
                            .split('\0')
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let mut children = Vec::new();
                        if !rest.is_empty() {
                            children.push(Node::Paragraph { text: rest });
                        }
                        children.extend(pictures.iter().map(|p| inline_picture(p, images)));
                        vec![docling_core::rich_cell_group(children)]
                    });
                    cells.push(text);
                }
                Event::End(TagEnd::TableHead) | Event::End(TagEnd::TableRow) => {
                    *i += 1;
                    break;
                }
                _ => {
                    *i += 1;
                }
            }
        }
        (cells, blocks)
    }

    // -----------------------------------------------------------------------
    // Inline runs
    // -----------------------------------------------------------------------

    /// Collect inline runs until a non-inline boundary (left unconsumed). Each
    /// (already contiguity-merged) text event is its own run; the join then
    /// separates runs with spaces (legacy) so an escape-split `2\.` becomes
    /// `2 .` while a contiguous `[11]` stays `[11]`.
    fn collect_inline(&self, events: &[Event], i: &mut usize, table: bool) -> Vec<String> {
        let mut runs: Vec<String> = Vec::new();
        // docling#4019 (2.126): a line break inside a paragraph, heading or
        // list item is kept. A hard break joins the runs around it with `\n`
        // (GFM `  \n` once serialized), a soft one with a space; two runs of
        // the same formatting merge into one item across the break
        // (`**Bold A**` ⏎ `**Bold B**` → `**Bold A Bold B**`), differently
        // formatted ones stay separate items, the second carrying the `\n`.
        let mut pending: Option<Break> = None;
        while *i < events.len() {
            match &events[*i] {
                Event::Text(t) => {
                    let before = runs.len();
                    self.push_text(t, table, &mut runs);
                    if runs.len() > before {
                        self.apply_break(&mut runs, pending.take(), table);
                    }
                    *i += 1;
                }
                Event::SoftBreak | Event::HardBreak => {
                    let hard = matches!(events[*i], Event::HardBreak);
                    if table {
                        // A cell is one line: docling reads the raw row, where
                        // the break is whitespace (the legacy join's space).
                    } else if self.strict {
                        // Strict concatenates, so the separator is explicit.
                        runs.push(if hard { "\n" } else { " " }.to_string());
                    } else {
                        pending = Some(add_break(pending, hard));
                    }
                    *i += 1;
                }
                // An inline `<br>` is a hard break (docling#5275): counted,
                // so `First<br><br>second` keeps a blank line between.
                Event::InlineHtml(t) if is_html_break(t) => {
                    if table {
                        // A cell is one line (see the breaks above).
                    } else if self.strict {
                        runs.push("\n".to_string());
                    } else {
                        pending = Some(add_break(pending, true));
                    }
                    *i += 1;
                }
                // Other raw inline HTML tags are dropped.
                Event::InlineHtml(_) | Event::Html(_) => {
                    *i += 1;
                }
                Event::Code(t) => {
                    // Code is literal: an entity in it stays as written.
                    // Its edge spaces (#1526) go outside the backticks, as
                    // the item tree's lowering writes them.
                    let code = if t.trim().is_empty() { "" } else { t.as_ref() };
                    runs.push(docling_core::inline::hoist(code, docling_core::code_span));
                    *i += 1;
                }
                Event::Start(Tag::Emphasis) => {
                    runs.push(self.wrap_inline(events, i, table, "*"));
                    self.apply_break(&mut runs, pending.take(), table);
                }
                Event::Start(Tag::Strong) => {
                    runs.push(self.wrap_inline(events, i, table, "**"));
                    self.apply_break(&mut runs, pending.take(), table);
                }
                Event::Start(Tag::Strikethrough) => {
                    runs.push(self.wrap_inline(events, i, table, "~~"));
                    self.apply_break(&mut runs, pending.take(), table);
                }
                Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }) => {
                    let url = link_dest(*link_type, dest_url);
                    *i += 1;
                    let inner = self.join_runs(&self.collect_inline(events, i, table), table);
                    consume_end(events, i);
                    // A malformed or empty target is no link, its text kept
                    // (docling#5462: `[API](https://h:{port}/v1)`, `[B]()`).
                    if super::odf::malformed_link(&url) {
                        runs.push(inner);
                    } else {
                        // A table cell keeps its links too (docling 2.140
                        // prints `[label](url)` in a cell); edge whitespace
                        // is hoisted.
                        runs.push(docling_core::inline::hoist(&inner, |core| {
                            docling_core::hyperlink::markdown_link(core, &url)
                        }));
                    }
                }
                Event::Start(Tag::Image {
                    dest_url, title, ..
                }) => {
                    let url = dest_url.to_string();
                    *i += 1;
                    let alt = self.join_runs(&self.collect_inline(events, i, table), table);
                    consume_end(events, i);
                    // Under a paragraph's or cell's collector the image is a
                    // picture the caller emits (#1346); a paragraph keeps the
                    // alt text in its place.
                    let collected = record_image(&url, title);
                    if collected && !table {
                        if !alt.is_empty() {
                            runs.push(alt);
                        }
                        continue;
                    }
                    runs.push(if table {
                        cell_image_text(title)
                    } else {
                        format!("![{alt}]({url})")
                    });
                }
                _ => break,
            }
        }
        runs
    }

    /// Resolve a pending line break once the run after it has been pushed
    /// (legacy, non-table): the last two runs merge when they share their
    /// formatting — both plain, or both wrapped in the same marker — with
    /// `\n` (hard) or a space (soft) between their texts; otherwise a hard
    /// break prefixes the new run with `\n` and a soft one is the join's space.
    fn apply_break(&self, runs: &mut Vec<String>, pending: Option<Break>, table: bool) {
        let Some(brk) = pending else {
            return;
        };
        if table || self.strict || runs.len() < 2 {
            return;
        }
        let new = runs.pop().expect("two runs");
        let prev = runs.pop().expect("two runs");
        let sep = match brk {
            Break::Hard(n) => "\n".repeat(n),
            Break::Soft => " ".to_string(),
        };
        let marker_of = |r: &str| -> Option<&'static str> {
            ["**", "~~", "*"]
                .into_iter()
                .find(|m| r.len() > 2 * m.len() && r.starts_with(m) && r.ends_with(m))
        };
        let plain = |r: &str| !r.starts_with(['*', '~', '`', '[', '!']);
        match (marker_of(&prev), marker_of(&new)) {
            (None, None) if plain(&prev) && plain(&new) => {
                runs.push(format!("{prev}{sep}{new}"));
            }
            (Some(m), Some(n)) if m == n => {
                let inner_prev = &prev[m.len()..prev.len() - m.len()];
                let inner_new = &new[m.len()..new.len() - m.len()];
                runs.push(format!("{m}{inner_prev}{sep}{inner_new}{m}"));
            }
            _ => {
                // The break still separates runs that cannot merge: a
                // newline, or a space for a soft break (docling#3891).
                runs.push(prev);
                runs.push(match brk {
                    Break::Hard(n) => format!("{}{new}", "\n".repeat(n)),
                    Break::Soft => format!(" {new}"),
                });
            }
        }
    }

    fn wrap_inline(&self, events: &[Event], i: &mut usize, table: bool, marker: &str) -> String {
        *i += 1;
        let inner = self.join_runs(&self.collect_inline(events, i, table), table);
        consume_end(events, i);
        // A table cell keeps its formatting too (docling#4488, 2.135). The
        // runs' edge whitespace goes outside the markers (docling-core's
        // `hoist_decoration_whitespace`, #997): `**bold** tail`.
        docling_core::inline::hoist(&inner, |core| format!("{marker}{core}{marker}"))
    }

    /// Push one text event as a run. Legacy (non-table) trims and escapes
    /// `_`/`&<>`; strict keeps it verbatim; table cells are trimmed plain text
    /// (the serializer escapes pipes).
    fn push_text(&self, text: &str, table: bool, runs: &mut Vec<String>) {
        if table {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                runs.push(strip_math_marks(trimmed));
            }
        } else if self.strict {
            if !text.is_empty() {
                runs.push(strip_math_marks(text));
            }
        } else if !text.is_empty() {
            // The raw fragment, its edge whitespace kept: that is the run
            // boundary docling's runs carry since docling#3891 (`Foo
            // *emph* bar` → `"Foo "`, `"emph"`, `" bar"`), and a
            // whitespace-only fragment between runs is significant. Block
            // edges are trimmed by [`Self::block_text`]. An inline formula
            // keeps its LaTeX as written (#1377).
            let (lead, core, trail) = docling_core::inline::split_edges(text);
            runs.push(format!(
                "{lead}{}{trail}",
                escape_outside_math(core, |t| escape_html(&escape_underscores(t)))
            ));
        }
    }

    /// A block's runs joined, its outer edges trimmed (the runs keep the
    /// interior boundaries).
    fn block_text(&self, runs: &[String]) -> String {
        let text = self.join_runs(runs, false);
        if self.strict {
            text
        } else {
            text.trim().to_string()
        }
    }

    /// Join runs. Table cells drop empty runs and separate with single
    /// spaces; elsewhere the runs are concatenated verbatim, preserving the
    /// source spacing carried in the text runs.
    fn join_runs(&self, runs: &[String], table: bool) -> String {
        // Outside a table both modes concatenate: legacy runs carry their
        // boundary whitespace too since docling#3891 (#997).
        if !table {
            runs.concat()
        } else {
            runs.iter()
                .filter(|r| !r.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// Emit a list item once, only if it has text. docling drops empty items.
#[allow(clippy::too_many_arguments)]
fn emit_item(
    out: &mut Vec<Node>,
    emitted: &mut bool,
    ordered: bool,
    number: u64,
    first_in_list: bool,
    text: String,
    level: u8,
) {
    if !*emitted && !text.is_empty() {
        out.push(Node::ListItem {
            ordered,
            number,
            first_in_list,
            text,
            level,
            marker: None,
            location: None,
            split: None,
            anchors: Vec::new(),
            dclx: None,
            href: None,
            layer: None,
        });
        *emitted = true;
    }
}

fn consume_end(events: &[Event], i: &mut usize) {
    if matches!(events.get(*i), Some(Event::End(_))) {
        *i += 1;
    }
}

/// A line break waiting for the run that follows it (see `collect_inline`):
/// soft, or that many hard ones (docling#5275 counts consecutive `<br>`s).
#[derive(Clone, Copy)]
enum Break {
    Soft,
    Hard(usize),
}

/// One more break after `pending`: hard breaks add up, a hard one wins
/// over a soft one (docling's `_pending_hard_line_breaks` /
/// `_pending_soft_line_break` pair).
fn add_break(pending: Option<Break>, hard: bool) -> Break {
    match (pending, hard) {
        (Some(Break::Hard(n)), true) => Break::Hard(n + 1),
        (Some(Break::Hard(n)), false) => Break::Hard(n),
        (_, true) => Break::Hard(1),
        (_, false) => Break::Soft,
    }
}

/// docling's `_is_inline_html_break` (docling#5275): an inline HTML
/// opening `br` tag — `<br>`, `<br/>`, `<BR>`, `<br class="x">` — is a
/// hard line break; `<bra>` or a closing `</br>` is not.
pub(super) fn is_html_break(html: &str) -> bool {
    let b = html.as_bytes();
    b.len() >= 4
        && b[0] == b'<'
        && b[1..3].eq_ignore_ascii_case(b"br")
        && (b[3].is_ascii_whitespace() || b[3] == b'/' || b[3] == b'>')
}

/// A link's target: an e-mail autolink (`<me@x.y>`, a bare address) is a
/// `mailto:` link, as marko's `AutoLink` makes it.
pub(super) fn link_dest(link_type: pulldown_cmark::LinkType, dest: &str) -> String {
    match link_type {
        pulldown_cmark::LinkType::Email => format!("mailto:{dest}"),
        _ => dest.to_string(),
    }
}

fn is_inline_start(event: &Event) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::Code(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineHtml(_)
            | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
            | Event::Start(Tag::Link { .. } | Tag::Image { .. })
    )
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

// ---------------------------------------------------------------------------
// Escaping helpers (mirror docling-core's serializer)
// ---------------------------------------------------------------------------

/// `html.escape(text, quote=False)`: only `& < >`.
pub(crate) fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// docling-core's plain-text escape: underscores then `& < >` (the same pair
/// `serialize_run` applies). Used by backends that emit text nodes directly.
///
/// In a conversion whose node text is read back into runs
/// ([`docling_core::fallback::with_literals`]) the text's own `*`, backtick,
/// brackets and `~~` are stored as literal marks, so that no export takes them
/// for the markers they look like; the Markdown prints them as before.
pub(crate) fn escape_text(text: &str) -> String {
    docling_core::fallback::literal(escape_baked(text))
}

/// [`escape_text`] for text that already holds a backend's markers (`**`,
/// a link): the escape alone. Its own characters were given their literal
/// marks, where they are wanted, before the markers went around them
/// ([`literal`]).
pub(crate) fn escape_baked(text: &str) -> String {
    escape_html(&escape_underscores(text))
}

/// A run's raw text with its own `*`, backtick, `[` and `~~` as literal
/// marks, in a conversion that writes them
/// ([`docling_core::fallback::with_literals`]) — for a backend that puts
/// its markers around the run before it escapes the paragraph.
pub(crate) fn literal(text: &str) -> String {
    docling_core::fallback::literal(text.to_string())
}

/// Escape `_` as `\_` unless already escaped.
pub(crate) fn escape_underscores(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev = '\0';
    for ch in text.chars() {
        if ch == '_' && prev != '\\' {
            out.push('\\');
        }
        out.push(ch);
        prev = ch;
    }
    out
}

/// Decode the HTML entities docling's `html.unescape` resolves for the cases we
/// see (named common + numeric).
pub(super) fn unescape_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'&' {
            if let Some(semi) = text[idx..].find(';') {
                let entity = &text[idx + 1..idx + semi];
                if let Some(ch) = decode_entity(entity) {
                    out.push(ch);
                    idx += semi + 1;
                    continue;
                }
            }
        }
        let ch = text[idx..].chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "vert" => Some('|'),
        _ => {
            let code = if let Some(hex) = entity.strip_prefix("#x").or(entity.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                entity.strip_prefix('#')?.parse().ok()?
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    /// docling#4318: the space around inline emphasis inside a table cell
    /// belongs to the cell (`**C** Cadre` is `C Cadre`, not `CCadre`).
    #[test]
    fn table_cells_keep_the_space_around_inline_emphasis() {
        let doc = convert(
            "| H | I |\n|---|---|\n| **C** Cadre | x |\n| foo **bar** | y |\n| **A** **B** | z |\n| *italic* and **bold** | w |\n",
        );
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let cells: Vec<String> = json["tables"][0]["data"]["table_cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            cells,
            [
                "H",
                "I",
                "C Cadre",
                "x",
                "foo bar",
                "y",
                "A B",
                "z",
                "italic and bold",
                "w"
            ]
        );
    }

    fn convert(md: &str) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t", InputFormat::Md, md.as_bytes().to_vec());
        MarkdownBackend {
            strict: false,
            images: Default::default(),
        }
        .convert(&src)
        .unwrap()
    }

    /// `(flat walk, one walk)` of a Markdown text, default mode.
    fn both(md: &str) -> (DoclingDocument, DoclingDocument) {
        let src = SourceDocument::from_bytes("t", InputFormat::Md, md.as_bytes().to_vec());
        let backend = MarkdownBackend {
            strict: false,
            images: Default::default(),
        };
        let mut pair = (
            backend.convert_with(&src, false).unwrap(),
            backend.convert_with(&src, true).unwrap(),
        );
        pair.0.derive_table_cells();
        pair.1.derive_table_cells();
        pair
    }

    /// The node-reading exports of a document.
    fn flat_exports(doc: &DoclingDocument) -> Vec<(&'static str, String)> {
        let chunks: String = docling_core::chunker::HierarchicalChunker
            .chunk(doc)
            .iter()
            .map(|c| format!("{:?}\n{}\n{:?}\n", c.headings, c.text, c.doc_items))
            .collect();
        vec![
            ("md", doc.export_to_markdown()),
            ("text", doc.export_to_text()),
            ("tex", doc.export_to_latex()),
            ("typst", doc.export_to_typst()),
            ("chunks", chunks),
        ]
    }

    const PROBES: &[&str] = &[
        "A[^1] and **b[^n]**.\n\n[^1]: One.\n[^n]: A *longer* [note](u.md) and `code`.\n\n    More:\n\n    - x\n\nEnd.",
        "Call`get `method and` set`now and `  y  `.",
        "# Title\n\nA paragraph with *emphasis*, **strong**, ***both*** and ~~strike~~.\n",
        "Setext\n======\n\nSub\n---\n\ntext\n",
        "## H2\n\n### H3\n\n#### H4\n\n##### H5\n\n###### H6\n\ntext\n",
        "- a\n- b\n  - b1\n  - b2\n    1. deep\n    2. deeper\n- c\n",
        "1. one\n2. two\n3. three\n\ntext\n\n5. five\n6. six\n",
        "* star\n* list\n\n+ plus\n+ list\n",
        "- [x] done\n- [ ] todo\n- plain\n",
        "1. one\n\n   extra para\n\n2. two\n\n   ```\n   code\n   ```\n\n3. three\n\n   > quoted\n",
        "> a quote\n> over lines\n\n> > nested\n",
        "Text with `code` inline and a [link](https://example.com/a?b=c) and <https://auto.example/x>.\n",
        "Bare URL https://example.com/page and www.example.org here.\n",
        "[linked **bold**](https://e.org/x) and **[bold link](https://e.org/y)**.\n",
        "`lone code`\n",
        "`&amp; &lt;`\n",
        "Some *`formatted_code`* and **`bold code`**.\n",
        "```\nplain fence\n```\n",
        "```python\nprint('x')\n```\n",
        "```Rust\nlet x = 1;\n```\n",
        "    indented code\n    more\n",
        "~~~\ntilde & <fence>\n~~~\n",
        "| a | b |\n|---|---|\n| 1 | 2 |\n",
        "| **A** | B |\n|---|---|\n| x `y` | ~~z~~ |\n",
        "| a | b |\n|:--|--:|\n| [l](https://e.org/z) | *i* |\n\nafter\n",
        "a | b\n--|--\n1 | 2\n",
        "| Espèce | Formule |\n|---|---|\n| Eau | $\\mathrm{H_2O}$ |\n",
        "Text\n\n| h |\n|---|\n| c |\n\n- item\n\n| h2 |\n|---|\n| c2 |\n",
        "Line one  \nline two\\\nline three\nsoft break\n",
        "Escapes: \\* not em \\*, snake\\_case, a_b_c, 2 < 3 & 4 > 1, \"q\" 'a'.\n",
        "Entities: &amp; &lt; &gt; &quot; &#39; &copy; &nbsp;x.\n",
        "Eau : $H_2O$, $\\ce{CH4 -> CO2}$ et a_b.\n\nPrice: $9 million ($158 million today).\n",
        "$$\nH(y) = -\\sum_i y_i \\log y_i\n$$\n\nand $$a + b$$ alone\n",
        "## Synthèse de $\\mathrm{NH_3}$\n\ntext\n",
        "![alt text](img/missing.png)\n",
        "Before ![inline](img/missing.png \"A title\") after.\n",
        "![](img/missing.png)\n\n![only alt](x.png)\n",
        "[![badge](b.png)](https://e.org/b)\n",
        "Para one.\n\n---\n\nPara two.\n\n***\n\nPara three.\n",
        "Foo *emphasis* **strong** ***both***.\n",
        "A *b **c** d* e and **f *g* h**.\n",
        "Footnote ref[^1] here.\n\n[^1]: The note.\n",
        "Term\n: definition\n",
        "Ref [text][id] and [id].\n\n[id]: https://e.org/ref \"T\"\n",
        "# Heading with `code` and *em*\n\n## [Linked heading](https://e.org/h)\n",
        "- item with `code`\n- item with [link](https://e.org/i)\n- **bold item**\n",
        "1. First\n   - nested bullet\n   - another\n2. Second\n",
        "3. third\n4. fourth\n",
        "- a\n\n- b\n\n- c\n",
        "Text immediately\n- followed by list\n- items\n",
        "<!-- a comment -->\n\ntext\n",
        "Tabs\tand   spaces   collapse?\n",
        "Unicode: naïve café — “quotes” … 日本語 🦀\n",
        "Trailing spaces   \n\n\n\nMany blank lines\n",
        "\\# not a heading\n\n1\\. not a list\n",
        "*italic* at start and at end *italic*\n\n**bold**\n\n*x*\n",
        "text<br>with break\n",
        "H~2~O and x^2^ and ==mark==\n",
        "Costs $5 and $6, with $x^2$ inline and [$$E=mc^2$$](https://e.org) linked.\n",
        "[утка](https://ru.wikipedia.org/wiki/Утка) and [idn](https://пример.рф/путь?q=да#якорь)\n",
        "[rel](./docs/x.md) [anchor](#section-2) [mail](mailto:a@b.org) [up](../y.md \"title\")\n",
        "[caps](HTTPS://Example.COM/Path?Q=1) [port](http://e.org:80/x) [space](<https://e.org/a b>)\n",
        "<https://Example.com> and <mailto:x@y.org> and [empty]()\n",
        "Text with `a &amp; b` inline and `x < y`.\n",
        "| a | ![pic](p.png) |\n|---|---|\n| text ![in](q.png \"T\") more | plain |\n",
        "**bold** *italic* ~~strike~~ plain **bold again**\n",
        "**a** **b** and *c* *d*\n",
        "***both* bold** and ***both** italic*\n",
        "**bold with trailing space **word\n",
        "*a*b*c* and _under_ __strong__\n",
        "[**a**](https://e.org/1)[b](https://e.org/1) [c](https://e.org/2)\n",
        "- *em item* with **strong *nested* text**\n- [link *em*](https://e.org/l) tail\n",
        "## A *b **c** d* heading\n",
        "*`code`* alone\n\n**`x`**\n",
        "~~**bold strike**~~ and **~~strike bold~~**\n",
        "A [link with `code`](https://e.org/c) and `code` after.\n",
    ];

    /// The probes whose lowering is not the flat walk's, with the Markdown
    /// the lowering prints. Each is something docling's item model does not
    /// record, so the tree cannot say it: which of two markers that open on
    /// the same run the author put outside, whether two neighbouring links
    /// to one address were one link, where a linked image's alt text stood.
    /// All four read the same once rendered.
    const KNOWN: &[(&str, &str)] = &[
        (
            "[linked **bold**](https://e.org/x) and **[bold link](https://e.org/y)**.\n",
            "[linked **bold**](https://e.org/x) and [**bold link**](https://e.org/y).\n",
        ),
        (
            "~~**bold strike**~~ and **~~strike bold~~**\n",
            "~~**bold strike**~~ and ~~**strike bold**~~\n",
        ),
        (
            "[**a**](https://e.org/1)[b](https://e.org/1) [c](https://e.org/2)\n",
            "[**a**b](https://e.org/1) [c](https://e.org/2)\n",
        ),
        (
            "[![badge](b.png)](https://e.org/b)\n",
            "<!-- image -->\n\n[badge](https://e.org/b)\n",
        ),
    ];

    /// #1426: a Markdown document's nodes are lowered from its item tree —
    /// one walk — and print what the flat walk, which built them until now
    /// and still does under `strict`, prints: across Markdown, plain text,
    /// LaTeX, Typst and the chunks, on every probe but the [`KNOWN`] four.
    #[test]
    fn the_tree_lowers_to_what_the_flat_walk_builds() {
        let mut failures = Vec::new();
        let mut one_walk = 0;
        for md in PROBES {
            let (flat, tree) = both(md);
            let flavor = tree.tree.as_ref().map(|t| t.flavor);
            assert!(flavor == Some(TreeFlavor::Markdown), "{md:?}");
            one_walk += 1;
            let (a, b) = (flat_exports(&flat), flat_exports(&tree));
            if let Some((_, expected)) = KNOWN.iter().find(|(probe, _)| probe == md) {
                assert_eq!(b[0].1, *expected, "{md:?}");
                assert_ne!(a[0].1, b[0].1, "{md:?} is no longer a known difference");
                continue;
            }
            for ((kind, x), (_, y)) in a.iter().zip(&b) {
                if x != y {
                    failures.push(format!(
                        "{md:?} [{kind}]\n--- flat walk:\n{x}\n--- one walk:\n{y}"
                    ));
                    break;
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
        assert!(one_walk > 60, "only {one_walk} probes took the one walk");
    }

    /// No silent way back to the flat walk: every Markdown file in the
    /// repository whose tree is Markdown's own — the fixtures, the expected
    /// outputs, the docs — is lowered from that tree. `tree_lower` answers
    /// `None` for a tree it does not read, and the backend then walks the
    /// events as before; a construct `md_tree.rs` learns to build must be
    /// one `tree_lower.rs` reads, or this fails.
    #[test]
    fn every_markdown_tree_in_the_repository_lowers_from_the_tree() {
        fn md_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    if !name.starts_with('.') && name != "target" && name != "node_modules" {
                        md_files(&path, out);
                    }
                } else if name.ends_with(".md") {
                    out.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["tests/data", "crates/docling/tests/data", "docs"] {
            md_files(&root.join(dir), &mut files);
        }
        let texts = files
            .iter()
            .filter_map(|f| Some((f.display().to_string(), std::fs::read_to_string(f).ok()?)))
            .chain(PROBES.iter().map(|p| (format!("{p:?}"), p.to_string())));
        let backend = MarkdownBackend::default();
        let mut lowered = 0;
        for (name, text) in texts {
            let src = SourceDocument::from_bytes("t", InputFormat::Md, text.into_bytes());
            let flat = backend.convert_with(&src, false).unwrap();
            let Some(tree) = flat
                .tree
                .as_ref()
                .filter(|t| t.flavor == TreeFlavor::Markdown)
            else {
                continue;
            };
            assert!(
                crate::backend::tree_lower::nodes(tree, TreeFlavor::Markdown).is_some(),
                "{name}: not lowered from its tree"
            );
            lowered += 1;
        }
        assert!(lowered > 500, "only {lowered} Markdown trees found");
    }

    /// One walk it is: the default conversion takes a document's nodes from
    /// the tree, one with raw HTML too; `strict` keeps the flat walk.
    #[test]
    fn which_documents_take_their_nodes_from_the_tree() {
        let src =
            |md: &str| SourceDocument::from_bytes("t", InputFormat::Md, md.as_bytes().to_vec());
        let backend = |strict| MarkdownBackend {
            strict,
            images: Default::default(),
        };
        // `**[x](u)**` is one of the known differences: it tells the two
        // walks apart.
        let md = "**[bold link](https://e.org/y)**\n";
        let one_walk = backend(false).convert(&src(md)).unwrap();
        assert_eq!(
            one_walk.export_to_markdown(),
            "[**bold link**](https://e.org/y)\n"
        );
        let strict = backend(true).convert(&src(md)).unwrap();
        assert_eq!(
            strict.export_to_markdown(),
            "**[bold link](https://e.org/y)**\n"
        );
        // A raw HTML block is items of the same tree (#1495), not a detour
        // of the whole document through the HTML backend.
        let with_html = backend(false)
            .convert(&src(&format!("{md}\n<div>raw</div>\n")))
            .unwrap();
        assert_eq!(
            with_html.export_to_markdown(),
            "[**bold link**](https://e.org/y)\n\nraw\n"
        );
        assert!(with_html
            .tree
            .as_ref()
            .is_some_and(|t| t.flavor == TreeFlavor::Markdown));
    }

    /// What docling's item model has no field for reaches the nodes beside
    /// it: a link's destination and a fence's language as written — while
    /// the JSON keeps docling's reading of both.
    #[test]
    fn the_nodes_keep_what_the_author_wrote_where_the_json_keeps_doclings_reading() {
        let doc = convert("[site](https://e.org) and [dir](./docs/)\n\n```R\nx <- 1\n```\n");
        let md = doc.export_to_markdown();
        assert!(
            md.contains("[site](https://e.org) and [dir](./docs/)"),
            "{md}"
        );
        let language = doc.nodes().iter().find_map(|n| match n {
            Node::Code { language, .. } => language.as_deref(),
            _ => None,
        });
        assert_eq!(language, Some("R"));
        let json = doc.export_to_json_value();
        let links: Vec<&str> = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["hyperlink"].as_str())
            .collect();
        assert_eq!(links, ["https://e.org/", "docs"]);

        // One address written two ways: docling's form for both, never one
        // author's form on the other's link.
        let md = convert("[a](https://e.org) [b](https://e.org/)\n").export_to_markdown();
        assert_eq!(md, "[a](https://e.org/) [b](https://e.org/)\n");
    }

    fn convert_strict(md: &str) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t", InputFormat::Md, md.as_bytes().to_vec());
        let mut doc = MarkdownBackend {
            strict: true,
            images: Default::default(),
        }
        .convert(&src)
        .unwrap();
        doc.strict_markdown = true;
        doc
    }

    /// #1377: an inline formula keeps its LaTeX as written — no `\_`, no
    /// `&gt;` — in the node text every flat export reads, the LaTeX and
    /// Typst exports render it as math, a table cell holding one is rich
    /// (so those exports render it there too), and the JSON / Pandoc see a
    /// `formula` item. Prices and `$$` halves stay prose.
    #[test]
    fn inline_math_keeps_its_latex_in_every_export() {
        let md = "Eau : $H_2O$, $\\ce{CH4 -> CO2}$ et a_b.\n\n\
                  Price: $9 million ($158 million today).\n\n\
                  | Espèce | Formule |\n|---|---|\n| Eau | $\\mathrm{H_2O}$ |\n\n\
                  ## Synthèse de $\\mathrm{NH_3}$\n";
        let doc = convert(md);
        let texts: Vec<String> = doc
            .nodes()
            .iter()
            .filter_map(|n| match n {
                Node::Paragraph { text } | Node::Heading { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "Eau : $H_2O$, $\\ce{CH4 -> CO2}$ et a\\_b.",
                "Price: $9 million ($158 million today).",
                "Synthèse de $\\mathrm{NH_3}$",
            ]
        );
        let latex = doc.export_to_latex();
        assert!(
            latex.contains("Eau : $H_2O$, $\\ce{CH4 -> CO2}$ et a\\_b."),
            "{latex}"
        );
        assert!(latex.contains("Price: \\$9 million (\\$158"), "{latex}");
        assert!(latex.contains("Eau & $\\mathrm{H_2O}$"), "{latex}");
        assert!(
            latex.contains("\\section{Synthèse de $\\mathrm{NH_3}$}"),
            "{latex}"
        );
        // `\ce` needs mhchem to compile; only a document using it gets it.
        assert!(latex.contains("\\usepackage[version=4]{mhchem}"), "{latex}");
        assert!(!convert("Eau : $H_2O$.")
            .export_to_latex()
            .contains("mhchem"));
        let typst = doc.export_to_typst();
        assert!(typst.contains("Eau : $H_(2) O$"), "{typst}");
        assert!(
            typst.contains("$upright(C H_(4)) ⟶ upright(C O_(2))$"),
            "{typst}"
        );
        assert!(typst.contains("[$upright(H_(2) O)$]"), "{typst}");
        assert!(
            typst.contains("== Synthèse de $upright(N H_(3))$"),
            "{typst}"
        );
        assert!(typst.contains("Price: \\$9 million"), "{typst}");
        let (items, _) = json_texts(md);
        assert!(
            items.contains(&("formula".into(), "H_2O".into())),
            "{items:?}"
        );
        assert!(
            items.contains(&("formula".into(), "\\ce{CH4 -> CO2}".into())),
            "{items:?}"
        );
        let pandoc = doc.export_to_pandoc_json();
        assert!(pandoc.contains(r#"{"t":"InlineMath"},"H_2O"]"#), "{pandoc}");
        // An object's keys are in Pandoc's order only with `preserve-order`
        // (#970); without it they are sorted.
        let str_158 = if cfg!(feature = "preserve-order") {
            r#""t":"Str","c":"($158""#
        } else {
            r#""c":"($158","t":"Str""#
        };
        assert!(pandoc.contains(str_158), "{pandoc}");
    }

    /// The JSON's text items as `(label, text)` and its group labels.
    fn json_texts(md: &str) -> (Vec<(String, String)>, Vec<String>) {
        let json = convert(md).export_to_json_value();
        let texts = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let s = |k: &str| t[k].as_str().unwrap_or_default().to_string();
                (s("label"), s("text"))
            })
            .collect();
        let groups = json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["label"].as_str().unwrap().to_string())
            .collect();
        (texts, groups)
    }

    /// #1524: an image whose file is not read keeps its address — in the
    /// JSON's `meta`, which reads back, and as the target in HTML and Pandoc.
    #[test]
    fn an_unread_image_keeps_its_address() {
        let md = "Text with ![a small logo](logo.png \"Logo\") inside.\n\n\
                  ![A diagram](img/my%20diagram.png)\n\n\
                  | a |\n|---|\n| ![x](https://e.org/x.png?a=1&b=2) |\n\n\
                  ![](data:image/png;base64,AAAA)\n\n![]()\n";
        let doc = convert(md);
        let json = doc.export_to_json_value();
        let sources = |json: &serde_json::Value| -> Vec<Option<String>> {
            (json["pictures"].as_array().unwrap().iter())
                .map(|p| p["meta"]["docling_rs__image_source"].as_str())
                .map(|s| s.map(str::to_string))
                .collect()
        };
        let want = [
            Some("logo.png"),
            Some("img/my%20diagram.png"),
            Some("https://e.org/x.png?a=1&b=2"),
            None,
            None,
        ]
        .map(|s| s.map(str::to_string));
        assert_eq!(sources(&json), want);
        assert!(json["pictures"][0]["image"].is_null());

        let html = doc.export_to_html();
        assert!(
            html.contains("</figcaption><img src=\"logo.png\">"),
            "{html}"
        );
        assert!(html.contains("<img src=\"img/my%20diagram.png\">"));
        assert!(html.contains("<img src=\"https://e.org/x.png?a=1&amp;b=2\">"));
        assert!(!html.contains("docling-meta\"><summary"));
        let pandoc = doc.export_to_pandoc_json();
        assert!(pandoc.contains(r#"["logo.png",""]"#), "{pandoc}");
        assert!(pandoc.contains(r#"["img/my%20diagram.png",""]"#));

        // The Markdown placeholder is docling's.
        let markdown = doc.export_to_markdown();
        assert!(!markdown.contains("diagram.png"), "{markdown}");

        // Read back from the JSON, and written the same.
        let src = SourceDocument::from_bytes(
            "t",
            InputFormat::JsonDocling,
            doc.export_to_json().into_bytes(),
        );
        let back = crate::DocumentConverter::new().convert(src).unwrap();
        assert_eq!(sources(&back.document.export_to_json_value()), want);
    }

    /// #1526: a code span keeps the space at its edge — CommonMark takes one
    /// only when both ends have it — or the words around it touch.
    #[test]
    fn a_code_span_keeps_its_edge_space() {
        let md = "Call`get `method and` set`now, `` `x` `` and `  y  `.\n\n\
                  | a |\n|---|\n| Call`get `it |\n";
        let doc = convert(md);
        let json = doc.export_to_json_value();
        let codes: Vec<&str> = (json["texts"].as_array().unwrap().iter())
            .filter(|t| t["label"] == "code")
            .map(|t| t["text"].as_str().unwrap())
            .collect();
        assert_eq!(codes, ["get ", " set", "`x`", " y ", "get "]);
        for out in [
            doc.export_to_markdown(),
            convert_strict(md).export_to_markdown(),
        ] {
            assert!(
                out.contains("Call`get` method and `set`now, `` `x` `` and"),
                "{out}"
            );
        }
        let text = doc.export_to_text();
        assert!(text.contains("Callget method and setnow"), "{text}");
    }

    /// #1514: a tab in the delimiter row — GFM's own whitespace — leaves the
    /// table a table; in code the tab stays.
    #[test]
    fn a_tab_in_the_delimiter_row_keeps_the_table() {
        let rows = vec![
            vec!["a".to_string(), "b".into()],
            vec!["1".into(), "2".into()],
        ];
        for md in [
            "| a | b |\n|---\t|---\t|\n| 1 | 2 |\n",
            "| a | b |\r\n|\t:---\t|\t---:|\t\r\n| 1 | 2 |\r\n",
            "a | b\n---\t|\t---\n1 | 2\n",
            "> | a | b |\n> |---\t|---\t|\n> | 1 | 2 |\n",
            "- | a | b |\n  |---\t|---\t|\n  | 1 | 2 |\n",
            "```\nx\n```\n\n| a | b |\n|---\t|---\t|\n| 1 | 2 |\n",
        ] {
            for doc in [convert(md), convert_strict(md)] {
                let table = doc.nodes().iter().find_map(|n| match n {
                    Node::Table(t) => Some(t.rows.clone()),
                    _ => None,
                });
                if !md.starts_with('-') {
                    assert_eq!(table.as_ref(), Some(&rows), "{md:?}");
                }
            }
            let json = convert(md).export_to_json_value();
            assert_eq!(json["tables"][0]["data"]["num_rows"], 2, "{md:?}");
        }
        for md in [
            "```\n| a | b |\n|---\t|---\t|\n```\n",
            "    | a | b |\n    |---\t|---\t|\n",
        ] {
            let code = convert(md).export_to_markdown();
            assert!(code.contains("|---\t|---\t|"), "{code:?}");
        }
        // Not under a header of as many cells: no table, no change.
        assert_eq!(untab_delimiter_rows("a\n\n|---\t|\n"), "a\n\n|---\t|\n");
    }

    /// #1022, docling#4991 (`test_backslash_escape_stays_in_its_text_run`):
    /// a backslash escape is part of the text run around it, not an item of
    /// its own, and an escape protects the entity around it.
    #[test]
    fn a_backslash_escape_stays_in_its_text_run() {
        let cases: &[(&str, &[(&str, &str)])] = &[
            (r"snake\_case here", &[("text", "snake_case here")]),
            (
                r"Price is \$5 and 50\% off",
                &[("text", "Price is $5 and 50% off")],
            ),
            (r"\*not emphasis\*", &[("text", "*not emphasis*")]),
            (r"1\. not a list", &[("text", "1. not a list")]),
            (r"- item with \* star", &[("list_item", "item with * star")]),
            (r"# Head \# x", &[("title", "Head # x")]),
            (r"> quote \* star", &[("text", "quote * star")]),
            (
                r"Use `x` and snake\_case",
                &[("text", "Use "), ("code", "x"), ("text", " and snake_case")],
            ),
            (
                r"**bold \* star** plain",
                &[("text", "bold * star"), ("text", " plain")],
            ),
            (r"a \&amp; b", &[("text", "a &amp; b")]),
            (r"&\#35;x", &[("text", "&#35;x")]),
            (r"&amp\; e", &[("text", "&amp; e")]),
            (r"&\#169; vs &#169;", &[("text", "&#169; vs ©")]),
            (r"R&D &amp; \_x &#169;", &[("text", "R&D & _x ©")]),
        ];
        for (md, expected) in cases {
            let (texts, groups) = json_texts(md);
            let want: Vec<(String, String)> = expected
                .iter()
                .map(|(l, t)| (l.to_string(), t.to_string()))
                .collect();
            assert_eq!(texts, want, "{md}");
            // One run of text is one item: no inline group wraps it.
            if expected.len() == 1 {
                assert!(!groups.iter().any(|g| g == "inline"), "{md}: {groups:?}");
            }
        }
    }

    /// docling#5275 (#1300): an inline `<br>` (any case, self-closing, with
    /// attributes) is a hard break in a paragraph, a heading and a list
    /// item; consecutive ones count; an escaped or code `<br>` stays
    /// literal; a trailing one leaves the paragraph as it was. Both walks.
    #[test]
    fn inline_br_is_a_hard_break() {
        let texts = |md: &str| -> Vec<String> {
            let json = convert(md).export_to_json_value();
            json["texts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["text"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(texts("First<br>Second"), ["First\nSecond"]);
        assert_eq!(texts("First<BR/>Second"), ["First\nSecond"]);
        assert_eq!(texts("First<br class=\"x\">Second"), ["First\nSecond"]);
        assert_eq!(texts("- First<br><br>second"), ["First\n\nsecond"]);
        assert_eq!(texts("## Title<br>line"), ["Title\nline"]);
        assert_eq!(texts("Intro\n<br>\n\nAfter"), ["Intro", "After"]);
        assert_eq!(texts("Ends here<br>\n\nNext"), ["Ends here", "Next"]);
        // Not a `br` tag: no break (the runs stay apart as before).
        assert_eq!(texts("A<bra>B"), ["A", "B"]);
        let md =
            convert("First<br>Second\n\n- a<br><br>b\n\nx \\<br> y `<br>`").export_to_markdown();
        assert!(md.starts_with("First  \nSecond\n\n"), "{md}");
        assert!(md.contains("&lt;br&gt;"), "{md}");
        assert!(!md.contains("FirstSecond"), "{md}");
    }

    /// docling#5462 (#1300): a link target that is empty, or that has a
    /// scheme AnyUrl rejects (a bad port, an invalid IPv4 host), gives no
    /// link — the text stays; a path, a drive path and a valid URL do.
    #[test]
    fn malformed_link_targets_are_dropped() {
        let md = convert(
            "[API](https://api.example.com:{port}/v1) [C](http://1.2.3.256/x) [B]() \
             [ok](http://1.2.3.4/x) [p](sub/page.html) [d](C:/docs/page.html)",
        )
        .export_to_markdown();
        assert_eq!(
            md.trim(),
            "API C B [ok](http://1.2.3.4/x) [p](sub/page.html) [d](C:/docs/page.html)"
        );
        let json = convert("[API](https://api.example.com:{port}/v1)").export_to_json_value();
        assert!(json["texts"][0]
            .get("hyperlink")
            .is_none_or(|h| h.is_null()));
        assert_eq!(json["texts"][0]["text"], "API");
    }

    /// docling#4991: an escape inside link text stays in the one text item
    /// that carries the link; inside a rich table cell the runs are `z` and
    /// `* w`, not `z`, `*` and `w`.
    #[test]
    fn a_backslash_escape_in_a_link_or_rich_cell_stays_in_its_run() {
        let json = convert(r"[a\_b](http://x.y)").export_to_json_value();
        let texts = json["texts"].as_array().unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0]["text"], "a_b");
        assert!(texts[0]["hyperlink"]
            .as_str()
            .unwrap()
            .starts_with("http://x.y"));

        let (texts, _) = json_texts("| h |\n|---|\n| **z**\\* w |");
        let texts: Vec<&str> = texts.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, ["z", "* w"]);
    }

    /// #1022, docling#4596 (`test_convert_strips_leading_frontmatter`): a
    /// leading `---` block that is a YAML mapping is dropped; a `---`
    /// followed by a blank line stays a thematic break, and a block that is
    /// not a mapping stays content.
    #[test]
    fn a_leading_yaml_frontmatter_is_dropped() {
        let cases = [
            ("---\ntitle: T\n---\n\n# H\n\nbody\n", "# H\n\nbody"),
            (
                "---\r\ntitle: T\r\n---\r\n\r\n# H\r\n\r\nbody\r\n",
                "# H\n\nbody",
            ),
            (
                "---\ntitle: T\n\ntags: [a, b]\n---\n\n# H\n\nbody\n",
                "# H\n\nbody",
            ),
            ("---\ntitle: T\n...\n\n# H\n\nbody\n", "# H\n\nbody"),
            ("---\n\n# H\n\nbody\n", "# H\n\nbody"),
            (
                "---\n\nNote: this is important.\n\n---\n\nbody\n",
                "Note: this is important.\n\nbody",
            ),
            (
                "---\nJust a sentence\n---\n\nbody\n",
                "## Just a sentence\n\nbody",
            ),
            ("---\n---\n\n# H\n\nbody\n", "# H\n\nbody"),
            ("---\ntitle: T\n---", ""),
            ("---   \ntitle: T\n---  \n\n# H\n\nbody\n", "# H\n\nbody"),
        ];
        for (md, expected) in cases {
            let out = convert(md).export_to_markdown();
            assert_eq!(out.trim_end(), expected, "{md:?}");
        }
        // Frontmatter directly followed by content keeps the content
        // (`test_convert_frontmatter_followed_by_content_keeps_the_content`).
        let out = convert("---\ntitle: T\n---\nIntro\nSection\n---\n\nbody\n").export_to_markdown();
        assert!(!out.contains("title: T"), "{out}");
        for word in ["Intro", "Section", "body"] {
            assert!(out.contains(word), "{out}");
        }
    }

    /// #1275: the frontmatter as document metadata — the issue's block,
    /// Pandoc's `name:` author mappings, flow and comma keyword lists,
    /// quoted and folded scalars, other keys as properties; no metadata
    /// from a block that is not frontmatter.
    #[test]
    fn frontmatter_is_document_metadata() {
        let m = frontmatter_metadata(
            "---\ntitle: Synthetic citation example\nauthor:\n  - Ada Example\n  - Lin Example\ndate: 2026-01-15\nlang: en-US\n---\n\nBody\n",
        );
        assert_eq!(m.title.as_deref(), Some("Synthetic citation example"));
        assert_eq!(m.authors, ["Ada Example", "Lin Example"]);
        assert_eq!(m.date.as_deref(), Some("2026-01-15"));
        assert_eq!(m.language.as_deref(), Some("en-US"));

        let m = frontmatter_metadata(concat!(
            "---\n",
            "title: \"Quoted: \\\"title\\\"\" # a comment\n",
            "author:\n",
            "- name: Ada Example\n",
            "  affiliation: Example Lab\n",
            "- name: 'Lin O''Example'\n",
            "keywords: [alpha, \"beta, gamma\"]\n",
            "abstract: >\n",
            "  Folded\n",
            "  text.\n",
            "documentclass: article\n",
            "---\n",
        ));
        assert_eq!(m.title.as_deref(), Some("Quoted: \"title\""));
        assert_eq!(m.authors, ["Ada Example", "Lin O'Example"]);
        assert_eq!(m.keywords, ["alpha", "beta, gamma"]);
        assert_eq!(m.description.as_deref(), Some("Folded text."));
        assert_eq!(
            m.properties.get("documentclass").map(String::as_str),
            Some("article")
        );

        let m = frontmatter_metadata("---\nauthor: Solo Author\ntags: a, b\n---\n");
        assert_eq!(m.authors, ["Solo Author"]);
        assert_eq!(m.keywords, ["a", "b"]);

        assert!(frontmatter_metadata("# Title\n\n---\ntitle: x\n---\n").is_empty());
        assert!(frontmatter_metadata("---\nJust prose\n---\n").is_empty());
    }

    /// The mapping test behind [`strip_frontmatter`]: what `yaml.safe_load`
    /// gives a dict for, and what it does not.
    #[test]
    fn frontmatter_must_be_a_yaml_mapping() {
        for yes in [
            "title: T\n",
            "title: \"a: b\"\ntags:\n  - x\n  - y\n",
            "tags:\n- x\n- y\nauthor: me # comment\n",
            "{a: 1, b: [2, 3]}\n",
            "# a comment\nkey: |\n  block\n  text\n",
        ] {
            assert!(is_yaml_mapping(yes), "{yes:?}");
        }
        for no in [
            "",
            "Just a sentence\n",
            "- a\n- b\n",
            "title: [unclosed\n",
            "title: T\nnot an entry\n",
            "\ttitle: T\n",
        ] {
            assert!(!is_yaml_mapping(no), "{no:?}");
        }
        // Not at the very start: content, not frontmatter.
        assert_eq!(
            strip_frontmatter("x\n---\na: 1\n---\n"),
            "x\n---\na: 1\n---\n"
        );
        assert_eq!(strip_frontmatter("---\na: 1\n---\nrest"), "rest");
    }

    /// #1040: each paragraph after a raw HTML block keeps an inline group of
    /// its own. Upstream sends such a document through its HTML backend,
    /// where the `<span class='inline-group'>`s are parsed back as one
    /// paragraph, merging `**2.1** First.` and `**2.2** Second.`; here only
    /// the block itself is HTML (#1495).
    #[test]
    fn paragraphs_after_a_raw_html_block_keep_their_own_inline_groups() {
        for prefix in [
            "<!-- note -->\n\n",
            "<!--\nmulti\n-->\n\n",
            "<div>hi</div>\n\n",
            "",
        ] {
            let md = format!("{prefix}## 2. PURPOSE\n\n**2.1** First.\n\n**2.2** Second.\n");
            let json = convert(&md).export_to_json_value();
            let sizes: Vec<usize> = json["groups"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|g| g["label"] == "inline")
                .map(|g| g["children"].as_array().unwrap().len())
                .collect();
            assert_eq!(sizes, [2, 2], "{prefix:?}");
            let out = convert(&md).export_to_markdown();
            assert!(out.contains("First.\n\n**2.2**"), "{prefix:?}: {out}");
        }
    }

    /// Block nesting is capped at markdown-it's `maxNesting` (100): 50 000
    /// `>` or a 5 000-level list used to recurse the parser off the stack.
    /// The document still converts, with the content past the cap dropped.
    #[test]
    fn pathological_nesting_converts_instead_of_overflowing() {
        let quotes = ">".repeat(50_000) + " deep\n\nafter\n";
        let md = convert(&quotes).export_to_markdown();
        assert!(md.contains("after"), "{md:?}");
        let list: String = (0..5_000)
            .map(|i| format!("{}- item {i}\n", "  ".repeat(i)))
            .collect();
        let md = convert(&list).export_to_markdown();
        // 50 levels: the item tree's cap, which the nodes share (#1426).
        assert!(md.contains("item 0") && md.contains("item 49"), "{md:?}");
        assert!(!md.contains("item 4999"), "{md:?}");
        // Within the cap every level is kept.
        let shallow: String = (0..20)
            .map(|i| format!("{}- item {i}\n", "  ".repeat(i)))
            .collect();
        let md = convert(&shallow).export_to_markdown();
        assert!(md.contains("item 19"), "{md:?}");
    }

    #[test]
    fn inline_runs_keep_their_own_spacing_in_legacy() {
        // docling#3891 (#997): the runs carry their whitespace, no invented
        // space before the period.
        let doc = convert("Foo *emphasis* **strong** ***both***.\n");
        assert_eq!(
            doc.export_to_markdown(),
            "Foo *emphasis* **strong** ***both***.\n"
        );
    }

    #[test]
    fn strict_keeps_inline_clean() {
        let doc = convert_strict("Foo *emphasis* **strong** ***both***.\n");
        assert_eq!(
            doc.export_to_markdown(),
            "Foo *emphasis* **strong** ***both***.\n"
        );
    }

    /// `$$…$$` as a paragraph of its own is a formula item; inline math,
    /// a `$$…$$` inside prose or a link, and a price are the text they were.
    #[test]
    fn display_math_is_a_formula_and_inline_math_stays_text() {
        let doc = convert(
            "Costs $5 and $6, with $x^2$ inline and [$$E=mc^2$$](https://e.org) linked.\n\n\
             $$\n H(y) = -\\sum_i y_i \\log y_i \n$$\n\n\
             $$ a + b $$\n\n- item with $$c$$ inside\n",
        );
        let nodes: Vec<String> = doc
            .nodes()
            .iter()
            .map(|n| match n {
                Node::Paragraph { text } => format!("P:{text}"),
                Node::Formula { latex, orig, .. } => format!("F:{latex}|{orig}"),
                Node::ListItem { text, .. } => format!("L:{text}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            nodes,
            [
                "P:Costs $5 and $6, with $x^2$ inline and [$$E=mc^2$$](https://e.org) linked.",
                "F:H(y) = -\\sum_i y_i \\log y_i|H(y) = -\\sum_i y_i \\log y_i",
                "F:a + b|a + b",
                "L:item with $c$ inside",
            ]
        );
        let md = doc.export_to_markdown();
        assert!(md.contains("$$H(y) = -\\sum_i y_i \\log y_i$$"), "{md}");
    }

    /// #1274: TeX's `\(…\)` / `\[…\]` read as the dollar spellings; code,
    /// escaped backslashes, unclosed openers and Markdown's escaped
    /// brackets stay literal.
    #[test]
    fn tex_math_delimiters_read_as_dollar_math() {
        let src = "Inline: \\(a^2 + b^2 = c^2\\).\n\n\
                   \\[\n\\int_0^1 x^2\\,dx = \\frac{1}{3}\n\\]\n\n\
                   `\\(not math\\)` and `\\[not math\\]`\n\n\
                   ```latex\n\\[\nliteral code, not a formula\n\\]\n```\n\n\
                   ~~~\n\\(tilde\\)\n~~~\n\n\
                   Escaped \\\\(x\\\\) and open \\(y only, \\[1\\] cite.\n\n\
                   \\[ E = mc^2 \\]\n";
        let doc = convert(src);
        let nodes: Vec<String> = doc
            .nodes()
            .iter()
            .map(|n| match n {
                Node::Paragraph { text } => format!("P:{text}"),
                Node::Formula { latex, .. } => format!("F:{latex}"),
                Node::Code { text, .. } => format!("C:{text}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            nodes,
            [
                "P:Inline: $a^2 + b^2 = c^2$.",
                "F:\\int_0^1 x^2\\,dx = \\frac{1}{3}",
                "P:`\\(not math\\)` and `\\[not math\\]`",
                "C:\\[\nliteral code, not a formula\n\\]",
                "C:\\(tilde\\)",
                "P:Escaped \\(x\\) and open (y only, [1] cite.",
                "F:E = mc^2",
            ]
        );
        // Dollar math is untouched, and input without TeX delimiters
        // borrows.
        assert!(matches!(
            normalize_tex_math("$x$ and $$y$$"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            normalize_tex_math("    \\(indented code\\)\n"),
            "    \\(indented code\\)\n"
        );

        // End to end with #1273: TeX-delimited math reaches the Typst
        // export as math, a fenced `latex` block stays literal code.
        let typ = convert(
            "\\[\n\\begin{cases}\nx^2 & x \\ge 0 \\\\\n-x & x < 0\n\\end{cases}\n\\]\n\n\
             Inline \\(\\left(\\frac{a}{b}\\right)\\).\n\n```latex\n\\[x\\]\n```\n",
        )
        .export_to_typst();
        assert!(
            typ.contains("$ cases(x^(2) & x ≥ 0, - x & x < 0) $"),
            "{typ}"
        );
        assert!(typ.contains("Inline $lr(\\( frac(a, b) \\))$."), "{typ}");
        assert!(typ.contains("```latex\n\\[x\\]\n```"), "{typ}");
    }

    /// #1344: a display formula opened on the line right after a prose
    /// line ends the paragraph — `\[…\]` or `$$…$$`, several lines or one —
    /// and prose after its closer is a paragraph of its own. Mid-line
    /// display math, inline math and fenced code stay as they were.
    #[test]
    fn display_math_right_after_a_paragraph_line_is_a_formula() {
        let src = "**a.**\n\\[\n24 \\times 30 = 720\n\\]\n\n\
                   Text before\n$$\nx = 1\n$$\n\n\
                   One line:\n\\[ y = 2 \\]\n\n\
                   text\n\\[x=1\\]\nwhich continues.\n\n\
                   Separated by a blank line (already works):\n\n\\[\nz = 3\n\\]\n\n\
                   mid a $$m$$ b and $i$ inline\n\n\
                   ```\ntext\n$$\nc = 1\n$$\n```\n";
        let expected = [
            "P:**a.**",
            "F:24 \\times 30 = 720",
            "P:Text before",
            "F:x = 1",
            "P:One line:",
            "F:y = 2",
            "P:text",
            "F:x=1",
            "P:which continues.",
            "P:Separated by a blank line (already works):",
            "F:z = 3",
            "P:mid a $m$ b and $i$ inline",
            "C:text\n$$\nc = 1\n$$",
        ];
        let doc = convert(src);
        let nodes: Vec<String> = doc
            .nodes()
            .iter()
            .map(|n| match n {
                Node::Paragraph { text } => format!("P:{text}"),
                Node::Formula { latex, .. } => format!("F:{latex}"),
                Node::Code { text, .. } => format!("C:{text}"),
                Node::ListItem { text, .. } => format!("L:{text}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(nodes, expected, "{nodes:#?}");
        let md = doc.export_to_markdown();
        assert!(!md.contains("\\$\\$"), "{md}");
    }

    #[test]
    fn strict_keeps_code_language_and_inline_code() {
        let doc = convert_strict("```rust\nlet x = 1;\n```\n");
        assert_eq!(doc.export_to_markdown(), "```rust\nlet x = 1;\n```\n");
    }

    #[test]
    fn ordered_list_honors_start() {
        let doc = convert("3. third\n4. fourth\n");
        assert_eq!(doc.export_to_markdown(), "3. third\n4. fourth\n");
    }

    /// A list item's blocks after its text — a second paragraph, a code
    /// block, a quote, a table — follow the item line, as docling prints
    /// them; they were all dropped. The list goes on numbering after them.
    #[test]
    fn list_item_blocks_after_its_text_are_kept() {
        let doc = convert(
            "1. one\n\n   extra para\n\n2. two\n\n   ```\n   code\n   ```\n\n\
             3. three\n\n   > quoted\n\n4. four\n\n   | a | b |\n   |---|---|\n   | 1 | 2 |\n",
        );
        assert_eq!(
            doc.export_to_markdown(),
            "1. one\n\nextra para\n\n2. two\n\n```\ncode\n```\n\n3. three\n\nquoted\n\n\
             4. four\n\n|   a |   b |\n|-----|-----|\n|   1 |   2 |\n"
        );
    }

    /// A cell keeps its inline formatting, as docling prints it since 2.135
    /// (docling#4488) — it used to be flattened to plain text.
    #[test]
    fn parses_github_table_formatted_cells() {
        let doc = convert("| **A** | B |\n|---|---|\n| x `y` | ~~z~~ |\n");
        assert_eq!(
            doc.export_to_markdown(),
            "| **A**   | B     |\n|---------|-------|\n| x `y`   | ~~z~~ |\n"
        );
    }

    /// #1502: a bare URL that closes an emphasis is a link, and the
    /// punctuation and the unmatched `)` after a URL are not in it.
    #[test]
    fn bare_urls_end_where_gfm_ends_them() {
        let links = |md: &str| -> Vec<String> {
            convert(md).export_to_json_value()["texts"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| Some(t["hyperlink"].as_str()?.to_string()))
                .collect()
        };
        for (md, expected) in [
            ("**https://e.org/bold**\n", vec!["https://e.org/bold"]),
            ("*See https://e.org/page.*\n", vec!["https://e.org/page"]),
            ("**https://e.org/a**: b\n", vec!["https://e.org/a"]),
            ("***https://e.org/a***\n", vec!["https://e.org/a"]),
            ("(see https://e.org/page).\n", vec!["https://e.org/page"]),
            ("(see https://e.org/a_(b)).\n", vec!["https://e.org/a_(b)"]),
            ("Really https://e.org/a?!.\n", vec!["https://e.org/a"]),
            // The address goes on past the markup: no link, not half of one.
            ("https://e.org/a*b*c\n", vec![]),
            ("[https://e.org/list]\n", vec![]),
        ] {
            assert_eq!(links(md), expected, "{md}");
        }
    }

    /// Code is literal: an entity in a code span or block stays as written,
    /// in the Markdown as in the JSON, with raw HTML in the document or not.
    #[test]
    fn entities_in_code_stay_as_written() {
        let md = "`&amp;` and `a &lt; b`\n\n```\nx &amp;&amp; y\n```\n";
        assert_eq!(convert(md).export_to_markdown(), md);
        let with_html = convert(&format!("{md}\n<!-- c -->\n"));
        assert_eq!(with_html.export_to_markdown(), md);
    }

    /// #1501: a code span that is all of its block stays inline code — in a
    /// paragraph (docling makes a code block of it), a list item and a
    /// heading (where docling keeps its text alone) — and so does a formula;
    /// `$$…$$` in running text, an item or a cell is a formula too.
    #[test]
    fn a_lone_code_span_or_formula_keeps_its_kind() {
        let md = "`make all`\n\n- `start`\n- $x^2$\n- $$c = d$$\n\n## `config`\n\n### $E_0$\n";
        let expected = "`make all`\n\n- `start`\n- $x^2$\n- $c = d$\n\n## `config`\n\n### $E_0$\n";
        assert_eq!(convert(md).export_to_markdown(), expected);
        let doc = convert("The sum $$a_1 + b$$ is known; $$ to $$$ and $$ x $$ is not.\n");
        assert_eq!(
            doc.export_to_markdown(),
            "The sum $a_1 + b$ is known; $$ to $$$ and $$ x $$ is not.\n"
        );
        let doc = convert("| f |\n|---|\n| $$x^2$$ |\n");
        assert!(doc.export_to_markdown().contains("| $x^2$"));
        assert!(doc.export_to_latex().contains("$x^2$"));
    }
}
