//! Typst serializer (#1226) — `--to typst`: the document body as Typst
//! markup (`.typ`), for a pure-Rust / WASM `document → Typst → PDF` chain
//! without Pandoc. docling has no Typst serializer, so there is no upstream
//! output to match; the walk follows the LaTeX serializer's ([`crate::latex`])
//! reading of the model — body layer only, a level-1 heading is the title,
//! runs of list items fold into (nested) lists, rich table cells render their
//! blocks — and the Markdown inline markers baked into the node text
//! (`**bold**`, `*italic*`, `~~strike~~`, `` `code` ``, `[text](url)`,
//! `$formula$`) become `#strong[…]` / `#emph[…]` / `#strike[…]` / `#raw(…)` /
//! `#link(…)[…]` / math.
//!
//! The output is body markup only: no `#set` rules, no template, no
//! preamble, so a caller wraps it in its own (`#import "template.typ": *`
//! then `#include "doc.typ"`). The crate gains no dependency — the Typst
//! compiler is the caller's.
//!
//! Mapping:
//! - headings → `=` × level (docling's title is the level-1 heading);
//! - paragraphs → escaped markup (every character Typst markup would read
//!   as syntax is backslash-escaped, line-start markers only at a line
//!   start), an in-text line break → Typst's `\` line break;
//! - lists → `-` / `+` items, nesting by two-space indentation; a checkbox
//!   item is a bullet with `☐` / `☒`. A numbered item keeps the number the
//!   document shows (#1538): `3.` where `+` would count differently (Typst
//!   reads lists in a row as one), `#enum(numbering: …)` for any other
//!   marker (`a)`, `Step 1:`);
//! - code → a fenced raw block with its language (a fence longer than any
//!   backtick run inside); inline code → `#raw("…")`;
//! - tables → `#table(columns: N, …)`, header rows as `table.header(…)`,
//!   spans as `table.cell(colspan: c, rowspan: r)[…]`, wrapped in
//!   `#figure(…, caption: […])` when captioned, footnotes after it;
//! - pictures → `#image("…")` under [`ImageMode::Referenced`] (the files
//!   are returned like the Markdown export's `artifacts/image_NNNNNN.<ext>`),
//!   in a `#figure` with its caption; otherwise — and for an encoding Typst
//!   cannot decode (EMF, TIFF, BMP) — a `/* image */` placeholder, a caption
//!   still making it a figure. Typst has no way to decode a `data:` URI, so
//!   [`ImageMode::Embedded`] falls back to the placeholder too;
//! - formulas → Typst math when the LaTeX source only uses the constructs
//!   [`latex_to_typst_math`] translates (scripts, `\frac`, `\sqrt`, Greek,
//!   operators, relations, arrows, `\mathbf` & co., `\left…\right` as
//!   scaling `lr(…)`, the `aligned` / `gather` / `cases` / matrix / `array`
//!   environments — #1273; mhchem's `\ce` / `\pu` subset — #1377,
//!   `crate::mhchem`), else the LaTeX as a `latex` raw block / inline
//!   raw — never a guess that might not compile.

use crate::document::{DoclingDocument, FieldItem, Node, Table, TableCell};
use crate::markdown::ImageMode;

/// Options for [`DoclingDocument::export_to_typst_with`].
#[derive(Debug, Clone)]
pub struct TypstExportOptions {
    /// How pictures carry their image: [`ImageMode::Referenced`] writes
    /// `#image("<artifacts_dir>/image_NNNNNN.<ext>")` and returns the
    /// files; any other mode is the placeholder (see the module docs).
    pub image_mode: ImageMode,
    /// The directory referenced images are named under.
    pub artifacts_dir: String,
}

impl Default for TypstExportOptions {
    fn default() -> Self {
        Self {
            image_mode: ImageMode::Placeholder,
            artifacts_dir: "artifacts".to_string(),
        }
    }
}

/// The Typst markup and, for [`ImageMode::Referenced`], the
/// `(path, bytes)` image files it links to.
pub type TypstOutput = (String, Vec<(String, Vec<u8>)>);

const IMAGE_PLACEHOLDER: &str = "/* image */";

struct Ctx {
    referenced: bool,
    artifacts_dir: String,
    pic_index: usize,
    artifacts: Vec<(String, Vec<u8>)>,
    /// The number Typst gives the next `+` item here: past the first after
    /// a numbered list with nothing but comments in between.
    next_number: u64,
}

/// Serialize `doc` as Typst body markup, ending in one newline (an empty
/// document is the empty string).
pub fn to_typst(doc: &DoclingDocument, options: &TypstExportOptions) -> TypstOutput {
    let mut ctx = Ctx {
        referenced: options.image_mode == ImageMode::Referenced,
        artifacts_dir: options.artifacts_dir.trim_end_matches('/').to_string(),
        pic_index: 0,
        artifacts: Vec::new(),
        next_number: 1,
    };
    // #1629: internal links and their destinations, decided at the end.
    let links = crate::link_targets::scope();
    // A run at a time (#1448): owed nodes are rendered as they are lowered.
    let mut parts = Vec::new();
    UNTRANSLATED.with_borrow_mut(Vec::clear);
    doc.for_each_node_run(&mut |run| parts.extend(render_nodes(&mut ctx, run, 0)));
    warn_untranslated(&UNTRANSLATED.with_borrow_mut(std::mem::take));
    let body = crate::link_targets::resolve(
        parts.join("\n\n"),
        |name, written| {
            if written {
                format!("<{name}>")
            } else {
                string_lit(&format!("#{name}"))
            }
        },
        |kind, name| match kind {
            // A heading's label ends its line.
            'H' => format!(" <{name}>"),
            // Anything else's is an invisible, locatable element in front:
            // on a line of its own before a block that must open one.
            'C' => format!("#metadata(none)<{name}>\n"),
            _ => format!("#metadata(none)<{name}>"),
        },
    );
    drop(links);
    let body = if body.is_empty() {
        body
    } else {
        format!("{body}\n")
    };
    (body, ctx.artifacts)
}

// ---------------------------------------------------------------------------
// Escaping
// ---------------------------------------------------------------------------

