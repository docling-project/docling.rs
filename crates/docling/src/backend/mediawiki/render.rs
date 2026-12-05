//! Wikitext → HTML: docling's `_parser.py` (balanced syntax tree over the
//! token stream), `render.py` (the HTML the HTML backend then reads) and
//! `_emphasis.py` (merging adjacent bold/italic runs), ported one function
//! at a time. Nothing is fetched or expanded: templates render only for the
//! handful upstream understands (infoboxes, `lang`, `convert`, dates,
//! citations, …), every other one disappears.

use std::collections::{HashMap, HashSet};

use super::tokenizer::Tok;
use super::{ReferenceBudget, ReferenceMode};

/// A balanced construct: its opening token and what lies between it and
/// its closer (`Syntax`).
#[derive(Debug)]
pub(crate) struct Syntax {
    start: Tok,
    children: Vec<WNode>,
    /// Identity for the reference tables (Python's `id(node)`).
    id: usize,
}

#[derive(Debug)]
pub(crate) enum WNode {
    Tok(Tok),
    Syn(Syntax),
}

fn closes(start: &Tok, tok: &Tok) -> bool {
    matches!(
        (start, tok),
        (Tok::TemplateOpen, Tok::TemplateClose)
            | (Tok::ArgumentOpen, Tok::ArgumentClose)
            | (Tok::WikilinkOpen, Tok::WikilinkClose)
            | (Tok::ExternalLinkOpen, Tok::ExternalLinkClose)
            | (Tok::HtmlEntityStart, Tok::HtmlEntityEnd)
            | (Tok::HeadingStart(_), Tok::HeadingEnd)
            | (Tok::CommentStart, Tok::CommentEnd)
            | (Tok::TagOpenOpen(_), Tok::TagCloseSelfclose)
            | (Tok::TagOpenOpen(_), Tok::TagCloseClose)
    )
}

fn opens(tok: &Tok) -> bool {
    matches!(
        tok,
        Tok::TemplateOpen
            | Tok::ArgumentOpen
            | Tok::WikilinkOpen
            | Tok::ExternalLinkOpen
            | Tok::HtmlEntityStart
            | Tok::HeadingStart(_)
            | Tok::CommentStart
            | Tok::TagOpenOpen(_)
    )
}

/// `parse_wikitext`'s grouping: balanced syntax, separators kept.
pub(crate) fn build_tree(tokens: Vec<Tok>) -> Result<Vec<WNode>, &'static str> {
    let mut root: Vec<WNode> = Vec::new();
    let mut scopes: Vec<Syntax> = Vec::new();
    let mut next_id = 0usize;
    for tok in tokens {
        if let Some(top) = scopes.last() {
            if closes(&top.start, &tok) {
                let done = scopes.pop().expect("scope");
                match scopes.last_mut() {
                    Some(parent) => parent.children.push(WNode::Syn(done)),
                    None => root.push(WNode::Syn(done)),
                }
                continue;
            }
        }
        if opens(&tok) {
            next_id += 1;
            scopes.push(Syntax {
                start: tok,
                children: Vec::new(),
                id: next_id,
            });
        } else {
            match scopes.last_mut() {
                Some(parent) => parent.children.push(WNode::Tok(tok)),
                None => root.push(WNode::Tok(tok)),
            }
        }
    }
    if !scopes.is_empty() {
        return Err("Unclosed wikitext syntax after tokenization.");
    }
    Ok(root)
}

// ---- helpers -------------------------------------------------------------

/// Python's `html.escape`.
pub(crate) fn escape(s: &str, quote: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quote => out.push_str("&quot;"),
            '\'' if quote => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn is_tok(n: &WNode, pred: impl Fn(&Tok) -> bool) -> bool {
    matches!(n, WNode::Tok(t) if pred(t))
}

/// `_split`: the nodes between separators of one kind.
fn split<'a>(nodes: &'a [WNode], sep: impl Fn(&Tok) -> bool) -> Vec<Vec<&'a WNode>> {
    let mut parts: Vec<Vec<&WNode>> = vec![Vec::new()];
    for n in nodes {
        if is_tok(n, &sep) {
            parts.push(Vec::new());
        } else {
            parts.last_mut().expect("part").push(n);
        }
    }
    parts
}

fn split_refs<'a>(nodes: &[&'a WNode], sep: impl Fn(&Tok) -> bool) -> Vec<Vec<&'a WNode>> {
    let mut parts: Vec<Vec<&WNode>> = vec![Vec::new()];
    for &n in nodes {
        if is_tok(n, &sep) {
            parts.push(Vec::new());
        } else {
            parts.last_mut().expect("part").push(n);
        }
    }
    parts
}

/// `_plain`: the text of nodes, entities decoded, markup dropped.
fn plain(nodes: &[&WNode]) -> String {
    let mut out = String::new();
    for n in nodes {
        match n {
            WNode::Tok(Tok::Text(t)) => out.push_str(t),
            WNode::Syn(s) if matches!(s.start, Tok::HtmlEntityStart) => out.push_str(&entity(s)),
            WNode::Syn(s) => out.push_str(&plain(&s.children.iter().collect::<Vec<_>>())),
            _ => {}
        }
    }
    out
}

/// `_entity`: the character an entity names.
fn entity(node: &Syntax) -> String {
    let mut raw = String::new();
    for part in &node.children {
        match part {
            WNode::Tok(Tok::HtmlEntityNumeric) => raw.push('#'),
            WNode::Tok(Tok::HtmlEntityHex(c)) => raw.push_str(c),
            WNode::Tok(Tok::Text(t)) => raw.push_str(t),
            _ => {}
        }
    }
    raw.push(';');
    let (decoded, used) = crate::backend::webvtt::char_reference(&raw);
    if used == 0 {
        format!("&{raw}")
    } else {
        format!("{decoded}{}", &raw[used..])
    }
}

/// `_Tag`: a tag construct's name, attributes, body and wiki markup.
struct TagInfo<'a> {
    name: String,
    attrs: HashMap<String, String>,
    body: Vec<&'a WNode>,
    marker: String,
}

fn tag_info(node: &Syntax) -> TagInfo<'_> {
    let parts = split(&node.children, |t| matches!(t, Tok::TagCloseOpen));
    let head = &parts[0];
    let attr_parts = split_refs(head, |t| matches!(t, Tok::TagAttrStart));
    let mut attrs = HashMap::new();
    for attribute in &attr_parts[1..] {
        let kv = split_refs(attribute, |t| matches!(t, Tok::TagAttrEquals));
        if kv.len() > 1 {
            attrs.insert(plain(&kv[0]).to_lowercase(), plain(&kv[1]));
        }
    }
    let body = match parts.get(1) {
        Some(b) => split_refs(b, |t| matches!(t, Tok::TagOpenClose))
            .into_iter()
            .next()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    TagInfo {
        name: plain(&attr_parts[0]).trim().to_lowercase(),
        attrs,
        body,
        marker: match &node.start {
            Tok::TagOpenOpen(Some(m)) => m.clone(),
            _ => String::new(),
        },
    }
}

/// `_list_marker`: `*`, `#`, `;` or `:` for a wiki list marker, else "".
fn list_marker(n: &WNode) -> &str {
    if let WNode::Syn(s) = n {
        if let Tok::TagOpenOpen(Some(m)) = &s.start {
            if matches!(m.as_str(), "*" | "#" | ";" | ":") {
                return m;
            }
        }
    }
    ""
}

fn list_container(m: char) -> &'static str {
    match m {
        '*' => "ul",
        '#' => "ol",
        _ => "dl",
    }
}

fn list_item(m: char) -> &'static str {
    match m {
        '*' | '#' => "li",
        ';' => "dt",
        _ => "dd",
    }
}

fn template_name(node: &Syntax) -> String {
    let mut name = Vec::new();
    for c in &node.children {
        if is_tok(c, |t| matches!(t, Tok::TemplateParamSeparator)) {
            break;
        }
        name.push(c);
    }
    plain(&name)
        .replace('_', " ")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_infobox(name: &str) -> bool {
    name.starts_with("infobox ")
        || name == "infobox"
        || matches!(
            name,
            "taxobox" | "automatic taxobox" | "speciesbox" | "subspeciesbox"
        )
}

const BLOCK_TAGS: &[&str] = &[
    "blockquote",
    "dd",
    "div",
    "dl",
    "dt",
    "figure",
    "figcaption",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "li",
    "ol",
    "p",
    "pre",
    "source",
    "syntaxhighlight",
    "table",
    "ul",
];
const INLINE_TAGS: &[&str] = &[
    "abbr", "b", "big", "cite", "code", "del", "em", "i", "ins", "kbd", "mark", "q", "s", "samp",
    "small", "span", "strike", "strong", "sub", "sup", "tt", "u", "var",
];
const TABLE_TAGS: &[&str] = &["caption", "thead", "tbody", "tfoot", "tr", "td", "th"];
const HIDDEN_TAGS: &[&str] = &[
    "categorytree",
    "includeonly",
    "references",
    "script",
    "style",
    "templatedata",
];
const LINK_SCHEMES: &[&str] = &["http", "https", "ftp", "ftps", "mailto", "tel"];
const MAGIC_WORDS: &[&str] = &[
    "__NOTOC__",
    "__FORCETOC__",
    "__TOC__",
    "__NOEDITSECTION__",
    "__INDEX__",
    "__NOINDEX__",
    "__NEWSECTIONLINK__",
    "__NONEWSECTIONLINK__",
];

fn is_block(node: &Syntax) -> bool {
    match &node.start {
        Tok::TemplateOpen => {
            let name = template_name(node);
            is_infobox(&name) || name == "reflist" || name == "references"
        }
        Tok::HeadingStart(_) => true,
        Tok::WikilinkOpen => node
            .children
            .iter()
            .find_map(|c| match c {
                WNode::Tok(Tok::Text(t)) => Some(t),
                _ => None,
            })
            .is_some_and(|t| {
                let t = t.trim().to_lowercase();
                t.starts_with("file:") || t.starts_with("image:")
            }),
        Tok::TagOpenOpen(markup) => {
            !matches!(markup.as_deref(), Some("*" | "#" | ";" | ":")) && {
                let name = tag_info(node).name;
                BLOCK_TAGS.contains(&name.as_str()) || name == "references"
            }
        }
        _ => false,
    }
}

/// One line of `_lines`: inline nodes, or a block construct on its own.
enum Line<'a> {
    Inline(Vec<LNode<'a>>),
    Block(&'a Syntax),
}

/// A node of a line: a tree node, or a piece of a text token cut at a
/// newline (upstream re-creates `Text` tokens for those).
#[derive(Clone, Copy)]
enum LNode<'a> {
    Node(&'a WNode),
    Text(&'a str),
}

impl<'a> LNode<'a> {
    fn text(&self) -> Option<&'a str> {
        match self {
            LNode::Text(t) => Some(t),
            LNode::Node(WNode::Tok(Tok::Text(t))) => Some(t),
            _ => None,
        }
    }
    fn marker(&self) -> &'a str {
        match self {
            LNode::Node(n) => list_marker(n),
            LNode::Text(_) => "",
        }
    }
}

fn lines(nodes: &[WNode]) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut line: Vec<LNode> = Vec::new();
    for node in nodes {
        match node {
            WNode::Syn(s)
                if is_block(s)
                    && !(matches!(s.start, Tok::WikilinkOpen)
                        && line.first().is_some_and(|f| !f.marker().is_empty())) =>
            {
                if !line.is_empty() {
                    out.push(Line::Inline(std::mem::take(&mut line)));
                }
                out.push(Line::Block(s));
            }
            WNode::Tok(Tok::Text(t)) if t.contains('\n') => {
                let mut pieces = t.split('\n');
                let first = pieces.next().unwrap_or("");
                if !first.is_empty() {
                    line.push(LNode::Text(first));
                }
                for text in pieces {
                    out.push(Line::Inline(std::mem::take(&mut line)));
                    if !text.is_empty() {
                        line.push(LNode::Text(text));
                    }
                }
            }
            _ => line.push(LNode::Node(node)),
        }
    }
    if !line.is_empty() {
        out.push(Line::Inline(line));
    }
    out
}