/// Escape `text` as Typst markup text. `line_start`: the text begins a
/// markup line, where `=`, `-`, `+`, `/` and `1.` open a heading / list /
/// term / enumeration. A newline becomes a Typst line break (`\` at the end
/// of the line) and the next line is escaped as a line start; a run of
/// newlines is one break (a blank line would end the paragraph).
pub fn escape_typst(text: &str, line_start: bool) -> String {
    // A literal mark (`fallback::literal`) is the character it stands for,
    // escaped below as that character is: `*`, a backtick and `[` are Typst
    // markup too.
    let text = crate::fallback::strip(text);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut at_start = line_start;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\r' {
            i += 1;
            continue;
        }
        if c == '\n' {
            while i < chars.len() && (chars[i] == '\n' || chars[i] == '\r') {
                i += 1;
            }
            // A trailing break carries nothing.
            if i < chars.len() {
                // Drop the spaces before the break: `\` must end the line.
                while out.ends_with(' ') || out.ends_with('\t') {
                    out.pop();
                }
                out.push_str(" \\\n");
                at_start = true;
                while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
            }
            continue;
        }
        if at_start {
            if c == ' ' || c == '\t' {
                i += 1;
                continue;
            }
            at_start = false;
            if matches!(c, '=' | '-' | '+' | '/') {
                out.push('\\');
                out.push(c);
                i += 1;
                continue;
            }
            if c.is_ascii_digit() {
                // `12.` opens an enumeration item: escape its dot.
                let mut j = i;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                out.extend(&chars[i..j]);
                if chars.get(j) == Some(&'.') {
                    out.push_str("\\.");
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        match c {
            '\\' | '#' | '$' | '*' | '_' | '`' | '<' | '>' | '@' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            // `//` and `/*` open comments.
            '/' if matches!(chars.get(i + 1), Some('/' | '*')) => out.push_str("\\/"),
            // `--` / `---` are dash shorthands, `-?` a soft hyphen.
            '-' if matches!(chars.get(i + 1), Some('-' | '?')) => out.push_str("\\-"),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// A Typst string literal (`"…"`, with `\\`, `\"` and control escapes).
pub(crate) fn string_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The JSON export's `unescape_text`: the model text minus the Markdown
/// escapes docling's serializer added.
fn unescape_text(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("\\_", "_")
}

// ---------------------------------------------------------------------------
// Inline markup — Markdown markers into Typst (module docs).
// ---------------------------------------------------------------------------

/// Render a text carrying docling's Markdown inline markers as Typst inline
/// markup, starting at a line start.
fn inline_md(md: &str) -> String {
    let chars: Vec<char> = crate::markdown::strip_hard_breaks(md).chars().collect();
    let mut w = Inline::new(true);
    render_inline(&chars, true, &mut w);
    w.finish()
}

/// [`inline_md`] for a table cell: a `$…$` in a plain cell stays text (as
/// in the LaTeX export), and newlines flatten to spaces.
fn inline_cell(md: &str) -> String {
    let flat = crate::markdown::strip_hard_breaks(md).replace('\n', " ");
    let chars: Vec<char> = flat.chars().collect();
    let mut w = Inline::new(true);
    render_inline(&chars, false, &mut w);
    w.finish()
}

/// The inline writer: plain runs are buffered and escaped on flush; after an
/// embedded `#call(…)` a following `.` or `(` would continue the expression
/// (a method call, another call), so a `;` ends it first.
struct Inline {
    out: String,
    plain: String,
    line_start: bool,
    after_code: bool,
    /// The plain text so far ended in a line break, owed to whatever comes
    /// next (#1503): [`escape_typst`] drops one at the end of its text.
    owed_break: bool,
}

impl Inline {
    fn new(line_start: bool) -> Self {
        Self {
            out: String::new(),
            plain: String::new(),
            line_start,
            after_code: false,
            owed_break: false,
        }
    }

    /// Write the break owed, ending the line as [`escape_typst`] does.
    fn pay_break(&mut self) -> bool {
        if !std::mem::take(&mut self.owed_break) {
            return false;
        }
        while self.out.ends_with([' ', '\t']) {
            self.out.pop();
        }
        self.out.push_str(" \\\n");
        self.after_code = false;
        true
    }

    fn flush(&mut self) {
        if self.plain.is_empty() {
            return;
        }
        let raw = unescape_text(&std::mem::take(&mut self.plain));
        let start = self.pay_break() || self.line_start && self.out.is_empty();
        let text = raw.trim_end_matches([' ', '\t', '\r', '\n']);
        let owes = raw.trim_end_matches([' ', '\t', '\r']).len() > text.len();
        let escaped = escape_typst(if owes { text } else { &raw }, start);
        self.owed_break = owes && !(self.out.is_empty() && text.is_empty());
        if self.after_code && continues_expr(&escaped) {
            self.out.push(';');
        }
        self.after_code = false;
        self.out.push_str(&escaped);
    }

    fn code(&mut self, s: &str) {
        self.flush();
        self.pay_break();
        if self.after_code && continues_expr(s) {
            self.out.push(';');
        }
        self.out.push_str(s);
        self.after_code = s.starts_with('#');
    }

    fn finish(mut self) -> String {
        self.flush();
        self.out
    }
}

/// Whether `next`, written right after an embedded expression, would extend
/// it: a call (`(`, `[`) or a field access (`.` and an identifier).
fn continues_expr(next: &str) -> bool {
    let mut it = next.chars();
    match it.next() {
        Some('(' | '[') => true,
        Some('.') => it.next().is_some_and(|c| c.is_alphabetic() || c == '_'),
        _ => false,
    }
}

fn starts_with(chars: &[char], at: usize, pat: &str) -> bool {
    let mut it = chars[at..].iter();
    pat.chars().all(|p| it.next() == Some(&p))
}

fn find(chars: &[char], from: usize, pat: &str) -> Option<usize> {
    let plen = pat.chars().count();
    (from..chars.len().saturating_sub(plen - 1)).find(|&i| starts_with(chars, i, pat))
}

fn render_inline(chars: &[char], formulas: bool, w: &mut Inline) {
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if chars[i] == '[' && !starts_with(chars, i, "[](") && !(i > 0 && chars[i - 1] == '!') {
            if let Some((label_end, url_end)) = link_bounds(chars, i) {
                let url: String = chars[label_end + 2..url_end].iter().collect();
                let link = hyperlink(&chars[i + 1..label_end], &url, formulas);
                w.code(&link);
                i = url_end + 1;
                continue;
            }
        }
        if chars[i] == '`' {
            if let Some((s, e, after)) = crate::markdown::code_span_bounds(chars, i) {
                let inner = &chars[s..e];
                if !inner.is_empty() && !inner.iter().all(|c| c.is_whitespace()) {
                    let raw: String = inner.iter().collect();
                    let raw = unescape_text(&raw);
                    // A fence flattened into the text (a rich cell's block
                    // code) is block raw; a span inline raw.
                    let fenced = after - e >= 3;
                    let raw = if fenced { raw.trim().to_string() } else { raw };
                    let call = if fenced {
                        format!("#raw({}, block: true)", string_lit(&raw))
                    } else {
                        format!("#raw({})", string_lit(&raw))
                    };
                    w.code(&call);
                    i = after;
                    continue;
                }
            }
        }
        let mut matched = false;
        for marker in ["***", "**", "*", "~~"] {
            if starts_with(chars, i, marker) {
                let mlen = marker.chars().count();
                if let Some(end) = find(chars, i + mlen, marker) {
                    let inner = &chars[i + mlen..end];
                    if !inner.is_empty() && !inner.iter().all(|c| c.is_whitespace()) {
                        let mut sub = Inline::new(true);
                        render_inline(inner, formulas, &mut sub);
                        let content = sub.finish();
                        let call = match marker {
                            "***" => format!("#strong[#emph[{content}]]"),
                            "**" => format!("#strong[{content}]"),
                            "*" => format!("#emph[{content}]"),
                            _ => format!("#strike[{content}]"),
                        };
                        w.code(&call);
                        i = end + mlen;
                        matched = true;
                    }
                }
                break;
            }
        }
        if matched {
            continue;
        }
        if formulas && starts_with(chars, i, "$$") {
            w.plain.push_str("$$");
            i += 2;
            continue;
        }
        // An inline formula, told from currency by Pandoc's
        // `tex_math_dollars` rule (as the LaTeX export does).
        if formulas && chars[i] == '$' {
            if let Some(end) = find(chars, i + 1, "$") {
                let non_space = |k: usize| chars.get(k).is_some_and(|c| !c.is_whitespace());
                let digit_after = chars.get(end + 1).is_some_and(|c| c.is_ascii_digit());
                if end > i + 1 && non_space(i + 1) && non_space(end - 1) && !digit_after {
                    let latex: String = chars[i + 1..end].iter().collect();
                    w.code(&formula(&latex, false));
                    i = end + 1;
                    continue;
                }
            }
        }
        w.plain.push(chars[i]);
        i += 1;
    }
}

/// For a `[` at `open`: the index of the `](` closing the label and of the
/// `)` closing the URL (balanced brackets / parentheses inside).
fn link_bounds(chars: &[char], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0i32;
    let mut label_end = None;
    for k in open + 1..chars.len() {
        match chars[k] {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            ']' if starts_with(chars, k, "](") => {
                label_end = Some(k);
                break;
            }
            ']' => return None,
            _ => {}
        }
    }
    let label_end = label_end?;
    let mut depth = 0usize;
    for (k, &c) in chars.iter().enumerate().skip(label_end + 2) {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return Some((label_end, k)),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `#link("url")[label]`; an unsafe destination (`javascript:`, #860)
/// keeps the label alone.
fn hyperlink(label: &[char], url: &str, formulas: bool) -> String {
    let mut sub = Inline::new(true);
    render_inline(label, formulas, &mut sub);
    let content = sub.finish();
    let url = unescape_text(url);
    if !crate::hyperlink::is_safe_hyperlink(&url) {
        return content;
    }
    if content.is_empty() {
        format!("#link({})", string_lit(&url))
    } else if let Some(placeholder) = crate::link_targets::link(&url) {
        // #1629: a place in the document (`#oak`) is a label, `<oak>`,
        // when the document writes it (`link_targets`) — Pandoc's shape.
        format!("#link({placeholder})[{content}]")
    } else {
        format!("#link({})[{content}]", string_lit(&url))
    }
}

/// A formula: Typst math when [`latex_to_typst_math`] can translate the
/// LaTeX, else the LaTeX source as raw text tagged `latex`.
/// A multi-row translation (`aligned`, `gather`) only as a display: rows
/// inside running text are not what the source meant.
fn formula(latex: &str, block: bool) -> String {
    let latex = latex.trim();
    match translate_math(latex) {
        Some(math) if block => format!("$ {} $", math.text),
        Some(math) if !math.multiline => format!("${}$", math.text),
        _ => {
            UNTRANSLATED.with_borrow_mut(|u| {
                if !u.iter().any(|seen| seen == latex) {
                    u.push(latex.to_string());
                }
            });
            if block {
                crate::markdown::code_fence("latex", latex)
            } else {
                format!("#raw({}, lang: \"latex\")", string_lit(latex))
            }
        }
    }
}

thread_local! {
    /// The formulas the running export left as LaTeX source, each once: a
    /// document that shows source to its reader still compiles, so the
    /// export says so (#1531).
    static UNTRANSLATED: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One line for the whole document, naming the first formula.
fn warn_untranslated(formulas: &[String]) {
    let Some(first) = formulas.first() else {
        return;
    };
    let mut shown: String = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((cut, _)) = shown.char_indices().nth(60) {
        shown.truncate(cut);
        shown.push('…');
    }
    let (n, noun) = match formulas.len() {
        1 => (1, "formula has"),
        n => (n, "formulas have"),
    };
    crate::warning!(
        "docling: typst: {n} {noun} no Typst translation and will print as LaTeX source: {shown}"
    );
}

// ---------------------------------------------------------------------------
// Blocks
// ---------------------------------------------------------------------------

/// The non-empty Typst blocks of a sibling run, list runs folded into
/// lists. `indent`: the list nesting the run sits in (0 at the body).
fn render_nodes(ctx: &mut Ctx, nodes: &[Node], indent: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < nodes.len() {
        // #1629: a link destination goes in front of the next block.
        if let Node::Anchor { id } = &nodes[i] {
            crate::link_targets::met(id);
            i += 1;
            continue;
        }
        let before = parts.len();
        if matches!(nodes[i], Node::ListItem { .. }) {
            let start = i;
            i += 1;
            loop {
                match nodes.get(i) {
                    Some(Node::ListItem { .. }) => i += 1,
                    Some(Node::Paragraph { text })
                        if text.is_empty()
                            && matches!(nodes.get(i + 1), Some(Node::ListItem { .. })) =>
                    {
                        i += 1
                    }
                    _ => break,
                }
            }
            for group in sibling_lists(&nodes[start..i]) {
                let text = render_list(group, indent, &mut ctx.next_number);
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        } else {
            let before = parts.len();
            render_one(ctx, &nodes[i], indent, &mut parts);
            // Anything but a comment ends the numbered list before it; a
            // container's content has counted for itself.
            if !holds_nodes(&nodes[i])
                && parts[before..]
                    .iter()
                    .any(|p| !(p.starts_with("/*") && p.ends_with("*/")))
            {
                ctx.next_number = 1;
            }
            i += 1;
        }
        if parts.len() > before && crate::link_targets::waiting() {
            label_block(&mut parts[before]);
        }
    }
    parts
}

/// #1629: the waiting link destinations onto a rendered block: a heading
/// takes the first as its label (`== Notes <notes>`); the others, and any
/// other block's, are `#metadata` elements in front — on a line of their
/// own when the block opens with line-start markup (a list, a heading, a
/// raw block).
fn label_block(block: &mut String) {
    let heading = block.starts_with('=');
    let own_line = heading || block.starts_with(['-', '+', '/']) || block.starts_with("```");
    let mut marks = match (heading, own_line) {
        (true, _) => crate::link_targets::take('H', 'C'),
        (false, true) => crate::link_targets::take('C', 'C'),
        (false, false) => crate::link_targets::take('B', 'B'),
    };
    if heading && !marks.is_empty() {
        block.push_str(&marks.remove(0));
    }
    let mut out = marks.concat();
    out.push_str(block);
    *block = out;
}

/// Whether [`render_one`] renders `node` through nodes inside it.
fn holds_nodes(node: &Node) -> bool {
    match node {
        Node::Commented { inner, .. }
        | Node::ScriptText { inner, .. }
        | Node::Located { inner, .. }
        | Node::Prov { inner, .. }
        | Node::Track { inner, .. } => holds_nodes(inner),
        Node::Group { label, .. } => label != "inline",
        Node::ListItem { .. } => true,
        _ => false,
    }
}

fn render_one(ctx: &mut Ctx, node: &Node, indent: usize, parts: &mut Vec<String>) {
    let push = |parts: &mut Vec<String>, s: String| {
        if !s.trim().is_empty() {
            parts.push(s);
        }
    };
    match node {
        Node::Heading { level, text } => {
            let body = inline_md(&text.replace('\n', " "));
            if !body.trim().is_empty() {
                let marks = "=".repeat(usize::from((*level).max(1)));
                parts.push(format!("{marks} {body}"));
            }
        }
        Node::Caption { text, .. } => push(parts, inline_md(text)),
        Node::LabeledText { .. } => render_one(ctx, &node.labeled_as_paragraph(), indent, parts),
        Node::Paragraph { text } | Node::ListText { text, .. } => {
            let t = text.trim();
            match t.strip_prefix("$$").and_then(|s| s.strip_suffix("$$")) {
                Some(inner) if !inner.trim().is_empty() => push(parts, formula(inner, true)),
                _ => push(parts, inline_md(text)),
            }
        }
        Node::CheckboxItem { checked, text } => {
            let mark = if *checked { "☒" } else { "☐" };
            push(parts, format!("- {mark} {}", inline_md(text)));
        }
        Node::Code { language, text, .. } => {
            let raw = unescape_text(text);
            let lang = language.as_deref().map(raw_lang).unwrap_or_default();
            push(parts, crate::markdown::code_fence(&lang, &raw));
        }
        Node::Formula { latex, orig, .. } => {
            if !latex.trim().is_empty() {
                push(parts, formula(latex, true));
            } else if !orig.trim().is_empty() {
                push(parts, "/* formula-not-decoded */".to_string());
            }
        }
        Node::Table(t) => push(parts, render_table(ctx, t)),
        Node::Picture {
            caption,
            image,
            description,
            ..
        } => {
            let alt = description
                .as_ref()
                .filter(|d| d.is_alt_text())
                .map(|d| d.text.as_str());
            let img = picture_body(ctx, image.as_ref(), alt);
            push(parts, figure(img, caption.as_deref()));
        }
        Node::Chart { table, caption, .. } => {
            push(parts, figure(None, caption.as_deref()));
            push(parts, render_table(ctx, table));
        }
        Node::Group { layer: Some(_), .. } => {}
        Node::TrackItem {
            caption, children, ..
        } => {
            if let Some(c) = caption {
                push(parts, inline_md(c));
            }
            push(parts, render_nodes(ctx, children, indent).join("\n\n"));
        }
        Node::Group {
            label, children, ..
        } => {
            if label == "inline" {
                push(parts, render_nodes(ctx, children, indent).join(" "));
            } else {
                push(parts, render_nodes(ctx, children, indent).join("\n\n"));
            }
        }
        Node::FieldRegion { items } => render_field_region(items, parts),
        Node::KeyValueGraph { .. } => {}
        Node::InlineGroup { md_text, .. } => push(parts, inline_md(md_text)),
        Node::TextDump(text) => push(parts, escape_typst(&unescape_text(text), true)),
        Node::CommentSection { .. } => {}
        Node::Commented { inner, .. } | Node::ScriptText { inner, .. } => {
            render_one(ctx, inner, indent, parts)
        }
        Node::Located { inner, .. } | Node::Prov { inner, .. } | Node::Track { inner, .. } => {
            render_one(ctx, inner, indent, parts)
        }
        Node::ListItem { .. } => {
            let text = render_list(std::slice::from_ref(node), indent, &mut ctx.next_number);
            push(parts, text);
        }
        Node::DoclangOnly(_)
        | Node::Furniture { .. }
        | Node::PageFurniture { .. }
        | Node::FurnitureText { .. }
        | Node::PictureChildren(_)
        | Node::PageBreak
        | Node::PageInfo { .. }
        | Node::ProvContinuation { .. }
        | Node::Anchor { .. } => {}
    }
}

/// A raw block's language tag: Typst reads it up to the first whitespace or
/// backtick, so keep a tag of `[A-Za-z0-9_+#.-]` only (docling's `C++`,
/// `C#`, `objective-c`), lower-cased; anything else is no tag.
fn raw_lang(lang: &str) -> String {
    let lang = lang.trim();
    if !lang.is_empty()
        && lang
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '#' | '.' | '-'))
    {
        lang.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// Field regions: the marker / key / value texts as paragraphs.
fn render_field_region(items: &[FieldItem], parts: &mut Vec<String>) {
    for item in items {
        for text in [&item.marker, &item.key, &item.value].into_iter().flatten() {
            let t = escape_typst(&unescape_text(text), true);
            if !t.trim().is_empty() {
                parts.push(t);
            }
        }
    }
}

/// The encodings Typst's `image` decodes.
fn typst_decodes(mimetype: &str) -> bool {
    matches!(
        mimetype,
        "image/png" | "image/jpeg" | "image/gif" | "image/svg+xml" | "image/webp"
    )
}

/// A picture's `image(…)` call (code form, no `#`) under referenced
/// images, registering its file; `None` for the placeholder.
fn picture_body(
    ctx: &mut Ctx,
    image: Option<&crate::document::PictureImage>,
    alt: Option<&str>,
) -> Option<String> {
    let image = image.filter(|i| ctx.referenced && !i.data.is_empty())?;
    if !typst_decodes(&image.mimetype) {
        return None;
    }
    let path = format!(
        "{}/image_{:06}.{}",
        ctx.artifacts_dir,
        ctx.pic_index,
        crate::markdown::ext_for(&image.mimetype)
    );
    ctx.pic_index += 1;
    ctx.artifacts.push((path.clone(), image.data.clone()));
    let mut call = format!("image({}", string_lit(&path));
    // The displayed size (inches, #834), when the format records one.
    if let Some([w, _]) = image.display_size.filter(|[w, h]| *w > 0.0 && *h > 0.0) {
        call.push_str(&format!(", width: {:.2}in", w));
    }
    if let Some(alt) = alt.map(str::trim).filter(|a| !a.is_empty()) {
        call.push_str(&format!(", alt: {}", string_lit(alt)));
    }
    call.push(')');
    Some(call)
}

/// `#figure(body, caption: […])`, or the bare `#image(…)` / placeholder
/// without a caption.
fn figure(body: Option<String>, caption: Option<&str>) -> String {
    let caption = caption.map(inline_cell).filter(|c| !c.trim().is_empty());
    match (body, caption) {
        (Some(b), Some(c)) => format!("#figure(\n  {b},\n  caption: [{c}],\n)"),
        (Some(b), None) => format!("#{b}"),
        (None, Some(c)) => format!("#figure(\n  [{IMAGE_PLACEHOLDER}],\n  caption: [{c}],\n)"),
        (None, None) => IMAGE_PLACEHOLDER.to_string(),
    }
}

/// One cell's content: a rich cell's blocks rendered as markup, else the
/// flat text.
fn cell_content(ctx: &mut Ctx, t: &Table, anchor: (usize, usize), flat: &str) -> String {
    let blocks = t
        .cell_blocks
        .as_ref()
        .and_then(|b| b.get(anchor.0))
        .and_then(|row| row.get(anchor.1))
        .filter(|b| !b.is_empty());
    let content = match blocks {
        Some(blocks) => {
            // A cell counts its own lists.
            let outer = std::mem::replace(&mut ctx.next_number, 1);
            let content = crate::link_targets::nested(|| render_nodes(ctx, blocks, 0).join("\n\n"));
            ctx.next_number = outer;
            content
        }
        None => inline_cell(flat),
    };
    // #1629: the cell's link destinations — on a line of their own, for the
    // cell may open with a list.
    let marks = crate::link_targets::inside('C', t.anchors_in(anchor.0, anchor.1));
    marks + &content
}

/// `#table(columns: N, …)`: first-class cells at their anchors (spans as
/// `table.cell(colspan:, rowspan:)`, positions no cell covers as `[]`),
/// else the padded row grid; leading all-header rows go in `table.header`.
fn render_table(ctx: &mut Ctx, t: &Table) -> String {
    let num_rows = t.rows.len();
    let num_cols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut rows: Vec<Vec<String>> = vec![Vec::new(); num_rows];
    let mut header_rows = 0usize;
    // A table with spans but no first-class cells — a spreadsheet's merged
    // range, which `rows` repeats over every position it covers — places
    // the cells its structure overlay derives (#1578): a merged block
    // written once per covered position was 280 cells for one paragraph,
    // and a PDF laid out from it thousands of pages.
    let derived: Vec<TableCell>;
    let cells = match t.cells.as_ref().filter(|c| !c.is_empty()) {
        Some(cells) => Some(cells),
        None if t.structure.as_ref().is_some_and(|s| {
            s.col_continuation.iter().flatten().any(|&b| b)
                || s.row_continuation.iter().flatten().any(|&b| b)
        }) =>
        {
            derived = t.derive_cells();
            Some(&derived)
        }
        None => None,
    };
    match cells {
        Some(cells) => {
            // Each cell placed at its anchor with its span clamped to the
            // grid; a cell overlapping one placed before it keeps only its
            // anchor (or is dropped when that is taken too) — Typst rejects
            // overlapping spans.
            struct Placed {
                k: usize,
                rs: usize,
                cs: usize,
            }
            let mut owner = vec![vec![None::<usize>; num_cols]; num_rows];
            let mut placed: Vec<Placed> = Vec::new();
            for (k, c) in cells.iter().enumerate() {
                let (r0, c0) = (c.start_row, c.start_col);
                if r0 >= num_rows || c0 >= num_cols || owner[r0][c0].is_some() {
                    continue;
                }
                let mut rs = c.row_span.max(1).min(num_rows - r0);
                let mut cs = c.col_span.max(1).min(num_cols - c0);
                let free = (r0..r0 + rs).all(|r| (c0..c0 + cs).all(|q| owner[r][q].is_none()));
                if !free {
                    (rs, cs) = (1, 1);
                }
                for row in owner.iter_mut().skip(r0).take(rs) {
                    for slot in row.iter_mut().skip(c0).take(cs) {
                        *slot = Some(placed.len());
                    }
                }
                placed.push(Placed { k, rs, cs });
            }
            // The header: the longest run of leading rows wholly covered by
            // column-header cells that do not span past it (and leaving a
            // body under it).
            for h in 1..num_rows {
                // A blank cell on a header row — the corner over a column
                // of row labels, which docling leaves unflagged — does not
                // take the row out of the header.
                let rows_ok = (0..h).all(|r| {
                    let mut flagged = false;
                    (0..num_cols).all(|c| {
                        owner[r][c].is_some_and(|p| {
                            let cell = &cells[placed[p].k];
                            flagged |= cell.column_header;
                            (cell.column_header || cell.text.trim().is_empty())
                                && cell.start_row + placed[p].rs <= h
                        })
                    }) && flagged
                });
                if !rows_ok {
                    break;
                }
                header_rows = h;
            }
            // Row-major at the anchors: Typst's auto-placement skips the
            // positions a span covers, and a position no cell covers is an
            // empty cell.
            for (r, owned) in owner.iter().enumerate() {
                for (c, slot) in owned.iter().enumerate() {
                    match *slot {
                        Some(p) => {
                            let Placed { k, rs, cs } = placed[p];
                            let cell = &cells[k];
                            if cell.start_row != r || cell.start_col != c {
                                continue;
                            }
                            let content = cell_content(ctx, t, (r, c), &cell.text);
                            rows[r].push(if cs > 1 || rs > 1 {
                                let mut args = Vec::new();
                                if cs > 1 {
                                    args.push(format!("colspan: {cs}"));
                                }
                                if rs > 1 {
                                    args.push(format!("rowspan: {rs}"));
                                }
                                format!("table.cell({})[{content}]", args.join(", "))
                            } else {
                                format!("[{content}]")
                            });
                        }
                        None => rows[r].push("[]".to_string()),
                    }
                }
            }
        }
        None => {
            for (r, row) in t.rows.iter().enumerate() {
                for c in 0..num_cols {
                    let flat = row.get(c).map(String::as_str).unwrap_or("");
                    let content = cell_content(ctx, t, (r, c), flat);
                    rows[r].push(format!("[{content}]"));
                }
            }
            // The default structure: row 0 is the header (Markdown's
            // reading), when there is a body under it.
            // Per-cell `column_header` flags (a docling JSON's, a chart's)
            // supersede the per-row ones.
            let declared = t.structure.as_ref().map(|s| {
                if s.col_header.is_empty() {
                    s.header_row.iter().take_while(|h| **h).count()
                } else {
                    t.column_header_row_count()
                }
            });
            header_rows = match declared {
                Some(h) => h.min(num_rows),
                None => usize::from(num_rows > 1),
            };
            if header_rows == num_rows {
                header_rows = 0;
            }
        }
    }
    let caption = t
        .caption
        .as_deref()
        .map(inline_cell)
        .filter(|c| !c.trim().is_empty());
    let notes: Vec<String> = t
        .footnotes
        .iter()
        .map(|n| inline_md(n))
        .filter(|n| !n.trim().is_empty())
        .collect();
    if num_cols == 0 {
        let mut out: Vec<String> = caption.into_iter().collect();
        out.extend(notes);
        return out.join("\n\n");
    }
    // A header repeats on every page its table reaches, and a label may stand
    // in a document once: a header cell's destinations go ahead of the table
    // (#1629).
    let mut ahead = String::new();
    for (r, row) in rows.iter_mut().enumerate().take(header_rows) {
        for (_, _, id) in t.cell_anchors.iter().filter(|a| a.0 == r) {
            let mark = crate::link_targets::inside('C', [id]);
            if mark.is_empty() {
                continue;
            }
            for cell in row.iter_mut() {
                *cell = cell.replace(&mark, "");
            }
            ahead.push_str(&mark);
        }
    }
    let mut lines = vec![format!("table(\n  columns: {num_cols},")];
    if header_rows > 0 {
        lines.push("  table.header(".to_string());
        for row in &rows[..header_rows] {
            if !row.is_empty() {
                lines.push(format!("    {},", row.join(", ")));
            }
        }
        lines.push("  ),".to_string());
    }
    for row in &rows[header_rows..] {
        if !row.is_empty() {
            lines.push(format!("  {},", row.join(", ")));
        }
    }
    lines.push(")".to_string());
    let table = lines.join("\n");
    let block = match caption {
        Some(c) => {
            let indented = table.replace('\n', "\n  ");
            format!("{ahead}#figure(\n  {indented},\n  caption: [{c}],\n)")
        }
        None => format!("{ahead}#{table}"),
    };
    let mut out = vec![block];
    out.extend(notes);
    out.join("\n\n")
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

fn level_of(node: &Node) -> u8 {
    match node {
        Node::ListItem { level, .. } => *level,
        _ => 0,
    }
}

/// Split a run of list items into sibling lists at the base level, at the
/// backend's `first_in_list` boundaries (as the Markdown / LaTeX exports).
fn sibling_lists(run: &[Node]) -> Vec<&[Node]> {
    let base = level_of(&run[0]);
    let mut groups = Vec::new();
    let mut seg = 0;
    for k in 0..run.len() {
        let Node::ListItem {
            first_in_list,
            level,
            ..
        } = &run[k]
        else {
            continue;
        };
        if *level != base {
            continue;
        }
        if k > seg && *first_in_list {
            groups.push(&run[seg..k]);
            seg = k;
        }
    }
    groups.push(&run[seg..]);
    groups
}

/// One item of a list as it is written.
struct ListEntry {
    /// The marker of a numbered item — empty when the document gives none
    /// that can be relied on — or `None` for a bullet.
    marker: Option<String>,
    /// The item's text and nested lists, continuation lines not indented.
    body: String,
}

/// One list, indented by `depth` steps of two spaces: `- item` lines and
/// numbered runs ([`write_numbered`]); deeper successors nest one step
/// further, an item's continuation lines are indented under its text.
/// `next` is the number Typst would give a `+` item written here, and is
/// left at the one after the list: a blank line does not end a Typst list,
/// so two numbered lists in a row are one to it.
fn render_list(items: &[Node], depth: usize, next: &mut u64) -> String {
    let base = level_of(&items[0]);
    let pad = "  ".repeat(depth);
    let mut entries: Vec<ListEntry> = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let Node::ListItem {
            text,
            dclx,
            layer,
            ordered,
            number,
            marker,
            anchors,
            ..
        } = &items[i]
        else {
            i += 1;
            continue;
        };
        if level_of(&items[i]) > base {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < items.len() && level_of(&items[j]) > base {
            j += 1;
        }
        if layer.is_none() {
            // As the DocLang override has it: a docx multilevel item is
            // `- 1.1. Sub one` in Markdown, but numbered `1.1.` in the model.
            let is_numbered = dclx.as_ref().map_or(*ordered, |d| d.ordered);
            let shown = dclx
                .as_ref()
                .and_then(|d| d.marker.as_deref())
                .or(marker.as_deref())
                .map(str::trim)
                .filter(|m| !m.is_empty());
            let marker = is_numbered.then(|| match shown {
                Some(m) => m.to_string(),
                None if *ordered => format!("{number}."),
                None => String::new(),
            });
            let text = dclx
                .as_ref()
                .filter(|d| !d.text.is_empty())
                .map_or(text.as_str(), |d| d.text.as_str());
            // #1629: the item's link destinations, in front of its text.
            let mut body = crate::link_targets::inside('B', anchors);
            body.push_str(&inline_md(text));
            let nested: Vec<Node> = items[i + 1..j]
                .iter()
                .filter(|n| matches!(n, Node::ListItem { .. }))
                .cloned()
                .collect();
            if !nested.is_empty() {
                let mut next = 1;
                for group in sibling_lists(&nested) {
                    let text = render_list(group, 0, &mut next);
                    if !text.is_empty() {
                        body.push('\n');
                        body.push_str(&text);
                    }
                }
            }
            entries.push(ListEntry { marker, body });
        }
        i = j;
    }
    let mut lines: Vec<String> = Vec::new();
    for run in entries.chunk_by(|a, b| a.marker.is_some() == b.marker.is_some()) {
        if run[0].marker.is_some() {
            write_numbered(run, next, &mut lines);
        } else {
            *next = 1;
            lines.extend(run.iter().map(|e| list_line("-", &e.body)));
        }
    }
    indent_lines(&lines.join("\n"), &pad)
}

/// `marker body`, the body's further lines indented under it.
fn list_line(marker: &str, body: &str) -> String {
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let mut line = format!("{marker} {first}").trim_end().to_string();
    if !rest.is_empty() {
        line.push('\n');
        line.push_str(&indent_lines(rest, "  "));
    }
    line
}

/// Numbered items in a row, each with the marker the document shows (#1538):
/// - `1.`, `2.` … as `+`, or as `N.` where Typst would count otherwise — the
///   first item of a list that restarts, or a number left out;
/// - any other marker through `#enum`: a numbering pattern where one prints
///   exactly these markers, else a function that looks them up.
fn write_numbered(run: &[ListEntry], next: &mut u64, lines: &mut Vec<String>) {
    let markers: Vec<&str> = run
        .iter()
        .map(|e| e.marker.as_deref().unwrap_or(""))
        .collect();
    let plain: Option<Vec<Option<u64>>> = markers
        .iter()
        .map(|m| match *m {
            "" => Some(None),
            m => plain_number(m).map(Some),
        })
        .collect();
    if let Some(numbers) = plain {
        for (entry, number) in run.iter().zip(numbers) {
            let line = match number.filter(|n| n != next) {
                Some(n) => {
                    *next = n;
                    list_line(&format!("{n}."), &entry.body)
                }
                None => list_line("+", &entry.body),
            };
            lines.push(line);
            *next += 1;
        }
        return;
    }
    *next = 1;
    lines.push("#enum(".into());
    match numbering_pattern(&markers) {
        Some((pattern, start)) => {
            lines.push(format!("  numbering: {},", string_lit(&pattern)));
            if start != 1 {
                lines.push(format!("  start: {start},"));
            }
        }
        None => {
            let mut shown: Vec<String> = markers.iter().map(|m| string_lit(m)).collect();
            if shown.len() == 1 {
                // The trailing comma makes it an array.
                shown[0].push(',');
            }
            lines.push(format!(
                "  numbering: n => ({}).at(n - 1),",
                shown.join(", ")
            ));
        }
    }
    for entry in run {
        lines.push(format!("  [{}],", indent_lines(&entry.body, "  ").trim()));
    }
    lines.push(")".into());
}

/// The number of a `12.` marker — what Typst's default numbering prints for
/// it, so none with a leading zero.
fn plain_number(marker: &str) -> Option<u64> {
    let digits = marker.strip_suffix('.')?;
    let canonical = (1..=9).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'));
    canonical.then(|| digits.parse().ok()).flatten()
}

/// The Typst numbering pattern and first number that print exactly
/// `markers`: one counter (`1`, `a`, `A`, `i`, `I`) going up by one between
/// ASCII punctuation, `(a)`. Other text stays out of a pattern, whose every
/// letter and `*` may be a counter (`Step 1:` is safe, `Article 1.` is not).
fn numbering_pattern(markers: &[&str]) -> Option<(String, u64)> {
    let first = markers.first()?;
    let begin = first.find(|c: char| c.is_ascii_alphanumeric())?;
    let end = first.rfind(|c: char| c.is_ascii_alphanumeric())? + 1;
    let (prefix, rest) = first.split_at_checked(begin)?;
    let (counter, suffix) = rest.split_at_checked(end - begin)?;
    let fixed = |s: &str| {
        s.bytes()
            .all(|b| b == b' ' || (b.is_ascii_punctuation() && b != b'*'))
    };
    if !fixed(prefix) || !fixed(suffix) {
        return None;
    }
    ['1', 'a', 'A', 'i', 'I'].into_iter().find_map(|kind| {
        let start = counter_value(kind, counter)?;
        let matches = markers.iter().zip(start..).all(|(m, n)| {
            counter_text(kind, n).is_some_and(|c| **m == format!("{prefix}{c}{suffix}"))
        });
        matches.then(|| (format!("{prefix}{kind}{suffix}"), start))
    })
}

/// The number the counter `kind` prints as `text`.
fn counter_value(kind: char, text: &str) -> Option<u64> {
    match kind {
        '1' => text.parse().ok(),
        // Roman numerals past this are too long to be told from a word.
        _ => (1..=100).find(|&n| counter_text(kind, n).as_deref() == Some(text)),
    }
}

/// The number `n` as Typst's counter symbol `kind` prints it. Letters end
/// at `z`: Word goes on with `bb`, Typst with `ab`.
fn counter_text(kind: char, n: u64) -> Option<String> {
    let lower = match kind.to_ascii_lowercase() {
        '1' => return Some(n.to_string()),
        'a' => {
            char::from(b'a' + u8::try_from(n.checked_sub(1)?).ok().filter(|k| *k < 26)?).to_string()
        }
        _ => {
            let mut left = n;
            let mut out = String::new();
            for (value, digits) in [
                (100, "c"),
                (90, "xc"),
                (50, "l"),
                (40, "xl"),
                (10, "x"),
                (9, "ix"),
                (5, "v"),
                (4, "iv"),
                (1, "i"),
            ] {
                while left >= value {
                    out.push_str(digits);
                    left -= value;
                }
            }
            out
        }
    };
    Some(if kind.is_ascii_uppercase() {
        lower.to_ascii_uppercase()
    } else {
        lower
    })
}

/// `text` with every line but the empty ones behind `pad`.
fn indent_lines(text: &str, pad: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// LaTeX math → Typst math
// ---------------------------------------------------------------------------

/// Translate a LaTeX math source into Typst math, or `None` when it uses a
/// construct outside the supported subset (unknown macros and
/// environments, a row environment inside a larger formula, malformed
/// input) — the caller then keeps the LaTeX verbatim. Literal delimiters
/// are backslash-escaped so they never group, letters are spaced apart
/// (Typst reads `ab` as one identifier), symbols are written as their
/// Unicode characters (stable across Typst versions, unlike the symbol
/// names).
///
/// #1273: `\left…\right` pairs become Typst's scaling `lr(…)`; `cases`
/// becomes `cases(…)`, the matrices `mat(…)` with their delimiter, an
/// `array` a delimiter-less `mat` with its `|` / `\hline` rules as `augment`; `aligned`, `align(*)`, `split` (rows `\`, alignment
/// points `&`) and `gather(*)`, `gathered` (rows) are translated when they
/// are the whole formula — Typst's `&` / `\` only align at an equation's
/// top level. Each cell is translated on its own; a cell outside the
/// subset, another column type or a rule on the outer edge
/// sends the whole formula back to LaTeX rather than losing the layout.
pub fn latex_to_typst_math(latex: &str) -> Option<String> {
    translate_math(latex).map(|m| m.text)
}

/// A translated formula; `multiline` when it has Typst line breaks.
struct TypstMath {
    text: String,
    multiline: bool,
}

/// The environments laid out as an equation's rows: `true` = `&` columns.
fn row_environment(name: &str) -> Option<bool> {
    match name {
        "aligned" | "align" | "align*" | "split" => Some(true),
        "gather" | "gather*" | "gathered" => Some(false),
        _ => None,
    }
}

fn translate_math(latex: &str) -> Option<TypstMath> {
    let chars: Vec<char> = latex.trim().chars().collect();
    // A formula that is one environment from end to end.
    if let Some((name, body_start, body_end, end)) = whole_environment(&chars) {
        if end == chars.len() {
            let body: String = chars[body_start..body_end].iter().collect();
            if matches!(name.as_str(), "equation" | "equation*") {
                return translate_math(&body);
            }
            if let Some(columns) = row_environment(&name) {
                let body = skip_position_arg(&body);
                let (rows, hlines) = split_rows(body)?;
                if !hlines.is_empty() {
                    return None;
                }
                let mut lines = Vec::with_capacity(rows.len());
                for row in &rows {
                    if !columns && row.len() > 1 {
                        return None;
                    }
                    let cells = row
                        .iter()
                        .map(|c| math_cell(c))
                        .collect::<Option<Vec<_>>>()?;
                    lines.push(cells.join(" & ").trim().to_string());
                }
                let text = lines.join(" \\ ").trim().to_string();
                return (!text.is_empty()).then_some(TypstMath {
                    text,
                    multiline: rows.len() > 1,
                });
            }
        }
    }
    let mut p = MathParser { chars, pos: 0 };
    let out = p.seq(false)?;
    if p.pos != p.chars.len() {
        return None;
    }
    let text = out.trim().to_string();
    (!text.is_empty()).then_some(TypstMath {
        text,
        multiline: false,
    })
}

/// `\begin{name}…\end{name}` at the start of `chars`: the name, the body's
/// bounds and the index after `\end{name}`.
fn whole_environment(chars: &[char]) -> Option<(String, usize, usize, usize)> {
    let mut p = MathParser {
        chars: chars.to_vec(),
        pos: 0,
    };
    if p.peek()? != '\\' {
        return None;
    }
    p.pos += 1;
    if p.command()? != "begin" {
        return None;
    }
    let name = p.text_argument()?;
    let (body_end, end) = environment_end(chars, p.pos, &name)?;
    Some((name, p.pos, body_end, end))
}

/// The `\end{name}` closing an environment whose body starts at `from`:
/// its index and the index after it (nested same-name pairs skipped).
fn environment_end(chars: &[char], from: usize, name: &str) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut k = from;
    while k < chars.len() {
        if chars[k] != '\\' {
            k += 1;
            continue;
        }
        let start = k;
        k += 1;
        let cmd_start = k;
        while k < chars.len() && chars[k].is_ascii_alphabetic() {
            k += 1;
        }
        if k == cmd_start {
            k += 1;
            continue;
        }
        let cmd: String = chars[cmd_start..k].iter().collect();
        if cmd != "begin" && cmd != "end" {
            continue;
        }
        let mut j = k;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        if chars.get(j) != Some(&'{') {
            continue;
        }
        let close = chars[j..].iter().position(|&c| c == '}')? + j;
        let arg: String = chars[j + 1..close].iter().collect();
        if arg == name {
            if cmd == "begin" {
                depth += 1;
            } else if depth == 0 {
                return Some((start, close + 1));
            } else {
                depth -= 1;
            }
        }
        k = close + 1;
    }
    None
}

/// `aligned` / `gathered` take an optional vertical position (`[t]`).
fn skip_position_arg(body: &str) -> &str {
    let t = body.trim_start();
    if let Some(rest) = t.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            if rest[..close].chars().all(|c| matches!(c, 't' | 'b' | 'c')) {
                return &rest[close + 1..];
            }
        }
    }
    body
}

/// An environment body's rows (split at top-level `\\`, an optional
/// `[spacing]` after one dropped) and cells (at top-level unescaped `&`),
/// and the `\hline` rules as the number of rows above each. A trailing
/// empty row (a final `\\`) is dropped. `None` for a rule that is not on a
/// line of its own or a rule command outside the subset.
fn split_rows(body: &str) -> Option<(Vec<Vec<String>>, Vec<usize>)> {
    let chars: Vec<char> = body.chars().collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut hlines = Vec::new();
    let (mut braces, mut envs) = (0usize, 0usize);
    let mut k = 0;
    while k < chars.len() {
        let c = chars[k];
        let top = braces == 0 && envs == 0;
        match c {
            '{' => braces += 1,
            '}' => braces = braces.checked_sub(1)?,
            '&' if top => {
                row.push(std::mem::take(&mut cell));
                k += 1;
                continue;
            }
            '\\' => {
                let next = chars.get(k + 1).copied();
                if next == Some('\\') && top {
                    row.push(std::mem::take(&mut cell));
                    rows.push(std::mem::take(&mut row));
                    k += 2;
                    let mut j = k;
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    if chars.get(j) == Some(&'[') {
                        k = chars[j..].iter().position(|&c| c == ']')? + j + 1;
                    }
                    continue;
                }
                if next.is_some_and(|n| n.is_ascii_alphabetic()) {
                    let mut j = k + 1;
                    while j < chars.len() && chars[j].is_ascii_alphabetic() {
                        j += 1;
                    }
                    let cmd: String = chars[k + 1..j].iter().collect();
                    match cmd.as_str() {
                        "begin" => envs += 1,
                        "end" => envs = envs.checked_sub(1)?,
                        "hline" if top => {
                            if !row.is_empty() || !cell.trim().is_empty() {
                                return None;
                            }
                            hlines.push(rows.len());
                            k = j;
                            continue;
                        }
                        "cline" | "hdashline" | "toprule" | "midrule" | "bottomrule" => {
                            return None
                        }
                        _ => {}
                    }
                    cell.extend(&chars[k..j]);
                    k = j;
                    continue;
                }
                // `\&`, `\{`, `\\` inside a group: copied whole.
                cell.push(c);
                if let Some(n) = next {
                    cell.push(n);
                }
                k += 2;
                continue;
            }
            _ => {}
        }
        cell.push(c);
        k += 1;
    }
    if braces != 0 || envs != 0 {
        return None;
    }
    row.push(cell);
    if !(row.len() == 1 && row[0].trim().is_empty()) {
        rows.push(row);
    }
    // A rule after the last row (a final `\\` then `\hline`) sits below it.
    Some((rows, hlines))
}

/// One cell's Typst math: empty for an empty cell, `None` outside the
/// subset (a row environment included — cells have no rows of their own).
fn math_cell(latex: &str) -> Option<String> {
    let chars: Vec<char> = latex.trim().chars().collect();
    let mut p = MathParser { chars, pos: 0 };
    let out = p.seq(false)?;
    (p.pos == p.chars.len()).then(|| out.trim().to_string())
}

/// A translated fragment made safe as one argument of a Typst call: a
/// top-level `,` / `;` (outside a call's parentheses and string literals)
/// would split the arguments, so it is backslash-escaped — the literal
/// character, as in the source.
fn call_arg(math: &str) -> String {
    let mut out = String::with_capacity(math.len());
    let mut depth = 0i32;
    let mut chars = math.chars();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some(n) = chars.next() {
                    out.push(n);
                }
                continue;
            }
            '"' => in_str = !in_str,
            '(' if !in_str => depth += 1,
            ')' if !in_str => depth -= 1,
            ',' | ';' if !in_str && depth == 0 => out.push('\\'),
            _ => {}
        }
        out.push(c);
    }
    out
}

/// A matrix-like call's rows: cells `, `, rows `; `, short rows padded with
/// empty cells (Typst wants a rectangle), an empty cell as `""`. `aligns`:
/// the columns' `l` / `c` / `r` when an alignment point has to say it.
fn mat_rows(rows: &[Vec<String>], aligns: &[char]) -> Option<String> {
    let width = rows.iter().map(Vec::len).max()?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells = Vec::with_capacity(width);
        for i in 0..width {
            let cell = match row.get(i) {
                Some(c) => math_cell(c)?,
                None => String::new(),
            };
            cells.push(match aligns.get(i) {
                _ if cell.is_empty() => "\"\"".to_string(),
                Some('l') => format!("& {}", call_arg(&cell)),
                Some('r') => format!("{} &", call_arg(&cell)),
                _ => call_arg(&cell),
            });
        }
        out.push(cells.join(", "));
    }
    Some(out.join("; "))
}

/// The Typst spelling of a `\left` / `\right` delimiter (`.` = none),
/// escaped like [`MathParser::atom`]'s literal delimiters.
fn lr_delimiter(p: &mut MathParser) -> Option<&'static str> {
    p.skip_ws();
    let c = p.peek()?;
    p.pos += 1;
    Some(match c {
        '.' => "",
        '(' => "\\(",
        ')' => "\\)",
        '[' => "\\[",
        ']' => "\\]",
        '|' => "|",
        '/' => "\\/",
        '<' => "⟨",
        '>' => "⟩",
        '\\' => match p.command()?.as_str() {
            "{" | "lbrace" => "\\{",
            "}" | "rbrace" => "\\}",
            "lbrack" => "\\[",
            "rbrack" => "\\]",
            "|" | "Vert" | "lVert" | "rVert" => "‖",
            "vert" | "lvert" | "rvert" => "|",
            "langle" => "⟨",
            "rangle" => "⟩",
            "lfloor" => "⌊",
            "rfloor" => "⌋",
            "lceil" => "⌈",
            "rceil" => "⌉",
            "uparrow" => "↑",
            "downarrow" => "↓",
            _ => return None,
        },
        _ => return None,
    })
}

/// A font call around a run of math: what opens and closes it.
type Font = (&'static str, &'static str);

/// The old font switches (`{\rm x}`), which set everything after them in
/// their group. TeX's `\bf` is upright bold.
fn font_switch(name: &str) -> Option<Font> {
    Some(match name {
        "rm" => ("upright(", ")"),
        "bf" => ("bold(upright(", "))"),
        "it" | "mit" => ("italic(", ")"),
        "sf" => ("sans(", ")"),
        "tt" => ("mono(", ")"),
        "cal" => ("cal(", ")"),
        _ => return None,
    })
}

/// A [`font_switch`] in `latex` outside its `{…}` groups.
fn has_font_switch(latex: &str) -> bool {
    let mut p = MathParser {
        chars: latex.chars().collect(),
        pos: 0,
    };
    let mut depth = 0usize;
    while let Some(c) = p.peek() {
        if depth == 0 && p.font_switch().is_some() {
            return true;
        }
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '\\' => p.pos += 1,
            _ => {}
        }
        p.pos += 1;
    }
    false
}

struct MathParser {
    chars: Vec<char>,
    pos: usize,
}

const MATH_FUNCS: &[&str] = &[
    "sin", "cos", "tan", "cot", "sec", "csc", "sinh", "cosh", "tanh", "coth", "arcsin", "arccos",
    "arctan", "log", "ln", "lg", "exp", "lim", "liminf", "limsup", "max", "min", "sup", "inf",
    "det", "dim", "ker", "deg", "gcd", "arg", "Pr",
];

fn math_symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "cdot" => "⋅",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "neq" | "ne" => "≠",
        "ll" => "≪",
        "gg" => "≫",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        // Reaction arrows (#1377: chemistry in Markdown math).
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "Longrightarrow" => "⟹",
        "Longleftarrow" => "⟸",
        "Longleftrightarrow" => "⟺",
        "rightleftharpoons" => "⇌",
        "leftrightharpoons" => "⇋",
        "rightleftarrows" => "⇄",
        "leftrightarrows" => "⇆",
        "rightharpoonup" => "⇀",
        "rightharpoondown" => "⇁",
        "leftharpoonup" => "↼",
        "leftharpoondown" => "↽",
        "nearrow" => "↗",
        "searrow" => "↘",
        "ominus" => "⊖",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "prime" => "′",
        "perp" => "⊥",
        "parallel" => "∥",
        "angle" => "∠",
        "mid" | "vert" => "|",
        "Vert" => "‖",
        _ => return None,
    })
}

/// A plain delimiter pair's kind: `( )`, `[ ]`, `\{ \}`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delim {
    Paren,
    Bracket,
    Brace,
}

impl Delim {
    /// The Typst spellings of the pair, escaped like a literal delimiter.
    fn typst(self) -> (&'static str, &'static str) {
        match self {
            Delim::Paren => ("\\(", "\\)"),
            Delim::Bracket => ("\\[", "\\]"),
            Delim::Brace => ("\\{", "\\}"),
        }
    }
}

impl MathParser {
    /// #1345: a plain delimiter pair — `(…)`, `[…]`, `\{…\}`, the opener
    /// just read — around its matching closer becomes Typst's scaling
    /// `lr(…)`, as `\left…\right` does (#1273). TeX never stretches a plain
    /// delimiter, but Typst does stretch a matched pair, and only an escaped
    /// glyph keeps it small — so `(\frac{-12}{65})` printed small
    /// parentheses next to a full-height fraction. `None` (the opener stays
    /// an escaped literal) when the closer is not found at this group level
    /// before a `}` closing the group, an alignment `&` or a row break
    /// `\\`, when the pairs interleave (`[a, b)`), or when the body is
    /// empty or outside the subset. A `\left`/`\right`/`\big…` delimiter is
    /// part of its own command, never one end of a plain pair.
    fn delimited(&mut self, kind: Delim) -> Option<String> {
        let (close_at, close_len) = self.plain_closer(kind)?;
        let body: String = self.chars[self.pos..close_at].iter().collect();
        // Plain delimiters are no group: a font switch between them holds
        // after the closer too, so it is left to the sequence.
        if has_font_switch(&body) {
            return None;
        }
        let body = math_cell(&body)?;
        if body.is_empty() {
            return None;
        }
        self.pos = close_at + close_len;
        let (open, close) = kind.typst();
        Some(format!("lr({open} {} {close})", call_arg(&body)))
    }