/// `urlsplit(href).scheme` — "" when there is none; `None` when Python's
/// `urlsplit` would raise (an unbalanced IPv6 bracket in the netloc).
fn url_scheme(href: &str) -> Option<String> {
    let trimmed = href.trim_start_matches(|c: char| c <= ' ');
    let scheme = match trimmed.find(':') {
        Some(i)
            if i > 0
                && trimmed[..i].starts_with(|c: char| c.is_ascii_alphabetic())
                && trimmed[..i]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
        {
            trimmed[..i].to_ascii_lowercase()
        }
        _ => String::new(),
    };
    let rest = if scheme.is_empty() {
        trimmed
    } else {
        &trimmed[scheme.len() + 1..]
    };
    if let Some(net) = rest.strip_prefix("//") {
        let netloc = net.split(['/', '?', '#']).next().unwrap_or("");
        if netloc.contains('[') != netloc.contains(']') {
            return None;
        }
    }
    Some(scheme)
}

fn link(href: &str, label: &str, allow_relative: bool) -> String {
    let Some(scheme) = url_scheme(href) else {
        return label.to_string();
    };
    if !LINK_SCHEMES.contains(&scheme.as_str()) && (!scheme.is_empty() || !allow_relative) {
        return label.to_string();
    }
    format!("<a href=\"{}\">{label}</a>", escape(href, true))
}