    /// The index and length of the closer matching the plain opener just
    /// read (see [`Self::delimited`]).
    fn plain_closer(&self, kind: Delim) -> Option<(usize, usize)> {
        let chars = &self.chars;
        let mut stack: Vec<Delim> = Vec::new();
        let mut braces = 0usize;
        let mut k = self.pos;
        // Close `d` at `k` (`len` chars): the pair's end, a nested pair's,
        // or a mismatch.
        let close = |stack: &mut Vec<Delim>, d: Delim, k: usize, len: usize| match stack.last() {
            None if d == kind => Some(Some((k, len))),
            Some(&top) if top == d => {
                stack.pop();
                Some(None)
            }
            _ => None,
        };
        while k < chars.len() {
            let c = chars[k];
            if c == '\\' {
                let start = k + 1;
                let mut e = start;
                while e < chars.len() && chars[e].is_ascii_alphabetic() {
                    e += 1;
                }
                if e == start {
                    e = (start + 1).min(chars.len());
                }
                let name: String = chars[start..e].iter().collect();
                k = e;
                match name.as_str() {
                    "\\" | "cr" if braces == 0 => return None,
                    "{" | "lbrace" if braces == 0 => stack.push(Delim::Brace),
                    "}" | "rbrace" if braces == 0 => {
                        if let Some(found) =
                            close(&mut stack, Delim::Brace, start - 1, e - start + 1)?
                        {
                            return Some(found);
                        }
                    }
                    // The delimiter after these belongs to the command.
                    "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
                    | "Bigl" | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" => {
                        while k < chars.len() && chars[k].is_whitespace() {
                            k += 1;
                        }
                        if chars.get(k) == Some(&'\\') {
                            k += 1;
                            let s = k;
                            while k < chars.len() && chars[k].is_ascii_alphabetic() {
                                k += 1;
                            }
                            if k == s {
                                k += 1;
                            }
                        } else {
                            k += 1;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match c {
                '{' => braces += 1,
                '}' if braces == 0 => return None,
                '}' => braces -= 1,
                '&' if braces == 0 => return None,
                '(' if braces == 0 => stack.push(Delim::Paren),
                '[' if braces == 0 => stack.push(Delim::Bracket),
                ')' | ']' if braces == 0 => {
                    let d = if c == ')' {
                        Delim::Paren
                    } else {
                        Delim::Bracket
                    };
                    if let Some(found) = close(&mut stack, d, k, 1)? {
                        return Some(found);
                    }
                }
                _ => {}
            }
            k += 1;
        }
        None
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    /// A command name after `\`: a letter run, or one non-letter.
    fn command(&mut self) -> Option<String> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        if self.pos == start {
            let c = self.peek()?;
            self.pos += 1;
            return Some(c.to_string());
        }
        Some(self.chars[start..self.pos].iter().collect())
    }

    /// Tokens up to the end, or to the `}` closing a group when `group`. A
    /// font switch (`\rm`, `\bf`, …) sets what follows it up to there, or up
    /// to the next switch (#1531).
    fn seq(&mut self, group: bool) -> Option<String> {
        let mut done = String::new();
        let mut font = None;
        loop {
            let (run, next) = self.run(group)?;
            match font {
                Some((open, close)) if !run.trim().is_empty() => {
                    done.push_str(&format!("{open}{}{close} ", call_arg(run.trim())));
                }
                Some(_) => {}
                None => done.push_str(&run),
            }
            if next.is_none() {
                return Some(done);
            }
            font = next;
        }
    }

    /// The font switch at the cursor, read: `\rm`, `\bf`, …
    fn font_switch(&mut self) -> Option<Font> {
        if self.peek() != Some('\\') {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        let font = self.command().and_then(|name| font_switch(&name));
        if font.is_none() {
            self.pos = start;
        }
        font
    }

    /// [`Self::seq`]'s tokens in one font, and the switch that ended them.
    fn run(&mut self, group: bool) -> Option<(String, Option<Font>)> {
        let mut out = String::new();
        loop {
            self.skip_ws();
            if let Some(font) = self.font_switch() {
                return Some((out, Some(font)));
            }
            match self.peek() {
                None if group => return None,
                None => return Some((out, None)),
                Some('}') if group => {
                    self.pos += 1;
                    return Some((out, None));
                }
                Some('}') => return None,
                Some('^' | '_') => {
                    let op = self.peek()?;
                    self.pos += 1;
                    let arg = self.argument()?;
                    if out.trim_end().is_empty() {
                        out.push_str("\"\"");
                    }
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push(op);
                    out.push('(');
                    out.push_str(&arg);
                    out.push_str(") ");
                }
                Some('\'') => {
                    self.pos += 1;
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push_str("' ");
                }
                Some(_) => {
                    let atom = self.atom()?;
                    if !atom.is_empty() {
                        out.push_str(&atom);
                        out.push(' ');
                    }
                }
            }
        }
    }

    /// A script's / macro's argument: a `{…}` group or one atom.
    fn argument(&mut self) -> Option<String> {
        self.skip_ws();
        match self.peek()? {
            '{' => {
                self.pos += 1;
                Some(self.seq(true)?.trim().to_string())
            }
            '}' | '^' | '_' => None,
            // TeX reads an unbraced argument as one token, so `\frac37` is
            // `\frac{3}{7}` and `x^23` is `x^{2}3` — never the digit run
            // `atom` reads in a sequence (#1255).
            c if c.is_ascii_digit() => {
                self.pos += 1;
                Some(c.to_string())
            }
            _ => Some(self.atom()?.trim().to_string()),
        }
    }

    /// A `{…}` argument's source, braces balanced, backslashes allowed —
    /// mhchem's `\ce{…}` / `\pu{…}`, which have a syntax of their own.
    fn raw_argument(&mut self) -> Option<String> {
        self.skip_ws();
        if self.peek()? != '{' {
            return None;
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    let text: String = self.chars[start..self.pos].iter().collect();
                    self.pos += 1;
                    return Some(text);
                }
                '}' => depth -= 1,
                // An escaped brace is no group edge.
                '\\' => self.pos += 1,
                _ => {}
            }
            self.pos += 1;
        }
        None
    }

    /// An optional `[…]` argument, converted as math: `Some(None)` when
    /// there is none, `None` when it is malformed.
    fn optional_argument(&mut self) -> Option<Option<String>> {
        self.skip_ws();
        if self.peek() != Some('[') {
            return Some(None);
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.checked_sub(1)?,
                ']' if depth == 0 => break,
                _ => {}
            }
            self.pos += 1;
        }
        self.peek()?;
        let raw: String = self.chars[start..self.pos].iter().collect();
        self.pos += 1;
        let math = latex_to_typst_math(&raw)?;
        if math.contains([',', ';']) {
            return None;
        }
        Some(Some(math))
    }

    /// A function call's argument: [`Self::argument`], refused when it
    /// holds a top-level `,` / `;` (they would split the call's arguments).
    fn call_argument(&mut self) -> Option<String> {
        let arg = self.argument()?;
        let mut depth = 0i32;
        let mut prev = ' ';
        for c in arg.chars() {
            match c {
                '(' if prev != '\\' => depth += 1,
                ')' if prev != '\\' => depth -= 1,
                ',' | ';' if depth == 0 && prev != '\\' => return None,
                _ => {}
            }
            prev = c;
        }
        (!arg.is_empty()).then_some(arg)
    }

    /// The text of a `{…}` argument read verbatim (`\text{…}`).
    fn text_argument(&mut self) -> Option<String> {
        self.skip_ws();
        if self.peek()? != '{' {
            return None;
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    let text: String = self.chars[start..self.pos].iter().collect();
                    self.pos += 1;
                    return Some(text);
                }
                '}' => depth -= 1,
                '\\' => return None,
                _ => {}
            }
            self.pos += 1;
        }
        None
    }

    /// The text of a `\text{…}`-like macro as a Typst string: TeX's escaped
    /// specials (`\_`, `\&`, `\{`, …) are the characters (#1531). `None` for
    /// any other command — a string has no math or formatting in it.
    fn text_string(&mut self) -> Option<String> {
        let raw = self.raw_argument()?;
        let mut text = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            text.push(match c {
                '\\' => match chars.next()? {
                    c @ ('_' | '&' | '%' | '$' | '#' | '{' | '}' | ' ') => c,
                    _ => return None,
                },
                c => c,
            });
        }
        Some(string_lit(&text))
    }

    fn atom(&mut self) -> Option<String> {
        let c = self.peek()?;
        self.pos += 1;
        Some(match c {
            // An empty group is TeX's empty base: `\to {}^{234}_{90}Th`
            // scripts the nothing after the arrow, not the arrow (#1377,
            // isotopes) — so it stays an atom, the empty string.
            '{' => {
                let group = self.seq(true)?.trim().to_string();
                if group.is_empty() {
                    "\"\"".to_string()
                } else {
                    group
                }
            }
            '\\' => return self.macro_atom(),
            c if c.is_ascii_digit() => {
                let start = self.pos - 1;
                while self.peek().is_some_and(|d| d.is_ascii_digit() || d == '.') {
                    self.pos += 1;
                }
                let mut num: String = self.chars[start..self.pos].iter().collect();
                // A trailing `.` is punctuation, not a decimal point.
                if num.ends_with('.') {
                    num.pop();
                    self.pos -= 1;
                }
                num
            }
            c if c.is_alphabetic() => c.to_string(),
            '+' | '-' | '=' | '<' | '>' | ',' | ';' | ':' | '!' | '|' | '?' | '.' => c.to_string(),
            '*' => "∗".to_string(),
            '(' | '[' => {
                let kind = if c == '(' {
                    Delim::Paren
                } else {
                    Delim::Bracket
                };
                match self.delimited(kind) {
                    Some(pair) => pair,
                    None => format!("\\{c}"),
                }
            }
            ')' | ']' | '/' => format!("\\{c}"),
            '~' => String::new(),
            c if !c.is_ascii() && !c.is_control() => c.to_string(),
            _ => return None,
        })
    }

    /// The index of the `\right` closing the `\left` just read (nested
    /// pairs skipped).
    fn matching_right(&self) -> Option<usize> {
        let mut depth = 0usize;
        let mut k = self.pos;
        while k < self.chars.len() {
            if self.chars[k] != '\\' {
                k += 1;
                continue;
            }
            let start = k;
            k += 1;
            let cmd_start = k;
            while k < self.chars.len() && self.chars[k].is_ascii_alphabetic() {
                k += 1;
            }
            if k == cmd_start {
                k += 1;
                continue;
            }
            match self.chars[cmd_start..k].iter().collect::<String>().as_str() {
                "left" => depth += 1,
                "right" if depth == 0 => return Some(start),
                "right" => depth -= 1,
                _ => {}
            }
        }
        None
    }

    /// An environment inside a formula, after `\begin`: `cases`, the
    /// matrices and `array` (#1273). Row environments are only translated
    /// as a whole formula ([`translate_math`]), so here they are `None`.
    fn environment(&mut self) -> Option<String> {
        let name = self.text_argument()?;
        let spec = if name == "array" {
            Some(self.text_argument()?)
        } else {
            None
        };
        let (body_end, end) = environment_end(&self.chars, self.pos, &name)?;
        let body: String = self.chars[self.pos..body_end].iter().collect();
        self.pos = end;
        let (rows, hlines) = split_rows(&body)?;
        if rows.is_empty() {
            return None;
        }
        let delim = match name.as_str() {
            "cases" | "rcases" => {
                let mut branches = Vec::with_capacity(rows.len());
                for row in &rows {
                    if row.len() > 2 {
                        return None;
                    }
                    let cells = row
                        .iter()
                        .map(|c| math_cell(c).map(|m| call_arg(&m)))
                        .collect::<Option<Vec<_>>>()?;
                    branches.push(cells.join(" & ").trim().to_string());
                }
                if !hlines.is_empty() || branches.iter().any(String::is_empty) {
                    return None;
                }
                let reverse = if name == "rcases" {
                    "reverse: #true, "
                } else {
                    ""
                };
                return Some(format!("cases({reverse}{})", branches.join(", ")));
            }
            "matrix" => "delim: #none, ",
            "pmatrix" => "",
            "bmatrix" => "delim: \"[\", ",
            "Bmatrix" => "delim: \"{\", ",
            "vmatrix" => "delim: \"|\", ",
            "Vmatrix" => "delim: \"‖\", ",
            "array" => {
                // `mat` has one alignment for all columns. Columns that
                // differ (#1531) are centred, and an alignment point in
                // every cell of an `l` or `r` one lines it up: the point's
                // left side is set flush right, its right side flush left.
                // `|` between columns and `\hline` between rows as `augment`
                // lines. A rule on the outer edge or another column type
                // has no `mat` spelling — keep the LaTeX.
                let spec = spec?;
                let mut aligns = Vec::new();
                let mut vlines = Vec::new();
                for c in spec.chars().filter(|c| !c.is_whitespace()) {
                    match c {
                        'l' | 'c' | 'r' => aligns.push(c),
                        '|' => vlines.push(aligns.len()),
                        _ => return None,
                    }
                }
                let cols = aligns.len();
                let width = rows.iter().map(Vec::len).max()?;
                if cols == 0
                    || width > cols
                    || vlines.iter().any(|&v| v == 0 || v >= cols)
                    || hlines.iter().any(|&h| h == 0 || h >= rows.len())
                {
                    return None;
                }
                let mut rows = rows;
                for row in &mut rows {
                    row.resize(cols, String::new());
                }
                let mixed = aligns.iter().any(|&a| a != aligns[0]);
                let align = match aligns[0] {
                    'l' if !mixed => "align: #left, ",
                    'r' if !mixed => "align: #right, ",
                    _ => "",
                };
                let list = |v: &[usize]| match v {
                    [one] => format!("({one},)"),
                    _ => format!(
                        "({})",
                        v.iter()
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                let mut augment = Vec::new();
                if !hlines.is_empty() {
                    augment.push(format!("hline: {}", list(&hlines)));
                }
                if !vlines.is_empty() {
                    augment.push(format!("vline: {}", list(&vlines)));
                }
                let augment = if augment.is_empty() {
                    String::new()
                } else {
                    format!("augment: #({}), ", augment.join(", "))
                };
                return Some(format!(
                    "mat(delim: #none, {align}{augment}{})",
                    mat_rows(&rows, if mixed { &aligns } else { &[] })?
                ));
            }
            _ => return None,
        };
        if !hlines.is_empty() {
            return None;
        }
        Some(format!("mat({delim}{})", mat_rows(&rows, &[])?))
    }

    fn macro_atom(&mut self) -> Option<String> {
        let name = self.command()?;
        if let Some(sym) = math_symbol(&name) {
            return Some(sym.to_string());
        }
        if MATH_FUNCS.contains(&name.as_str()) {
            return Some(name);
        }
        Some(match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                let num = self.call_argument()?;
                let den = self.call_argument()?;
                format!("frac({num}, {den})")
            }
            "sqrt" => {
                self.skip_ws();
                if self.peek() == Some('[') {
                    self.pos += 1;
                    let start = self.pos;
                    while self.peek().is_some_and(|c| c != ']') {
                        self.pos += 1;
                    }
                    let index: String = self.chars[start..self.pos].iter().collect();
                    self.peek()?;
                    self.pos += 1;
                    let index = latex_to_typst_math(&index)?;
                    if index.contains([',', ';']) {
                        return None;
                    }
                    let radicand = self.call_argument()?;
                    format!("root({index}, {radicand})")
                } else {
                    format!("sqrt({})", self.call_argument()?)
                }
            }
            // An arrow labelled above (and, in the optional `[…]`, below):
            // `limits` sets the labels over and under it, as TeX does
            // (#1377: reaction conditions).
            "xrightarrow" | "xleftarrow" | "xleftrightarrow" | "xRightarrow" | "xLeftarrow"
            | "xrightleftharpoons" => {
                let below = self.optional_argument()?;
                let above = self.argument()?;
                let arrow = match name.as_str() {
                    "xrightarrow" => "⟶",
                    "xleftarrow" => "⟵",
                    "xleftrightarrow" => "⟷",
                    "xRightarrow" => "⟹",
                    "xLeftarrow" => "⟸",
                    _ => "⇌",
                };
                let mut out = format!("limits({arrow})");
                if !above.is_empty() {
                    out.push_str(&format!("^({above})"));
                }
                if let Some(below) = below.filter(|b| !b.is_empty()) {
                    out.push_str(&format!("_({below})"));
                }
                out
            }
            // `\overset{a}{b}` / `\stackrel{a}{b}`: `a` set over `b`;
            // `\underset{a}{b}` under it.
            "overset" | "stackrel" | "underset" => {
                let label = self.argument()?;
                let base = self.call_argument()?;
                let script = if name == "underset" { '_' } else { '^' };
                format!("limits({base}){script}({label})")
            }
            // `\prescript{sup}{sub}{X}` (mathtools): scripts on the left of
            // `X`, attached to an empty base — isotopes, `¹⁴₆C`.
            "prescript" => {
                let sup = self.argument()?;
                let sub = self.argument()?;
                let base = self.argument()?;
                format!("\"\"_({sub})^({sup}) {base}")
            }
            // mhchem (#1377): chemical equations and physical units, the
            // subset `crate::mhchem` reads; anything else keeps the formula
            // LaTeX.
            "ce" => crate::mhchem::ce(&self.raw_argument()?)?,
            "pu" => crate::mhchem::pu(&self.raw_argument()?)?,
            "mathbf" | "boldsymbol" | "bm" => format!("bold({})", self.call_argument()?),
            "mathit" => format!("italic({})", self.call_argument()?),
            "mathcal" => format!("cal({})", self.call_argument()?),
            "mathbb" => format!("bb({})", self.call_argument()?),
            "mathfrak" => format!("frak({})", self.call_argument()?),
            "mathsf" => format!("sans({})", self.call_argument()?),
            "mathtt" => format!("mono({})", self.call_argument()?),
            // `\mathrm{H_2O}` (#1377: chemical formulas) is upright *math*
            // — its `_` a subscript — so an argument with sub/superscripts
            // or groups converts as math inside `upright(…)`; a plain word
            // (`\mathrm{d}`, `\mathrm{max}`) stays the upright string it
            // always was. The text-mode macros keep their argument a string.
            "mathrm" => {
                let start = self.pos;
                match self.text_argument() {
                    Some(word) if !word.contains(['_', '^', '{']) => string_lit(&word),
                    _ => {
                        self.pos = start;
                        format!("upright({})", self.call_argument()?)
                    }
                }
            }
            "text" | "textrm" | "textit" | "textbf" | "mbox" => self.text_string()?,
            "operatorname" => format!("op({})", self.text_string()?),
            "hat" | "widehat" => format!("hat({})", self.call_argument()?),
            "bar" | "overline" => format!("overline({})", self.call_argument()?),
            "underline" => format!("underline({})", self.call_argument()?),
            "tilde" | "widetilde" => format!("tilde({})", self.call_argument()?),
            "vec" => format!("arrow({})", self.call_argument()?),
            // `\boxed{…}` (amsmath) frames its argument; Typst's `box` called
            // in math keeps the body math, named arguments take `#` values.
            // Common in worked answers, so unsupported it sent the whole
            // formula back to raw LaTeX (#1255).
            //
            // #1345: math mode has no `box` (`unknown variable: box`), so
            // the frame is the code-mode call, embedded with `#`, its body a
            // nested block equation (`$ … $`, spaced): display style, as the
            // worked answers it frames are display formulas, and a frame
            // that encloses a fraction (an inline `$…$` would shrink it and
            // `display(…)` overflows the frame). Commas inside are the
            // equation's own, so the body needs no escaping.
            "boxed" => {
                let body = self.argument()?;
                if body.is_empty() {
                    return None;
                }
                format!("#box(stroke: 0.5pt, inset: 3pt, $ {body} $)")
            }
            "dot" => format!("dot({})", self.call_argument()?),
            "ddot" => format!("dot.double({})", self.call_argument()?),
            // `\left X … \right Y`: Typst's `lr` scales its first and last
            // delimiters to the body, as TeX does (#1273). The body ends at
            // the `\right` matching this `\left`; an unmatched one is
            // malformed and keeps the formula LaTeX.
            "left" => {
                let open = lr_delimiter(self)?;
                let close_at = self.matching_right()?;
                let body: String = self.chars[self.pos..close_at].iter().collect();
                self.pos = close_at + "\\right".len();
                let close = lr_delimiter(self)?;
                let body = math_cell(&body)?;
                if open.is_empty() && close.is_empty() {
                    body
                } else {
                    format!("lr({open} {} {close})", call_arg(&body))
                }
            }
            "right" => return None,
            "begin" => return self.environment(),
            "nonumber" | "notag" => String::new(),
            // Sizing hints: the delimiter that follows is kept as a literal.
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" => {
                self.skip_ws();
                if self.peek() == Some('.') {
                    self.pos += 1;
                }
                String::new()
            }
            "displaystyle" | "textstyle" | "limits" | "nolimits" => String::new(),
            "," | "thinspace" => "thin".to_string(),
            ":" | ";" | ">" => "med".to_string(),
            "!" => String::new(),
            " " => "space".to_string(),
            "quad" => "quad".to_string(),
            "qquad" => "wide".to_string(),
            "{" | "lbrace" => match self.delimited(Delim::Brace) {
                Some(pair) => pair,
                None => "\\{".to_string(),
            },
            "rbrace" => "\\}".to_string(),
            "}" | "%" | "&" | "#" | "$" | "_" => format!("\\{name}"),
            "|" => "‖".to_string(),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{DoclingDocument, Node, TableCell};

    fn doc(nodes: Vec<Node>) -> DoclingDocument {
        let mut d = DoclingDocument::new("t");
        d.set_nodes(nodes);
        d
    }

    fn typ(nodes: Vec<Node>) -> String {
        to_typst(&doc(nodes), &TypstExportOptions::default()).0
    }

    fn para(text: &str) -> Node {
        Node::Paragraph { text: text.into() }
    }

    #[test]
    fn empty_document_is_empty() {
        assert_eq!(typ(Vec::new()), "");
    }

    /// #1629: an internal link leads to a label when the document writes
    /// its destination — a heading's at the end of its line, a block's as
    /// a `#metadata` in front — and stays the old address otherwise; a
    /// destination no link asks for is not written.
    #[test]
    fn internal_links_lead_to_labels() {
        let anchor = |id: &str| Node::Anchor { id: id.into() };
        let out = typ(vec![
            para("See [the oak](#oak), [the notes](#notes), [gone](#gone)."),
            anchor("oak"),
            para("Oak"),
            anchor("unused"),
            para("Plain"),
            anchor("notes"),
            anchor("alias"),
            Node::Heading {
                level: 2,
                text: "Notes".into(),
            },
            para("[again](#alias) [oak](#oak)"),
        ]);
        assert_eq!(
            out,
            "See #link(<oak>)[the oak], #link(<notes>)[the notes], \
             #link(\"#gone\")[gone].\n\n\
             #metadata(none)<oak>Oak\n\nPlain\n\n\
             #metadata(none)<alias>\n== Notes <notes>\n\n\
             #link(<alias>)[again] #link(<oak>)[oak]\n"
        );
    }

    #[test]
    fn headings_by_level() {
        let out = typ(vec![
            Node::Heading {
                level: 1,
                text: "Title".into(),
            },
            Node::Heading {
                level: 3,
                text: "Sub *sec*".into(),
            },
            para("Body."),
        ]);
        assert_eq!(out, "= Title\n\n=== Sub #emph[sec]\n\nBody.\n");
    }

    /// #1503: a break right before a formatted run, a link or code ends the
    /// line, as one inside plain text does; a trailing one is dropped.
    #[test]
    fn a_line_break_before_a_formatted_run_stays_one() {
        assert_eq!(
            inline_md("**A:** x  \n**B:** y  \n`c`  \n[l](https://e.org)  \n"),
            "#strong[A:] x \\\n#strong[B:] y \\\n#raw(\"c\") \\\n#link(\"https://e.org\")[l]"
        );
        assert_eq!(inline_md("**A**  \n- b"), "#strong[A] \\\n\\- b");
        assert_eq!(inline_md("a\n  **b**"), "a \\\n#strong[b]");
        assert_eq!(inline_md("\n**A**\n"), "#strong[A]");
    }

    #[test]
    fn escapes_markup_characters() {
        assert_eq!(
            escape_typst(r"a#b $5 *x* _y_ `c` <l> @r [s] ~ \ end", false),
            r"a\#b \$5 \*x\* \_y\_ \`c\` \<l\> \@r \[s\] \~ \\ end"
        );
        // Line-start markers only at a line start.
        assert_eq!(escape_typst("= no heading", true), r"\= no heading");
        assert_eq!(escape_typst("- no list", true), r"\- no list");
        assert_eq!(escape_typst("+ no enum", true), r"\+ no enum");
        assert_eq!(escape_typst("/ no term: x", true), r"\/ no term: x");
        assert_eq!(escape_typst("12. no enum", true), r"12\. no enum");
        assert_eq!(escape_typst("a - b = c", true), "a - b = c");
        // Comments and dash shorthands.
        assert_eq!(escape_typst("a // b /* c", false), r"a \// b \/\* c");
        assert_eq!(escape_typst("a -- b -? c", false), r"a \-- b \-? c");
        // A newline is a line break; the next line is a line start again.
        assert_eq!(escape_typst("one\n\n- two", true), "one \\\n\\- two");
    }

    /// #1629: a destination in a list item or a table cell is a label
    /// there; the table's own, and a header cell's — the header repeats on
    /// every page, a label may not — stand ahead of the table.
    #[test]
    fn labels_stand_in_list_items_and_cells() {
        let out = crate::link_targets::linked_places().export_to_typst();
        for want in [
            "- #metadata(none)<oak>Oak\n",
            "  - #metadata(none)<pine>Pine\n",
            "- Fir\n",
            "#metadata(none)<sizes>#metadata(none)<height>\n#table(",
            "[Tree], [Height],",
            "[#metadata(none)<cedar>\nCedar], [40],",
            "[#metadata(none)<yew>\nYew\n\nSlow], [20],",
        ] {
            assert!(out.contains(want), "{want} in {out}");
        }
        assert_eq!(out.matches("#metadata(none)<").count(), 6, "{out}");
        assert_eq!(out.matches("#link(<").count(), 6, "{out}");
    }

    #[test]
    fn inline_formatting_and_links() {
        let out = typ(vec![para(
            "A **bold** and *it* and ~~gone~~, `x\"y` and [site](https://e.org/a_b) here.",
        )]);
        assert_eq!(
            out,
            "A #strong[bold] and #emph[it] and #strike[gone], #raw(\"x\\\"y\") and \
             #link(\"https://e.org/a_b\")[site] here.\n"
        );
        // A `.` or `(` right after an embedded call would continue it.
        assert_eq!(typ(vec![para("**a**. (b)")]), "#strong[a]. (b)\n");
        assert_eq!(typ(vec![para("**a**.b")]), "#strong[a];.b\n");
        assert_eq!(typ(vec![para("**a**(b)")]), "#strong[a];(b)\n");
        // An unsafe link keeps its text.
        assert_eq!(typ(vec![para("[x](javascript:alert(1))")]), "x\n");
    }

    fn list_item(level: u8, marker: Option<&str>, first: bool, text: &str) -> Node {
        Node::ListItem {
            ordered: marker.is_some(),
            number: 1,
            first_in_list: first,
            text: text.into(),
            level,
            marker: marker.map(str::to_string),
            location: None,
            dclx: None,
            split: None,
            anchors: Vec::new(),
            href: None,
            layer: None,
        }
    }

    #[test]
    fn lists_nest_and_order() {
        let out = typ(vec![
            list_item(0, None, true, "one"),
            list_item(1, Some("1."), true, "one.a"),
            list_item(1, Some("2."), false, "one.b"),
            list_item(0, None, false, "two"),
            list_item(0, Some("1."), true, "fresh list"),
            list_item(0, Some("2."), false, ""),
            list_item(1, None, true, "in an empty item"),
        ]);
        assert_eq!(
            out,
            "- one\n  + one.a\n  + one.b\n- two\n\n\
             + fresh list\n+\n  - in an empty item\n"
        );
    }

    /// #1538: a list that restarts, starts elsewhere or leaves a number out.
    /// Typst joins lists that only a blank line or a comment separates.
    #[test]
    fn plain_numbers_are_the_documents() {
        let one = |m: &str, first: bool| list_item(0, Some(m), first, "x");
        let out = typ(vec![
            one("1.", true),
            one("2.", false),
            one("1.", true),
            one("2.", false),
            one("5.", false),
            one("6.", false),
            Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_location: None,
                caption_parent: Default::default(),
            },
            one("1.", true),
            para("text"),
            one("1.", true),
            one("01.", true),
        ]);
        assert_eq!(
            out,
            "+ x\n+ x\n\n1. x\n+ x\n5. x\n+ x\n\n/* image */\n\n1. x\n\ntext\n\n+ x\n\n\
             #enum(\n  numbering: n => (\"01.\",).at(n - 1),\n  [x],\n)\n"
        );
    }

    /// #1538: any other marker goes through `#enum`.
    #[test]
    fn other_markers_are_an_enum() {
        let out = typ(vec![
            list_item(0, Some("a)"), true, "Alpha *x*\nmore"),
            list_item(1, Some("Step 1:"), true, "[in]"),
            list_item(1, Some("Step 2:"), false, "b"),
            list_item(0, Some("b)"), false, "- Beta"),
        ]);
        assert_eq!(
            out,
            r##"#enum(
  numbering: "a)",
  [Alpha #emph[x] \
  more
  #enum(
    numbering: n => ("Step 1:", "Step 2:").at(n - 1),
    [\[in\]],
    [b],
  )],
  [\- Beta],
)
"##
        );
    }

    #[test]
    fn numbering_patterns() {
        let p = |m: &[&str]| numbering_pattern(m);
        let some = |s: &str, n| Some((s.to_string(), n));
        assert_eq!(p(&["(a)", "(b)"]), some("(a)", 1));
        assert_eq!(p(&["C.", "D."]), some("A.", 3));
        assert_eq!(p(&["iv", "v"]), some("i", 4));
        assert_eq!(p(&["I.", "II."]), some("I.", 1));
        assert_eq!(p(&["h.", "i.", "j."]), some("a.", 8));
        assert_eq!(p(&["[9]", "[10]"]), some("[1]", 9));
        for none in [
            &["1.1.", "1.2."][..],
            &["a.", "c."],
            &["z.", "aa."],
            &["Article 1."],
            &["*1"],
            &["①"],
            &["•"],
            &["01)"],
        ] {
            assert_eq!(p(none), None, "{none:?}");
        }
    }

    #[test]
    fn code_blocks_fence_and_language() {
        let out = typ(vec![Node::Code {
            language: Some("Python".into()),
            text: "print(\"```\")".into(),
            orig: None,
            pretty: None,
        }]);
        assert_eq!(out, "````python\nprint(\"```\")\n````\n");
    }

    #[test]
    fn table_with_header_and_spans() {
        let cell = |r, c, rs, cs, text: &str, header| TableCell {
            text: text.into(),
            start_row: r,
            start_col: c,
            row_span: rs,
            col_span: cs,
            column_header: header,
            bbox: None,
            row_header: false,
            row_section: false,
        };
        let mut t = Table {
            rows: vec![
                vec!["H".into(), "H".into()],
                vec!["a".into(), "b".into()],
                vec!["a".into(), "c".into()],
            ],
            ..Default::default()
        };
        t.cells = Some(vec![
            cell(0, 0, 1, 2, "H", true),
            cell(1, 0, 2, 1, "a", false),
            cell(1, 1, 1, 1, "b", false),
            cell(2, 1, 1, 1, "c_d", false),
        ]);
        t.caption = Some("Cap".into());
        t.footnotes = vec!["Note.".into()];
        let out = typ(vec![Node::Table(t)]);
        assert_eq!(
            out,
            "#figure(\n  table(\n    columns: 2,\n    table.header(\n      \
             table.cell(colspan: 2)[H],\n    ),\n    table.cell(rowspan: 2)[a], [b],\n    \
             [c\\_d],\n  ),\n  caption: [Cap],\n)\n\nNote.\n"
        );
    }

    /// #1578: a spreadsheet's merged range — `rows` repeating the text over
    /// every covered position, the spans in the structure overlay only — is
    /// one cell with its spans, not one per position.
    #[test]
    fn structure_spans_without_cells_are_spans() {
        use crate::document::TableStructure;
        let t = Table {
            rows: vec![
                vec!["Zone".into(), "Price".into(), "Price".into()],
                vec!["North".into(), "12".into(), "15".into()],
                vec!["Note".into(), "Note".into(), "x".into()],
                vec!["Note".into(), "Note".into(), "y".into()],
            ],
            structure: Some(TableStructure {
                header_row: vec![true, false, false, false],
                col_continuation: vec![
                    vec![false, false, true],
                    vec![false; 3],
                    vec![false, true, false],
                    vec![false, true, false],
                ],
                row_continuation: vec![
                    vec![false; 3],
                    vec![false; 3],
                    vec![false; 3],
                    vec![true, true, false],
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            typ(vec![Node::Table(t)]),
            "#table(\n  columns: 3,\n  table.header(\n    [Zone], table.cell(colspan: 2)[Price],\n  ),\n  \
             [North], [12], [15],\n  table.cell(colspan: 2, rowspan: 2)[Note], [x],\n  [y],\n)\n"
        );
    }

    #[test]
    fn plain_grid_table() {
        let t = Table {
            rows: vec![vec!["x".into(), "y".into()], vec!["1".into()]],
            ..Default::default()
        };
        assert_eq!(
            typ(vec![Node::Table(t)]),
            "#table(\n  columns: 2,\n  table.header(\n    [x], [y],\n  ),\n  [1], [],\n)\n"
        );
    }

    #[test]
    fn pictures_placeholder_and_referenced() {
        let png = crate::document::PictureImage {
            mimetype: "image/png".into(),
            width: 1,
            height: 1,
            data: vec![1, 2, 3],
            dpi: 72,
            display_size: None,
        };
        let pic =
            |image: Option<crate::document::PictureImage>, caption: Option<&str>| Node::Picture {
                caption: caption.map(Into::into),
                caption_href: None,
                image,
                classification: None,
                description: None,
                caption_parent: Default::default(),
                caption_location: None,
            };
        let d = doc(vec![
            pic(Some(png.clone()), Some("A *cap*")),
            pic(Some(png.clone()), None),
            pic(None, None),
        ]);
        let (placeholder, files) = to_typst(&d, &TypstExportOptions::default());
        assert!(files.is_empty());
        assert_eq!(
            placeholder,
            "#figure(\n  [/* image */],\n  caption: [A #emph[cap]],\n)\n\n/* image */\n\n/* image */\n"
        );
        let (refd, files) = to_typst(
            &d,
            &TypstExportOptions {
                image_mode: ImageMode::Referenced,
                artifacts_dir: "doc_artifacts".into(),
            },
        );
        assert_eq!(
            refd,
            "#figure(\n  image(\"doc_artifacts/image_000000.png\"),\n  caption: [A #emph[cap]],\n)\
             \n\n#image(\"doc_artifacts/image_000001.png\")\n\n/* image */\n"
        );
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].0, "doc_artifacts/image_000001.png");
        assert_eq!(files[1].1, vec![1, 2, 3]);
    }

    #[test]
    fn formulas_translate_or_stay_latex() {
        assert_eq!(
            latex_to_typst_math(r"\frac{a+b}{2} \leq \sqrt{x^{2}} + \alpha_i").as_deref(),
            Some("frac(a + b, 2) ≤ sqrt(x^(2)) + α_(i)")
        );
        assert_eq!(
            latex_to_typst_math(r"\sum_{i=1}^{n} \mathbf{x}_i").as_deref(),
            Some("∑_(i = 1)^(n) bold(x)_(i)")
        );
        assert_eq!(
            latex_to_typst_math(r"\left( ab \right] / 3.5.").as_deref(),
            Some(r"lr(\( a b \]) \/ 3.5 .")
        );
        assert_eq!(
            latex_to_typst_math(r"\mathrm{d}x \text{ if } f'(x)").as_deref(),
            Some("\"d\" x \" if \" f' lr(\\( x \\))")
        );
        // Outside the subset → verbatim LaTeX.
        assert_eq!(latex_to_typst_math(r"\begin{weird}a&b\end{weird}"), None);
        assert_eq!(latex_to_typst_math(r"\frac{a,b}{c}"), None);
        assert_eq!(latex_to_typst_math(r"\unknownmacro x"), None);
        assert_eq!(latex_to_typst_math("{a"), None);
    }

    /// #1531: `\rm` and its like hold to the end of their group.
    #[test]
    fn font_switches_and_escaped_text() {
        let t = |s: &str| latex_to_typst_math(s);
        for (latex, typst) in [
            (r"\rm SO_4^{2-}", "upright(S O_(4)^(2 -))"),
            (r"{\rm SO}_4 + x", "upright(S O)_(4) + x"),
            (r"x_{\rm max}", "x_(upright(m a x))"),
            (r"\bf a \rm b, c", r"bold(upright(a)) upright(b \, c)"),
            (r"\frac{\rm d}{x}", "frac(upright(d), x)"),
            // Parentheses are no group: `b` is upright too.
            (r"(\rm a) b", r"\( upright(a \) b)"),
            (r"({\rm a}) b", r"lr(\( upright(a) \)) b"),
            (r"\left(\rm a\right) b", r"lr(\( upright(a) \)) b"),
            (r"x \rm", "x"),
            (r"\text{var\_name}", r#""var_name""#),
            (r"\text{a \& b\ c \{d\}}", r#""a & b c {d}""#),
            (r"\operatorname{a\_b}", r#"op("a_b")"#),
        ] {
            assert_eq!(t(latex).as_deref(), Some(typst), "{latex}");
        }
        // Another command inside text has no string form.
        assert_eq!(t(r"\text{\ae{} b}"), None);
        assert_eq!(t(r"\rmx a"), None);
    }

    /// #1377: chemistry in Markdown math — `\mathrm` with scripts is
    /// upright math, reaction arrows (plain, labelled, stacked) and the
    /// empty base of an isotope's scripts.
    #[test]
    fn chemical_formulas_translate() {
        let t = |s: &str| latex_to_typst_math(s);
        assert_eq!(t(r"\mathrm{H_2O}").as_deref(), Some("upright(H_(2) O)"));
        assert_eq!(
            t(r"\mathrm{SO_4^{2-}}").as_deref(),
            Some("upright(S O_(4)^(2 -))")
        );
        assert_eq!(t(r"\mathrm{d}x").as_deref(), Some("\"d\" x"));
        assert_eq!(
            t(r"\mathrm{N_2} + 3\mathrm{H_2} \rightleftharpoons 2\mathrm{NH_3}").as_deref(),
            Some("upright(N_(2)) + 3 upright(H_(2)) ⇌ 2 upright(N H_(3))")
        );
        assert_eq!(
            t(r"\mathrm{A} \xrightarrow[\text{Pt}]{\mathrm{H_2}} \mathrm{B}").as_deref(),
            Some("\"A\" limits(⟶)^(upright(H_(2)))_(\"Pt\") \"B\"")
        );
        assert_eq!(
            t(r"\mathrm{Cl_2} \overset{h\nu}{\rightarrow} 2\mathrm{Cl}").as_deref(),
            Some("upright(C l_(2)) limits(→)^(h ν) 2 \"Cl\"")
        );
        assert_eq!(
            t(r"\mathrm{U} \rightarrow {}^{234}_{90}\mathrm{Th}").as_deref(),
            Some("\"U\" → \"\"^(234)_(90) \"Th\"")
        );
        assert_eq!(
            t(r"\prescript{14}{6}{\mathrm{C}}").as_deref(),
            Some("\"\"_(6)^(14) \"C\"")
        );
        assert_eq!(t(r"\Delta H^{\ominus}").as_deref(), Some("Δ H^(⊖)"));
        // mhchem: the subset `crate::mhchem` reads; outside it, LaTeX.
        assert_eq!(t(r"\ce{H2O}").as_deref(), Some("upright(H_(2) O)"));
        assert_eq!(
            t(r"\Delta H = \pu{25 kJ mol-1}").as_deref(),
            Some("Δ H = 25 \"kJ\" \"mol\"^(-1)")
        );
        assert_eq!(t(r"\chemfig{C(-H)}"), None);
    }

    /// #1255: an unbraced argument is one token, `\boxed` frames.
    #[test]
    fn unbraced_arguments_and_boxed() {
        let t = |s: &str| latex_to_typst_math(s);
        assert_eq!(t(r"\frac37").as_deref(), Some("frac(3, 7)"));
        assert_eq!(
            t(r"\frac37\times\frac54").as_deref(),
            Some("frac(3, 7) × frac(5, 4)")
        );
        assert_eq!(
            t(r"\frac74-\frac{11}{3}").as_deref(),
            Some("frac(7, 4) - frac(11, 3)")
        );
        assert_eq!(t(r"\frac5{21}").as_deref(), Some("frac(5, 21)"));
        assert_eq!(t(r"12+\frac37").as_deref(), Some("12 + frac(3, 7)"));
        assert_eq!(t(r"x^23").as_deref(), Some("x^(2) 3"));
        assert_eq!(t(r"x_{12}^3.5").as_deref(), Some("x_(12)^(3) . 5"));
        assert_eq!(
            t(r"x=\boxed{3}").as_deref(),
            Some("x = #box(stroke: 0.5pt, inset: 3pt, $ 3 $)")
        );
        assert_eq!(
            t(r"\boxed{-\frac5{21}}").as_deref(),
            Some("#box(stroke: 0.5pt, inset: 3pt, $ - frac(5, 21) $)")
        );
        // A top-level `,` is escaped, not an argument separator (#1345).
        assert_eq!(
            t(r"\boxed{a,b}").as_deref(),
            Some(r"#box(stroke: 0.5pt, inset: 3pt, $ a , b $)")
        );
        let out = typ(vec![
            para("$$E = mc^2$$"),
            para(r"Inline $\alpha$ and $\weird$ and $5 apples."),
            Node::Formula {
                latex: r"\begin{cases}1\end{cases}".into(),
                orig: String::new(),
                location: None,
            },
        ]);
        assert_eq!(
            out,
            "$ E = m c^(2) $\n\nInline $α$ and #raw(\"\\\\weird\", lang: \"latex\") and \\$5 apples.\
             \n\n$ cases(1) $\n"
        );
    }

    /// #1273: row environments, `cases`, matrices, `array` and scaling
    /// `\left…\right` delimiters.
    /// #1345: `\boxed` is the code-mode `#box` around a nested equation
    /// (math mode has no `box`), and a balanced plain pair scales as `lr`
    /// — never across `&` / `\\`, never an unmatched or interleaved one, and
    /// never a parenthesis inside `\text{}` or a `\left…\right` twice.
    #[test]
    fn boxed_compiles_and_plain_pairs_scale() {
        let t = |s: &str| latex_to_typst_math(s);
        assert_eq!(
            t(r"\boxed{x = \frac{1}{2}}").as_deref(),
            Some("#box(stroke: 0.5pt, inset: 3pt, $ x = frac(1, 2) $)")
        );
        assert_eq!(
            t(r"A = \left(\frac{-12}{65}\right) = (\frac{-12}{65}) + \{\frac{a}{b}\} + [\frac{c}{d}]")
                .as_deref(),
            Some(
                r"A = lr(\( frac(- 12, 65) \)) = lr(\( frac(- 12, 65) \)) + lr(\{ frac(a, b) \}) + lr(\[ frac(c, d) \])"
            )
        );
        // Nested pairs, each its own `lr`; a comma inside is escaped.
        assert_eq!(
            t(r"((a+b)[c, d])").as_deref(),
            Some(r"lr(\( lr(\( a + b \)) lr(\[ c \, d \]) \))")
        );
        // Unmatched, interleaved and empty pairs stay escaped literals.
        assert_eq!(t(r"(a").as_deref(), Some(r"\( a"));
        assert_eq!(t(r"a)").as_deref(), Some(r"a \)"));
        assert_eq!(t(r"[a, b)").as_deref(), Some(r"\[ a , b \)"));
        assert_eq!(t(r"f()").as_deref(), Some(r"f \( \)"));
        // A pair split by `&` or `\\` is not paired; a parenthesis in
        // `\text{}` is text; `\left(…\right)` is one `lr`.
        assert_eq!(
            t(r"\begin{aligned} f(x) &= (a & b) \\ g &= \text{(} \end{aligned}").as_deref(),
            Some(r#"f lr(\( x \)) & = \( a & b \) \ g & = "(""#)
        );
        assert_eq!(
            t(r"\left(\frac{a}{b}\right)").as_deref(),
            Some(r"lr(\( frac(a, b) \))")
        );
        assert_eq!(t(r"\bigl( x \bigr)").as_deref(), Some(r"\( x \)"));
        assert_eq!(
            t(r"(\left[ x \right))").as_deref(),
            Some(r"lr(\( lr(\[ x \)) \))")
        );
        // Inside `\boxed` in an aligned row.
        assert_eq!(
            t(r"\begin{aligned} x &= \boxed{(\frac37)} \end{aligned}").as_deref(),
            Some(r"x & = #box(stroke: 0.5pt, inset: 3pt, $ lr(\( frac(3, 7) \)) $)")
        );
    }

    #[test]
    fn environments_and_scaling_delimiters() {
        let t = |s: &str| latex_to_typst_math(s);
        // Aligned rows: `&` alignment points and `\` line breaks, empty
        // cells kept; an optional row spacing is dropped.
        assert_eq!(
            t("\\begin{aligned}\n213 \\times 4 &= (200 \\times 4) + (10 \\times 4) + (3 \\times 4)\\\\\n&= 800 + 40 + 12\\\\[2pt]\n&= 852\n\\end{aligned}")
                .as_deref(),
            Some(
                "213 × 4 & = lr(\\( 200 × 4 \\)) + lr(\\( 10 × 4 \\)) + lr(\\( 3 × 4 \\)) \\ \
                 & = 800 + 40 + 12 \\ & = 852"
            )
        );
        assert_eq!(
            t(r"\begin{align*} x &= \frac{1}{2} \\ y &= \frac{3}{4} \\ \end{align*}").as_deref(),
            Some(r"x & = frac(1, 2) \ y & = frac(3, 4)")
        );
        assert_eq!(
            t(r"\begin{equation}\begin{split} a &= b \\ &= c \end{split}\end{equation}").as_deref(),
            Some(r"a & = b \ & = c")
        );
        assert_eq!(
            t(r"\begin{gather} a = b \\ c = d \end{gather}").as_deref(),
            Some(r"a = b \ c = d")
        );
        // An escaped `&` is a literal, not an alignment point.
        assert_eq!(
            t(r"\begin{aligned} a \& b &= c \end{aligned}").as_deref(),
            Some(r"a \& b & = c")
        );
        // `gather` has no columns; a row environment inside a larger
        // formula has no Typst spelling.
        assert_eq!(t(r"\begin{gather} a & b \end{gather}"), None);
        assert_eq!(t(r"x + \begin{aligned} a &= b \end{aligned}"), None);
        // Cases: one branch per row, `&` between expression and condition.
        assert_eq!(
            t("\\begin{cases}\nx^2 & x \\ge 0 \\\\\n-x & x < 0\n\\end{cases}").as_deref(),
            Some("cases(x^(2) & x ≥ 0, - x & x < 0)")
        );
        assert_eq!(
            t(r"f = \begin{cases} a, b & \text{if } x \\ 0 & \text{else} \end{cases}").as_deref(),
            Some(r#"f = cases(a \, b & "if " x, 0 & "else")"#)
        );
        // Matrices with their delimiters; empty and missing cells kept.
        assert_eq!(
            t(r"\begin{bmatrix}a & b\\c & d\end{bmatrix}").as_deref(),
            Some(r#"mat(delim: "[", a, b; c, d)"#)
        );
        assert_eq!(
            t(r"\begin{pmatrix}a & \\ & d \\ e\end{pmatrix}").as_deref(),
            Some(r#"mat(a, ""; "", d; e, "")"#)
        );
        for (env, delim) in [
            ("matrix", "delim: #none, "),
            ("Bmatrix", "delim: \"{\", "),
            ("vmatrix", "delim: \"|\", "),
            ("Vmatrix", "delim: \"‖\", "),
        ] {
            assert_eq!(
                t(&format!(r"\begin{{{env}}}1 & 2\end{{{env}}}")),
                Some(format!("mat({delim}1, 2)"))
            );
        }
        // A vertical calculation: one right-aligned column, two rules.
        assert_eq!(
            t("\\begin{array}{r}\n324\\\\\n\\times\\quad 26\\\\\n\\hline\n1\\,944\\\\\n+\\quad 6\\,480\\\\\n\\hline\n8\\,424\n\\end{array}")
                .as_deref(),
            Some(
                "mat(delim: #none, align: #right, augment: #(hline: (2, 4)), 324; × quad 26; \
                 1 thin 944; + quad 6 thin 480; 8 thin 424)"
            )
        );
        assert_eq!(
            t(r"\begin{array}{c|c} a & b \\ \hline c & \end{array}").as_deref(),
            Some(r#"mat(delim: #none, augment: #(hline: (1,), vline: (1,)), a, b; c, "")"#)
        );
        // #1531: columns aligned differently, by a point in each cell.
        assert_eq!(
            t("\\begin{array}{lcl}\na & \\rightarrow & b\n\\end{array}").as_deref(),
            Some("mat(delim: #none, & a, →, & b)")
        );
        assert_eq!(
            t(r"\begin{array}{r|l} a, b & c \\ d & \end{array}").as_deref(),
            Some(r#"mat(delim: #none, augment: #(vline: (1,)), a \, b &, & c; d &, "")"#)
        );
        // Outer rules, other column types: kept LaTeX.
        assert_eq!(t(r"\begin{array}{|c|} a \end{array}"), None);
        assert_eq!(t(r"\begin{array}{c} \hline a \end{array}"), None);
        assert_eq!(t(r"\begin{array}{p{2cm}} a \end{array}"), None);
        // Scaling delimiters, nested; `.` is no delimiter; a top-level
        // comma is escaped so it stays inside the call.
        assert_eq!(
            t(r"\left(\frac{a}{b}\right) + \left\{c\right\}").as_deref(),
            Some(r"lr(\( frac(a, b) \)) + lr(\{ c \})")
        );
        assert_eq!(
            t(r"\left[ \left( x \right) , y \right]").as_deref(),
            Some(r"lr(\[ lr(\( x \)) \, y \])")
        );
        assert_eq!(
            t(r"\left. \frac{d}{dx} \right|_{0}").as_deref(),
            Some(r"lr( frac(d, d x) |)_(0)")
        );
        assert_eq!(t(r"\left( x"), None);
        assert_eq!(t(r"x \right)"), None);
        // Unknown environments and malformed bodies stay LaTeX.
        assert_eq!(t(r"\begin{tikzcd} a \end{tikzcd}"), None);
        assert_eq!(t(r"\begin{cases} a \end{matrix}"), None);
        assert_eq!(t(r"\begin{cases} \frac{a,b}{c} \end{cases}"), None);
        // `\boxed` next to multiline math and inside a cell (#1255).
        assert_eq!(
            t(r"\begin{aligned} x &= \boxed{\frac37} \end{aligned}").as_deref(),
            Some("x & = #box(stroke: 0.5pt, inset: 3pt, $ frac(3, 7) $)")
        );
        // Multiline rows are a display; inline they stay LaTeX.
        let out = typ(vec![
            Node::Formula {
                latex: r"\begin{aligned} a &= b \\ &= c \end{aligned}".into(),
                orig: String::new(),
                location: None,
            },
            para(r"Inline $\begin{aligned} a &= b \\ &= c \end{aligned}$ text."),
        ]);
        assert_eq!(
            out,
            "$ a & = b \\ & = c $\n\nInline #raw(\"\\\\begin{aligned} a &= b \\\\\\\\ &= c \\\\end{aligned}\", lang: \"latex\") text.\n"
        );
    }

    #[test]
    fn rich_cells_render_their_blocks() {
        let t = Table {
            rows: vec![vec!["x".into()]],
            cell_blocks: Some(vec![vec![vec![para("p1"), para("*p2*")]]]),
            ..Default::default()
        };
        assert_eq!(
            typ(vec![Node::Table(t)]),
            "#table(\n  columns: 1,\n  [p1\n\n#emph[p2]],\n)\n"
        );
    }
}