/// `urllib.parse.quote(s, safe)`.
fn quote(s: &str, safe: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let c = b as char;
        if b.is_ascii_alphanumeric() || "_.-~".contains(c) || (b.is_ascii() && safe.contains(c)) {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urljoin(base, relative)` for the relative paths a wikilink makes (no
/// scheme, maybe a `#fragment`) against an `http(s)` base.
pub(crate) fn urljoin(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        return base.to_string();
    }
    let Some(scheme_end) = base.find("://") else {
        return rel.to_string();
    };
    let after = &base[scheme_end + 3..];
    let auth_end = after
        .find(['/', '?', '#'])
        .map_or(base.len(), |i| scheme_end + 3 + i);
    let origin = &base[..auth_end];
    let path = base[auth_end..].split(['?', '#']).next().unwrap_or("");
    let path = if path.is_empty() { "/" } else { path };
    if let Some(frag) = rel.strip_prefix('#') {
        let without = base.split('#').next().unwrap_or(base);
        return format!("{without}#{frag}");
    }
    let (rel_path, suffix) = match rel.find(['?', '#']) {
        Some(i) => (&rel[..i], &rel[i..]),
        None => (rel, ""),
    };
    let merged = if rel_path.starts_with('/') {
        rel_path.to_string()
    } else {
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        format!("{dir}{rel_path}")
    };
    // Remove dot segments (RFC 3986 5.2.4), as urljoin does.
    let mut segs: Vec<&str> = Vec::new();
    let parts: Vec<&str> = merged.split('/').collect();
    let n = parts.len();
    for (i, seg) in parts.iter().enumerate() {
        match *seg {
            "." => {
                if i == n - 1 {
                    segs.push("");
                }
            }
            ".." => {
                if segs.len() > 1 {
                    segs.pop();
                }
                if i == n - 1 {
                    segs.push("");
                }
            }
            s => segs.push(s),
        }
    }
    let mut joined = segs.join("/");
    if !joined.starts_with('/') {
        joined.insert(0, '/');
    }
    format!("{origin}{joined}{suffix}")
}

fn file_option_is_keyword(value: &str) -> bool {
    const WORDS: &[&str] = &[
        "thumb",
        "thumbnail",
        "frame",
        "frameless",
        "border",
        "left",
        "right",
        "center",
        "none",
        "baseline",
        "sub",
        "super",
        "top",
        "text-top",
        "middle",
        "bottom",
        "text-bottom",
        "upright",
    ];
    WORDS.contains(&value)
        || ["alt=", "link=", "class=", "lang=", "page=", "upright="]
            .iter()
            .any(|p| value.starts_with(p))
        || cached_regex!(r"^(?:\d+(?:x\d+)?|x\d+)px$").is_match(value)
}

// ---- the renderer ------------------------------------------------------

struct ListFrame {
    container: &'static str,
    item: Option<&'static str>,
}

fn close_list(frame: &ListFrame) -> String {
    match frame.item {
        Some(item) => format!("</{item}></{}>", frame.container),
        None => format!("</{}>", frame.container),
    }
}

type RefKey = (String, String);

pub(crate) struct Renderer<'t, 'b> {
    wiki_base: Option<String>,
    mode: ReferenceMode,
    budget: &'b mut ReferenceBudget,
    inline_refs: HashMap<RefKey, (String, usize)>,
    ref_nodes: HashMap<usize, RefKey>,
    ref_bodies: HashMap<RefKey, Vec<&'t WNode>>,
    ref_order: Vec<(String, Vec<RefKey>)>,
    ref_seen: HashSet<RefKey>,
    ref_numbers: HashMap<RefKey, usize>,
    emitted_groups: HashSet<String>,
}

/// Rendering failed: the inline references outgrew their budget.
#[derive(Debug)]
pub(crate) struct RenderError(pub(crate) String);

type RR<T> = Result<T, RenderError>;

impl<'t, 'b> Renderer<'t, 'b> {
    fn new(
        wiki_base: Option<String>,
        mode: ReferenceMode,
        budget: &'b mut ReferenceBudget,
    ) -> Self {
        Renderer {
            wiki_base,
            mode,
            budget,
            inline_refs: HashMap::new(),
            ref_nodes: HashMap::new(),
            ref_bodies: HashMap::new(),
            ref_order: Vec::new(),
            ref_seen: HashSet::new(),
            ref_numbers: HashMap::new(),
            emitted_groups: HashSet::new(),
        }
    }

    fn order_of(&mut self, group: &str) -> &mut Vec<RefKey> {
        if let Some(i) = self.ref_order.iter().position(|(g, _)| g == group) {
            &mut self.ref_order[i].1
        } else {
            self.ref_order.push((group.to_string(), Vec::new()));
            &mut self.ref_order.last_mut().expect("group").1
        }
    }

    fn collect_references(&mut self, nodes: &[&'t WNode], definitions: bool) {
        for node in nodes {
            let WNode::Syn(s) = node else { continue };
            if matches!(s.start, Tok::TagOpenOpen(_)) {
                let tag = tag_info(s);
                if tag.name == "ref" {
                    let group = tag.attrs.get("group").cloned().unwrap_or_default();
                    let name = tag
                        .attrs
                        .get("name")
                        .filter(|n| !n.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("anonymous:{}", s.id));
                    let key = (group.clone(), name);
                    if !tag.body.is_empty() && !self.ref_bodies.contains_key(&key) {
                        self.ref_bodies.insert(key.clone(), tag.body.clone());
                    }
                    if !definitions {
                        self.ref_nodes.insert(s.id, key.clone());
                        let seen = self.ref_seen.contains(&key);
                        let order = self.order_of(&group);
                        if !seen {
                            order.push(key.clone());
                            self.ref_seen.insert(key);
                        }
                    }
                    continue;
                }
                if tag.name == "references" {
                    self.collect_references(&tag.body, true);
                    continue;
                }
            }
            let children: Vec<&'t WNode> = s.children.iter().collect();
            self.collect_references(&children, definitions);
        }
    }

    fn body_of(&self, key: &RefKey) -> Option<Vec<&'t WNode>> {
        self.ref_bodies.get(key).cloned()
    }

    fn reference_list(&mut self, group: &str) -> RR<String> {
        if self.mode != ReferenceMode::List || self.emitted_groups.contains(group) {
            return Ok(String::new());
        }
        let keys: Vec<RefKey> = self
            .ref_order
            .iter()
            .find(|(g, _)| g == group)
            .map(|(_, k)| {
                k.iter()
                    .filter(|k| self.ref_bodies.contains_key(*k))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if keys.is_empty() {
            return Ok(String::new());
        }
        self.emitted_groups.insert(group.to_string());
        let mut out = String::from("<ol>");
        for key in keys {
            let body = self.body_of(&key).unwrap_or_default();
            out.push_str(&format!("<li>{}</li>", self.inlines(&body)?));
        }
        out.push_str("</ol>");
        Ok(out)
    }

    fn reference(&mut self, node: &Syntax) -> RR<String> {
        if self.mode == ReferenceMode::Omit {
            return Ok(String::new());
        }
        let Some(key) = self.ref_nodes.get(&node.id).cloned() else {
            return Ok(String::new());
        };
        let Some(body) = self.body_of(&key) else {
            return Ok(String::new());
        };
        if self.mode == ReferenceMode::Inline {
            if !self.inline_refs.contains_key(&key) {
                let content = self.inlines(&body)?;
                let rendered = if content.is_empty() {
                    String::new()
                } else {
                    format!("<sup>{content}</sup>")
                };
                let size = rendered.len();
                self.inline_refs.insert(key.clone(), (rendered, size));
            }
            let (rendered, size) = self.inline_refs[&key].clone();
            self.budget.charge(size)?;
            return Ok(rendered);
        }
        let number = self.ref_numbers.get(&key).copied().unwrap_or(0);
        let prefix = if key.0.is_empty() {
            String::new()
        } else {
            format!("{} ", escape(&key.0, true))
        };
        Ok(format!("<sup>[{prefix}{number}]</sup>"))
    }

    fn blocks(&mut self, nodes: &[WNode]) -> RR<String> {
        let mut output: Vec<String> = Vec::new();
        let mut paragraph: Vec<String> = Vec::new();
        let mut preformatted: Vec<String> = Vec::new();
        let mut lists: Vec<ListFrame> = Vec::new();

        fn flush_paragraph(output: &mut Vec<String>, paragraph: &mut Vec<String>) {
            if !paragraph.is_empty() {
                output.push(format!("<p>{}</p>", paragraph.join("\n").trim()));
                paragraph.clear();
            }
        }
        fn flush_pre(output: &mut Vec<String>, pre: &mut Vec<String>) {
            if !pre.is_empty() {
                output.push(format!("<pre>{}</pre>", pre.join("\n")));
                pre.clear();
            }
        }
        fn flush_lists(output: &mut Vec<String>, lists: &mut Vec<ListFrame>) {
            while let Some(f) = lists.pop() {
                output.push(close_list(&f));
            }
        }

        for line in lines(nodes) {
            let line = match line {
                Line::Block(s) => {
                    flush_paragraph(&mut output, &mut paragraph);
                    flush_pre(&mut output, &mut preformatted);
                    flush_lists(&mut output, &mut lists);
                    output.push(self.inline_syntax(s)?);
                    continue;
                }
                Line::Inline(l) => l,
            };
            let depth = line.iter().take_while(|n| !n.marker().is_empty()).count();
            let markers: String = line[..depth].iter().map(|n| n.marker()).collect();
            let content = &line[depth..];
            if !markers.is_empty() {
                flush_paragraph(&mut output, &mut paragraph);
                flush_pre(&mut output, &mut preformatted);
                if markers.ends_with(';') {
                    let parts = self.definition(content)?;
                    let mut parts = parts.into_iter();
                    let term = parts.next().unwrap_or_default();
                    add_list_item(&mut output, &mut lists, &markers, &term);
                    let dd_markers = format!("{}:", &markers[..markers.len() - 1]);
                    for definition in parts {
                        add_list_item(&mut output, &mut lists, &dd_markers, &definition);
                    }
                } else {
                    let rendered = self.lnodes(content)?;
                    add_list_item(&mut output, &mut lists, &markers, &rendered);
                }
                continue;
            }
            flush_lists(&mut output, &mut lists);
            let rendered = self.lnodes(content)?;
            if content
                .first()
                .and_then(LNode::text)
                .is_some_and(|t| t.starts_with(' '))
            {
                flush_paragraph(&mut output, &mut paragraph);
                preformatted.push(rendered.strip_prefix(' ').unwrap_or(&rendered).to_string());
            } else {
                flush_pre(&mut output, &mut preformatted);
                if !rendered.trim().is_empty() {
                    paragraph.push(rendered);
                } else {
                    flush_paragraph(&mut output, &mut paragraph);
                }
            }
        }
        flush_lists(&mut output, &mut lists);
        flush_pre(&mut output, &mut preformatted);
        flush_paragraph(&mut output, &mut paragraph);
        if self.mode == ReferenceMode::List {
            let groups: Vec<String> = self.ref_order.iter().map(|(g, _)| g.clone()).collect();
            for group in groups {
                let refs = self.reference_list(&group)?;
                if !refs.is_empty() {
                    output.push("<h2>References</h2>".into());
                    output.push(refs);
                }
            }
        }
        // Keep a heading only when its section, or one of its subsections,
        // has visible content; emission waits so chains of empty headings
        // vanish.
        let heading_re = cached_regex!(r"(?s)^<h([1-6])>.*</h[1-6]>$");
        let tag_re = cached_regex!(r"<[^>]*>");
        let mut result = String::new();
        let mut pending: Vec<(u8, String)> = Vec::new();
        let mut pending_markup: Vec<String> = Vec::new();
        for part in output {
            let heading = heading_re
                .captures(&part)
                .filter(|c| part.ends_with(&format!("</h{}>", &c[1])))
                .map(|c| c[1].parse::<u8>().unwrap_or(1));
            if let Some(level) = heading {
                pending_markup.clear();
                while pending.last().is_some_and(|(l, _)| *l >= level) {
                    pending.pop();
                }
                pending.push((level, part));
            } else {
                if !pending.is_empty() && tag_re.replace_all(&part, "").trim().is_empty() {
                    pending_markup.push(part);
                    continue;
                }
                for (_, text) in pending.drain(..) {
                    result.push_str(&text);
                }
                for m in pending_markup.drain(..) {
                    result.push_str(&m);
                }
                result.push_str(&part);
            }
        }
        Ok(result)
    }

    fn definition(&mut self, nodes: &[LNode]) -> RR<Vec<String>> {
        let mut parts: Vec<Vec<LNode>> = vec![Vec::new()];
        for n in nodes {
            if n.marker() == ":" {
                parts.push(Vec::new());
            } else {
                parts.last_mut().expect("part").push(*n);
            }
        }
        parts.iter().map(|p| self.lnodes(p)).collect()
    }

    fn lnodes(&mut self, nodes: &[LNode]) -> RR<String> {
        let mut out = String::new();
        for n in nodes {
            match n {
                LNode::Text(t) => out.push_str(&render_text(t)),
                LNode::Node(n) => out.push_str(&self.inline(n)?),
            }
        }
        Ok(out)
    }

    fn inlines(&mut self, nodes: &[&WNode]) -> RR<String> {
        let mut out = String::new();
        for n in nodes {
            out.push_str(&self.inline(n)?);
        }
        Ok(out)
    }

    fn inline(&mut self, node: &WNode) -> RR<String> {
        match node {
            WNode::Tok(Tok::Text(t)) => Ok(render_text(t)),
            WNode::Tok(_) => Ok(String::new()),
            WNode::Syn(s) => self.inline_syntax(s),
        }
    }

    fn inline_syntax(&mut self, node: &Syntax) -> RR<String> {
        let children: Vec<&WNode> = node.children.iter().collect();
        match &node.start {
            Tok::HtmlEntityStart => Ok(escape(&entity(node), false)),
            Tok::HeadingStart(level) => Ok(format!(
                "<h{level}>{}</h{level}>",
                self.inlines(&children)?.trim()
            )),
            Tok::WikilinkOpen => self.wiki_link(&children),
            Tok::ExternalLinkOpen => {
                let parts = split_refs(&children, |t| matches!(t, Tok::ExternalLinkSeparator));
                let href = plain(&parts[0]).trim().to_string();
                let visible = match parts.get(1) {
                    Some(label) => self.inlines(label)?.trim().to_string(),
                    None => escape(&href, true),
                };
                Ok(link(&href, &visible, href.starts_with("//")))
            }
            Tok::TemplateOpen => self.template(node),
            Tok::ArgumentOpen => {
                let parts = split_refs(&children, |t| matches!(t, Tok::ArgumentSeparator));
                match parts.get(1) {
                    Some(default) => self.inlines(default),
                    None => Ok(String::new()),
                }
            }
            Tok::TagOpenOpen(_) => {
                let tag = tag_info(node);
                match tag.name.as_str() {
                    "ref" => self.reference(node),
                    "references" => {
                        let group = tag.attrs.get("group").cloned().unwrap_or_default();
                        self.reference_list(&group)
                    }
                    _ => self.render_tag(&tag, None),
                }
            }
            // Comments and unexpanded templates have no visible content.
            _ => Ok(String::new()),
        }
    }

    fn template(&mut self, node: &Syntax) -> RR<String> {
        let name = template_name(node);
        let parts = split(&node.children, |t| matches!(t, Tok::TemplateParamSeparator));
        if name == "reflist" || name == "references" {
            let mut group = String::new();
            for part in &parts[1..] {
                let fields = split_refs(part, |t| matches!(t, Tok::TemplateParamEquals));
                if fields.len() > 1 && plain(&fields[0]).trim().to_lowercase() == "group" {
                    group = plain(&fields[1]).trim().to_string();
                }
            }
            return self.reference_list(&group);
        }
        const SUPPORTED: &[&str] = &[
            "lang",
            "transl",
            "transliteration",
            "in lang",
            "small",
            "mono",
            "nowrap",
            "nobr",
            "center",
            "ubl",
            "unbulleted list",
            "plainlist",
            "hlist",
            "convert",
            "cvt",
            "birth date",
            "birth date and age",
            "death date",
            "death date and age",
            "start date",
            "end date",
            "sortname",
            "citation",
        ];
        if !(is_infobox(&name)
            || name.starts_with("lang-")
            || name.starts_with("cite ")
            || SUPPORTED.contains(&name.as_str()))
        {
            return Ok(String::new());
        }
        let mut positional: Vec<String> = Vec::new();
        let mut named: Vec<(String, String)> = Vec::new();
        for part in &parts[1..] {
            let keys = split_refs(part, |t| matches!(t, Tok::TemplateParamEquals));
            if keys.len() > 1 {
                let key = plain(&keys[0]).trim().to_string();
                let value = self.inlines(&part[keys[0].len() + 1..])?.trim().to_string();
                if !key.is_empty() && key.chars().all(|c| c.is_numeric()) {
                    positional.push(value);
                } else {
                    named.push((key, value));
                }
            } else {
                positional.push(self.inlines(part)?.trim().to_string());
            }
        }
        if is_infobox(&name) {
            let mut rows = String::new();
            for (key, value) in &named {
                let normalized = key.to_lowercase().trim().replace(' ', "_");
                if value.is_empty()
                    || normalized.ends_with("_style")
                    || normalized.ends_with("_class")
                {
                    continue;
                }
                if matches!(
                    normalized.as_str(),
                    "image" | "image_size" | "image_upright" | "width"
                ) {
                    continue;
                }
                let label = escape(&key.trim().replace('_', " "), false);
                rows.push_str(&format!("<tr><th>{label}</th><td>{value}</td></tr>"));
            }
            return Ok(if rows.is_empty() {
                String::new()
            } else {
                format!("<table>{rows}</table>")
            });
        }
        let n = name.as_str();
        Ok(match n {
            "lang" | "transl" | "transliteration" | "in lang" => {
                positional.get(1).cloned().unwrap_or_default()
            }
            _ if n.starts_with("lang-")
                || matches!(n, "small" | "mono" | "nowrap" | "nobr" | "center") =>
            {
                positional.first().cloned().unwrap_or_default()
            }
            "ubl" | "unbulleted list" | "plainlist" | "hlist" => positional
                .iter()
                .filter(|v| !v.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("; "),
            "convert" | "cvt" => positional
                .iter()
                .take(2)
                .filter(|v| !v.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" "),
            "birth date" | "birth date and age" | "death date" | "death date and age"
            | "start date" | "end date" => {
                if positional.len() >= 3 {
                    positional[..3].join("-")
                } else {
                    positional.join(" ")
                }
            }
            "sortname" => positional
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" "),
            _ if n.starts_with("cite ") || n == "citation" => {
                let fields: HashMap<String, String> = named
                    .iter()
                    .map(|(k, v)| (k.to_lowercase().trim().to_string(), v.clone()))
                    .collect();
                [
                    "author",
                    "last",
                    "first",
                    "title",
                    "work",
                    "publisher",
                    "date",
                    "year",
                ]
                .iter()
                .filter_map(|k| fields.get(*k).filter(|v| !v.is_empty()).cloned())
                .collect::<Vec<_>>()
                .join(". ")
            }
            _ => String::new(),
        })
    }

    fn wiki_link(&mut self, nodes: &[&WNode]) -> RR<String> {
        let parts = split_refs(nodes, |t| matches!(t, Tok::WikilinkSeparator));
        let title = plain(&parts[0]).trim().to_string();
        let (namespace, local_title) = match title.split_once(':') {
            Some((ns, rest)) => (Some(ns), rest),
            None => (None, ""),
        };
        let ns = namespace.map(str::to_lowercase);
        if ns.as_deref() == Some("category") {
            return Ok(String::new());
        }
        if matches!(ns.as_deref(), Some("file") | Some("image")) {
            let mut caption_nodes: Vec<FileOpt> = Vec::new();
            if let Some(label) = parts.get(1) {
                for option in file_options(label) {
                    if option.is_empty() {
                        continue;
                    }
                    let all_text = option.iter().all(|o| matches!(o, FileOpt::Text(_)));
                    let plain_value = option
                        .iter()
                        .map(|o| match o {
                            FileOpt::Text(t) => t.clone(),
                            FileOpt::Node(n) => plain(&[*n]),
                        })
                        .collect::<String>();
                    if !all_text || !file_option_is_keyword(&plain_value.trim().to_lowercase()) {
                        caption_nodes = option;
                    }
                }
            }
            let mut caption = String::new();
            for o in &caption_nodes {
                match o {
                    FileOpt::Text(t) => caption.push_str(&render_text(t)),
                    FileOpt::Node(n) => caption.push_str(&self.inline(n)?),
                }
            }
            let caption = caption.trim();
            let image = format!("<img alt=\"{}\">", escape(local_title.trim(), true));
            return Ok(if caption.is_empty() {
                format!("<figure>{image}</figure>")
            } else {
                format!("<figure>{image}<figcaption>{caption}</figcaption></figure>")
            });
        }
        let title = title.strip_prefix(':').unwrap_or(&title).to_string();
        let visible = match parts.get(1) {
            Some(label) if !label.is_empty() => self.inlines(label)?,
            _ => escape(&title, true),
        };
        let (page, fragment) = match title.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (title.as_str(), None),
        };
        let mut href = quote(&page.replace(' ', "_"), "/");
        if let Some(f) = fragment {
            href = format!("{href}#{}", quote(&f.replace(' ', "_"), "/"));
        }
        if let Some(base) = self.wiki_base.as_deref().filter(|b| !b.is_empty()) {
            if !page.is_empty() {
                href = urljoin(base, &href);
            }
        }
        Ok(if href.is_empty() {
            visible
        } else {
            link(&href, &visible, true)
        })
    }

    fn render_tag(&mut self, tag: &TagInfo, content: Option<String>) -> RR<String> {
        let name = match tag.name.as_str() {
            "strong" => "b",
            "em" => "i",
            n => n,
        };
        if HIDDEN_TAGS.contains(&name) {
            return Ok(String::new());
        }
        if matches!(name, "hr" | "br" | "wbr") {
            return Ok(format!("<{name}>"));
        }
        if matches!(name, "pre" | "source" | "syntaxhighlight") {
            let body = escape(&plain(&tag.body), false);
            let language = tag.attrs.get("lang").map(|l| l.trim()).unwrap_or("");
            if !language.is_empty() && name != "pre" {
                return Ok(format!(
                    "<pre class=\"language-{}\">{body}</pre>",
                    escape(language, true)
                ));
            }
            return Ok(format!("<pre>{body}</pre>"));
        }
        if name == "math" {
            let tex = plain(&tag.body);
            return Ok(format!(
                "<span data-math-tex=\"{}\">{}</span>",
                escape(&tex, true),
                escape(&tex, false)
            ));
        }
        if matches!(name, "chem" | "ce") {
            return Ok(format!("<code>{}</code>", escape(&plain(&tag.body), false)));
        }
        if name == "table" {
            return self.table(&tag.body);
        }
        let content = match content {
            Some(c) => c,
            None => self.inlines(&tag.body)?,
        };
        if name == "a" {
            let href = tag.attrs.get("href").cloned().unwrap_or_default();
            return Ok(link(&href, &content, true));
        }
        if name == "ref" {
            return Ok(if content.is_empty() {
                String::new()
            } else {
                format!("<sup>{content}</sup>")
            });
        }
        if name == "span" {
            return Ok(content);
        }
        if BLOCK_TAGS.contains(&name) || INLINE_TAGS.contains(&name) || TABLE_TAGS.contains(&name) {
            let mut attrs = String::new();
            if matches!(name, "td" | "th") {
                for key in ["colspan", "rowspan"] {
                    if let Some(v) = tag.attrs.get(key) {
                        attrs.push_str(&format!(" {key}=\"{}\"", escape(v, true)));
                    }
                }
            }
            return Ok(format!("<{name}{attrs}>{content}</{name}>"));
        }
        Ok(content)
    }

    fn table(&mut self, nodes: &[&WNode]) -> RR<String> {
        let mut output = String::new();
        let mut cells = String::new();
        for node in nodes {
            let WNode::Syn(s) = node else { continue };
            if !matches!(s.start, Tok::TagOpenOpen(_)) {
                continue;
            }
            let tag = tag_info(s);
            if matches!(tag.name.as_str(), "td" | "th") {
                let content = self.inlines(&tag.body)?;
                // The tokenizer reads a `|+` caption as an implicit cell.
                if tag.marker == "|" && content.starts_with('+') {
                    output.push_str(&format!("<caption>{}</caption>", content[1..].trim()));
                } else {
                    cells.push_str(&self.render_tag(&tag, Some(content))?);
                }
                continue;
            }
            if !cells.is_empty() {
                output.push_str(&format!("<tr>{cells}</tr>"));
                cells.clear();
            }
            output.push_str(&self.render_tag(&tag, None)?);
        }
        if !cells.is_empty() {
            output.push_str(&format!("<tr>{cells}</tr>"));
        }
        Ok(format!("<table>{output}</table>"))
    }
}

/// A piece of a file link's option list (`_file_options` splits text tokens
/// at `|` into fresh text pieces).
#[derive(Clone)]
enum FileOpt<'a> {
    Text(String),
    Node(&'a WNode),
}

fn file_options<'a>(nodes: &[&'a WNode]) -> Vec<Vec<FileOpt<'a>>> {
    let mut options: Vec<Vec<FileOpt>> = vec![Vec::new()];
    for n in nodes {
        if let WNode::Tok(Tok::Text(t)) = n {
            let mut pieces = t.split('|');
            let first = pieces.next().unwrap_or("");
            if !first.is_empty() {
                options
                    .last_mut()
                    .expect("option")
                    .push(FileOpt::Text(first.to_string()));
            }
            for value in pieces {
                options.push(if value.is_empty() {
                    Vec::new()
                } else {
                    vec![FileOpt::Text(value.to_string())]
                });
            }
        } else {
            options.last_mut().expect("option").push(FileOpt::Node(n));
        }
    }
    options
}

fn render_text(t: &str) -> String {
    let mut value = t.to_string();
    for word in MAGIC_WORDS {
        if value.contains(word) {
            value = value.replace(word, "");
        }
    }
    escape(&value, false)
}

/// `_add_list_item`: open/close list containers to reach `markers`' depth
/// and start the item.
fn add_list_item(
    output: &mut Vec<String>,
    lists: &mut Vec<ListFrame>,
    markers: &str,
    content: &str,
) {
    let marks: Vec<char> = markers.chars().collect();
    let containers: Vec<&'static str> = marks.iter().map(|&m| list_container(m)).collect();
    let common = lists
        .iter()
        .zip(&containers)
        .take_while(|(f, c)| f.container == **c)
        .count();
    while lists.len() > common {
        let f = lists.pop().expect("frame");
        output.push(close_list(&f));
    }
    for depth in common..containers.len() {
        if let Some(last) = lists.last_mut() {
            if last.item.is_none() {
                let item = list_item(marks[depth - 1]);
                last.item = Some(item);
                output.push(format!("<{item}>"));
            }
        }
        output.push(format!("<{}>", containers[depth]));
        lists.push(ListFrame {
            container: containers[depth],
            item: None,
        });
    }
    let frame = lists.last_mut().expect("frame");
    if let Some(item) = frame.item {
        output.push(format!("</{item}>"));
    }
    let item = list_item(*marks.last().expect("marker"));
    frame.item = Some(item);
    output.push(format!("<{item}>{}", content.trim()));
}

/// `render_wikitext`: the page's HTML.
pub(crate) fn render_wikitext<'t>(
    tree: &'t [WNode],
    wiki_base: Option<&str>,
    mode: ReferenceMode,
    preserve_bold: bool,
    preserve_italic: bool,
    budget: &mut ReferenceBudget,
) -> Result<String, RenderError> {
    let mut renderer = Renderer::new(wiki_base.map(str::to_string), mode, budget);
    if mode != ReferenceMode::Omit {
        let top: Vec<&'t WNode> = tree.iter().collect();
        renderer.collect_references(&top, false);
        let mut numbers = HashMap::new();
        for (_, keys) in &renderer.ref_order {
            let valid = keys.iter().filter(|k| renderer.ref_bodies.contains_key(*k));
            for (n, key) in valid.enumerate() {
                numbers.insert(key.clone(), n + 1);
            }
        }
        renderer.ref_numbers = numbers;
    }
    let html = renderer.blocks(tree)?;
    Ok(normalize_emphasis(&html, preserve_bold, preserve_italic))
}

// ---- emphasis normalization (`_emphasis.py`) -----------------------------

struct Emphasis {
    preserve: [bool; 2],
    depth: [i32; 2],
    open: Vec<usize>,
    whitespace: Vec<String>,
    output: String,
}

const EMPHASIS: [&str; 2] = ["b", "i"];

impl Emphasis {
    fn styles(&mut self, styles: Vec<usize>) {
        let shared = self
            .open
            .iter()
            .zip(&styles)
            .take_while(|(a, b)| a == b)
            .count();
        for &tag in self.open[shared..].iter().rev() {
            self.output.push_str(&format!("</{}>", EMPHASIS[tag]));
        }
        for &tag in &styles[shared..] {
            self.output.push_str(&format!("<{}>", EMPHASIS[tag]));
        }
        self.open = styles;
    }

    fn flush_whitespace(&mut self) {
        for w in self.whitespace.drain(..) {
            self.output.push_str(&w);
        }
    }

    fn content(&mut self, value: &str) {
        let styles: Vec<usize> = (0..2)
            .filter(|&t| self.depth[t] > 0 && self.preserve[t])
            .collect();
        if !self.whitespace.is_empty() && styles != self.open {
            self.styles(Vec::new());
        }
        self.flush_whitespace();
        self.styles(styles);
        self.output.push_str(value);
    }

    fn boundary(&mut self, markup: &str) {
        self.styles(Vec::new());
        self.flush_whitespace();
        self.output.push_str(markup);
    }

    fn data(&mut self, data: &str) {
        if data.is_empty() {
            return;
        }
        if data.chars().all(char::is_whitespace) {
            self.whitespace.push(data.to_string());
        } else {
            self.content(data);
        }
    }
}

/// `normalize_emphasis`: merge equal emphasis around inline text, keep
/// every other HTML boundary. The input is the renderer's own HTML — every
/// `<` starts a tag, every `&` an entity the renderer escaped — so a small
/// scanner stands in for Python's `HTMLParser`.
pub(crate) fn normalize_emphasis(html: &str, preserve_bold: bool, preserve_italic: bool) -> String {
    if !html.contains("<b>") && !html.contains("<i>") {
        return html.to_string();
    }
    let mut n = Emphasis {
        preserve: [preserve_bold, preserve_italic],
        depth: [0, 0],
        open: Vec::new(),
        whitespace: Vec::new(),
        output: String::with_capacity(html.len()),
    };
    let entity_re = cached_regex!(r"^&(?:[a-zA-Z][-.a-zA-Z0-9]*|#(?:[0-9]+|[xX][0-9a-fA-F]+));");
    let mut rest = html;
    let mut text_start = 0usize;
    let mut i = 0usize;
    while i < rest.len() {
        let b = rest.as_bytes()[i];
        if b == b'<' {
            if let Some(end) = rest[i..].find('>') {
                n.data(&rest[text_start..i]);
                let markup = &rest[i..i + end + 1];
                let closing = markup.starts_with("</");
                let name: String = markup[if closing { 2 } else { 1 }..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
                    .to_ascii_lowercase();
                let idx = EMPHASIS.iter().position(|e| *e == name);
                match (idx, closing) {
                    (Some(t), false) => n.depth[t] += 1,
                    (Some(t), true) => n.depth[t] -= 1,
                    (None, false) => n.boundary(markup),
                    (None, true) => n.boundary(&format!("</{name}>")),
                }
                rest = &rest[i + end + 1..];
                i = 0;
                text_start = 0;
                continue;
            }
        } else if b == b'&' {
            if let Some(m) = entity_re.find(&rest[i..]) {
                n.data(&rest[text_start..i]);
                let ent = m.as_str().to_string();
                n.content(&ent);
                rest = &rest[i + m.end()..];
                i = 0;
                text_start = 0;
                continue;
            }
        }
        i += 1;
    }
    n.data(&rest[text_start..]);
    n.boundary("");
    n.output
}
