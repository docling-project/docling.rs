//! reStructuredText (`.rst`, `.rest`) — the markup of Python's documentation
//! and of Sphinx. docling has no reader for it; before this one a `.rst` was
//! plain text, its headings, tables and links left as punctuation.
//!
//! The reader follows docutils' specification, with Sphinx's directives and
//! roles where they carry content. What is read:
//!
//! * sections by their adornment, the order of appearance giving the level; a
//!   lone outermost section is the document's title, as in docutils;
//! * bullet, enumerated, definition, field and option lists, line blocks,
//!   literal blocks, doctests, block quotes, footnotes and citations;
//! * grid and simple tables, and the `table`, `list-table` and `csv-table`
//!   directives;
//! * the code, math, image, figure and admonition directives; Sphinx's
//!   object descriptions (`py:function::` …) as a term and its description;
//! * inline markup, roles, substitutions, and links resolved over the whole
//!   document — named, anonymous, embedded, section titles, `:ref:` labels.
//!
//! Nothing is read from outside the document: an `include` or
//! `literalinclude` leaves a warning. Markup that does not parse is kept as
//! the text it is, where docutils reports an error.

use std::collections::HashMap;

use docling_core::tree::Formatting;
use docling_core::{DoclingDocument, Script};

use super::images::ImagePolicy;
use super::markup::{
    dedent, document, footnote_id, indent_of, lead_in, letters, lines_of, make_id, normalize,
    plain, roman, visit_blocks, visit_runs, Block, Cell, Definition, Item, Run, RunKind, BOLD,
    ITALIC, MAX_DEPTH,
};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// The reStructuredText reader: see the module docs.
#[derive(Default)]
pub struct RstBackend {
    /// Which `image::` addresses resolve to the actual bytes.
    pub images: ImagePolicy,
}

impl DeclarativeBackend for RstBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = source.text()?;
        Ok(document(
            source,
            self.images.clone(),
            parse(&text, &source.name),
        ))
    }
}

/// The source as blocks, its links resolved.
fn parse(text: &str, name: &str) -> Vec<Block> {
    let owned = lines_of(text);
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut p = Parser {
        name: name.to_string(),
        ..Parser::default()
    };
    p.scan(&lines);
    let mut blocks = p.blocks(&lines, 0);
    promote_title(&mut blocks);
    p.resolve(&mut blocks);
    blocks
}

/// docutils' document title: a section that is the only one of its level and
/// opens the document.
fn promote_title(blocks: &mut [Block]) {
    let first = blocks
        .iter()
        .find(|b| !matches!(b, Block::Anchor(_) | Block::Comment(_)));
    let tops = blocks
        .iter()
        .filter(|b| matches!(b, Block::Heading { level: 1, .. }))
        .count();
    if tops == 1 && matches!(first, Some(Block::Heading { level: 1, .. })) {
        for block in blocks {
            if let Block::Heading { level, .. } = block {
                *level -= 1;
            }
        }
    }
}

/// A substitution definition's directive.
#[derive(Clone, Debug)]
struct Substitution {
    directive: String,
    arg: String,
    alt: String,
}

/// What a custom role (`.. role:: name(base)`) makes of its text.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Code,
    Raw,
    Plain,
}

#[derive(Default)]
struct Parser {
    name: String,
    /// `.. _name: address`, by normalized name; empty for a target that names
    /// the block after it.
    targets: HashMap<String, String>,
    /// The addresses of the anonymous targets, in order.
    anonymous: Vec<String>,
    substitutions: HashMap<String, Substitution>,
    roles: HashMap<String, Role>,
    /// Section adornments in order of appearance; the place is the level.
    styles: Vec<(char, bool)>,
    /// Section titles by normalized text, to their identifiers.
    sections: HashMap<String, String>,
    /// What a label's block is called — a section's title, a caption.
    titles: HashMap<String, String>,
    /// The language `highlight::` sets for the blocks after it.
    language: Option<String>,
    /// Substitutions being expanded, against one that names itself.
    expanding: usize,
}

/// A link waiting for the whole document to be read. The marker cannot be in
/// a source: it is a control character.
const REF: &str = "\u{1}ref:";
/// The same, for a bare `name_`, which is text when it names nothing.
const WORD: &str = "\u{1}word:";
/// A Sphinx `:ref:` without a text of its own.
const LABEL: &str = "\u{1}label:";
const ANONYMOUS: &str = "\u{1}anonymous";
const NOTE: &str = "\u{1}note:";

/// docutils' reference name: lower case, blanks folded.
fn normal_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The character `line` repeats, when it is a section adornment or a
/// transition.
fn adornment(line: &str) -> Option<char> {
    let c = line.chars().next().filter(char::is_ascii_punctuation)?;
    line.chars().all(|o| o == c).then_some(c)
}

impl Parser {
    /// The targets and substitutions of the whole document, which a text may
    /// name before they are defined.
    fn scan(&mut self, lines: &[&str]) {
        let substitution = cached_regex!(r"^\|([^|\s](?:[^|]*[^|\s])?)\|\s+([\w-]+)::\s*(.*)$");
        for (i, line) in lines.iter().enumerate() {
            let line = line.trim_start();
            if let Some(rest) = line.strip_prefix("__ ") {
                self.anonymous.push(rest.trim().to_string());
                continue;
            }
            let Some(rest) = line.strip_prefix(".. ") else {
                continue;
            };
            // An address may go on over indented lines.
            let indent = indent_of(lines[i]);
            let more = || -> String {
                lines
                    .iter()
                    .skip(i + 1)
                    .take_while(|l| !l.is_empty() && indent_of(l) > indent)
                    .map(|l| l.trim())
                    .collect()
            };
            if let Some(address) = rest.strip_prefix("__:") {
                self.anonymous.push(format!("{}{}", address.trim(), more()));
            } else if let Some((name, address)) = target(rest) {
                let mut address = address.trim().to_string();
                if !address.is_empty() {
                    address.push_str(&more());
                }
                self.targets.entry(normal_name(&name)).or_insert(address);
            } else if let Some(c) = substitution.captures(rest) {
                let options = lines
                    .iter()
                    .skip(i + 1)
                    .take_while(|l| !l.is_empty() && indent_of(l) > indent)
                    .map(|l| l.trim());
                let mut arg = c[3].to_string();
                let mut alt = String::new();
                for line in options {
                    if let Some(a) = line.strip_prefix(":alt:") {
                        alt = a.trim().to_string();
                    } else if !line.starts_with(':') {
                        arg = format!("{arg} {line}");
                    }
                }
                self.substitutions
                    .entry(normal_name(&c[1]))
                    .or_insert(Substitution {
                        directive: c[2].to_string(),
                        arg,
                        alt,
                    });
            }
        }
    }

    fn blocks(&mut self, lines: &[&str], depth: usize) -> Vec<Block> {
        let mut out = Vec::new();
        if depth > MAX_DEPTH {
            let text = lines.join(" ");
            if !text.trim().is_empty() {
                out.push(Block::Para(vec![Run::text(text)]));
            }
            return out;
        }
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.is_empty() {
                i += 1;
            } else if line.starts_with(' ') {
                // A block quote: docling has no item for one, its paragraphs
                // stand on their own.
                let (body, next) = indented(lines, i);
                out.extend(self.blocks(&body, depth + 1));
                i = next;
            } else {
                let next = self.block(lines, i, depth, &mut out);
                debug_assert!(next > i);
                i = next.max(i + 1);
            }
        }
        out
    }

    /// The block `lines[i]` opens, at no indentation; the line after it.
    fn block(&mut self, lines: &[&str], i: usize, depth: usize, out: &mut Vec<Block>) -> usize {
        let line = lines[i];
        let next = lines.get(i + 1).copied().unwrap_or("");
        if line == ".." || line.starts_with(".. ") {
            return self.explicit(lines, i, depth, out);
        }
        if line.starts_with("__ ") {
            return i + 1;
        }
        if line == ">>>" || line.starts_with(">>> ") {
            let end = paragraph_end(lines, i, false);
            out.push(Block::Code {
                text: lines[i..end].join("\n"),
                language: Some("python".into()),
                caption: Vec::new(),
            });
            return end;
        }
        if line == "|" || line.starts_with("| ") {
            return self.line_block(lines, i, out);
        }
        if line.starts_with("+-") {
            if let Some(end) = self.grid_table(lines, i, depth, out) {
                return end;
            }
        }
        if is_simple_border(line) {
            if let Some(end) = self.simple_table(lines, i, depth, out) {
                return end;
            }
        }
        if let Some(end) = self.section(lines, i, out) {
            return end;
        }
        if bullet(line).is_some() {
            return self.bullet_list(lines, i, depth, out);
        }
        if enumerator(line).is_some_and(|e| opens_item(&e, next)) {
            return self.enumerated_list(lines, i, depth, out);
        }
        if field(line).is_some() {
            return self.field_list(lines, i, depth, out);
        }
        if let Some(end) = self.option_list(lines, i, depth, out) {
            return end;
        }
        if next.starts_with(' ') && !line.ends_with("::") {
            return self.definition_list(lines, i, depth, out);
        }
        self.paragraph(lines, i, out)
    }

    fn section(&mut self, lines: &[&str], i: usize, out: &mut Vec<Block>) -> Option<usize> {
        let line = lines[i];
        let at = |k: usize| lines.get(i + k).copied().unwrap_or("");
        let (title, style, end) = if let Some(c) = adornment(line) {
            if !at(1).is_empty() && adornment(at(1)).is_none() && at(2) == line {
                (at(1), (c, true), i + 3)
            } else if line.len() >= 4 && at(1).is_empty() {
                // A transition, which divides and says nothing.
                return Some(i + 1);
            } else {
                return None;
            }
        } else {
            let c = adornment(at(1))?;
            let long = at(1).len();
            if long < 4 && long < line.chars().count() {
                return None;
            }
            (line, (c, false), i + 2)
        };
        let level = match self.styles.iter().position(|s| *s == style) {
            Some(n) => n,
            None => {
                self.styles.push(style);
                self.styles.len() - 1
            }
        };
        let runs = self.inline(title.trim());
        let text = plain(&normalize(&runs));
        self.name_labels(out, &text);
        let id = make_id(&text);
        self.sections
            .entry(normal_name(&text))
            .or_insert_with(|| id.clone());
        out.push(Block::Anchor(id));
        out.push(Block::Heading {
            level: (level + 1).min(99) as u8,
            runs,
        });
        Some(end)
    }

    /// The labels right before a block take `title` as their text.
    fn name_labels(&mut self, out: &[Block], title: &str) {
        for block in out.iter().rev() {
            let Block::Anchor(id) = block else { break };
            self.titles
                .entry(id.clone())
                .or_insert_with(|| title.to_string());
        }
    }

    fn paragraph(&mut self, lines: &[&str], i: usize, out: &mut Vec<Block>) -> usize {
        let end = paragraph_end(lines, i, true);
        let mut text = lines[i..end].join(" ");
        if !text.ends_with("::") {
            let runs = self.inline(&text);
            out.push(Block::Para(runs));
            return end;
        }
        // `::` announces a literal block: indented, or quoted — every line
        // opening with one punctuation character.
        let mut at = end;
        while lines.get(at).is_some_and(|l| l.is_empty()) {
            at += 1;
        }
        let first = lines.get(at).copied().unwrap_or("");
        let (code, next) = if first.starts_with(' ') {
            let (body, next) = indented(lines, at);
            (body.join("\n"), next)
        } else if let Some(c) = first.chars().next().filter(|c| {
            at > end && c.is_ascii_punctuation() && !first.starts_with(".. ") && *c != '`'
        }) {
            let n = lines[at..].iter().take_while(|l| l.starts_with(c)).count();
            (lines[at..at + n].join("\n"), at + n)
        } else {
            (String::new(), end)
        };
        if code.is_empty() {
            let runs = self.inline(&text);
            out.push(Block::Para(runs));
            return end;
        }
        text.pop();
        if text == ":" || text.ends_with(" :") {
            text.pop();
        }
        if !text.trim().is_empty() {
            let runs = self.inline(&text);
            out.push(Block::Para(runs));
        }
        out.push(Block::Code {
            text: code,
            language: self.language.clone(),
            caption: Vec::new(),
        });
        next
    }

    fn line_block(&mut self, lines: &[&str], i: usize, out: &mut Vec<Block>) -> usize {
        let mut text: Vec<String> = Vec::new();
        let mut at = i;
        while let Some(line) = lines.get(at) {
            if let Some(rest) = line
                .strip_prefix('|')
                .filter(|r| r.is_empty() || r.starts_with(' '))
            {
                text.push(rest.trim().to_string());
            } else if line.starts_with(' ') {
                if let Some(last) = text.last_mut() {
                    *last = format!("{last} {}", line.trim());
                }
            } else {
                break;
            }
            at += 1;
        }
        let mut runs = Vec::new();
        for (n, line) in text.iter().enumerate() {
            if n > 0 {
                runs.push(Run::text("\n"));
            }
            runs.extend(self.inline(line));
        }
        out.push(Block::Para(runs));
        at
    }

    fn bullet_list(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> usize {
        let mut items = Vec::new();
        let mut at = i;
        let kind = bullet(lines[i]).map(|(c, _)| c);
        while let Some((c, offset)) = lines.get(at).and_then(|l| bullet(l)) {
            if Some(c) != kind {
                break;
            }
            let (body, next) = item_body(lines, at, offset);
            items.push(Item {
                blocks: self.blocks(&body, depth + 1),
                ..Item::default()
            });
            at = skip_blank(lines, next);
        }
        out.push(Block::List {
            ordered: false,
            items,
        });
        at
    }

    fn enumerated_list(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> usize {
        let mut items = Vec::new();
        let mut at = i;
        let mut last: Option<Enumerator> = None;
        while let Some(line) = lines.get(at) {
            let Some(mut e) = enumerator(line) else { break };
            match &last {
                None => {
                    // An auto-numbered list counts from one.
                    if e.kind == Kind::Auto {
                        e.kind = Kind::Decimal;
                    }
                    // A lone `i`, `v`, `x` opens a roman list; docutils takes
                    // any other lone letter as a letter.
                    if e.kind == Kind::Alpha && matches!(e.label.as_str(), "i" | "I") {
                        e.kind = Kind::Roman;
                        e.ordinal = 1;
                    }
                }
                Some(prev) => {
                    if !e.follow(prev) {
                        break;
                    }
                }
            }
            if at > i && !opens_item(&e, lines.get(at + 1).copied().unwrap_or("")) {
                break;
            }
            let (body, next) = item_body(lines, at, e.offset);
            let first = last.as_ref().is_none_or(|l| l.numbered);
            e.numbered = first && e.kind == Kind::Decimal && e.ordinal == items.len() + 1;
            items.push(Item {
                marker: (!e.numbered).then(|| e.marker()),
                checked: None,
                blocks: self.blocks(&body, depth + 1),
            });
            last = Some(e);
            at = skip_blank(lines, next);
        }
        // `A. Writer` on its own is a name; docutils, which calls it a list
        // of one, asks for the initial to be escaped and seldom gets it.
        if let ([item], Some(e)) = (items.as_mut_slice(), &last) {
            if e.kind == Kind::Alpha && e.close == '.' && e.label != e.label.to_lowercase() {
                let mut blocks = std::mem::take(&mut item.blocks);
                let initial = Run::text(format!("{}. ", e.label));
                match blocks.first_mut() {
                    Some(Block::Para(runs)) => runs.insert(0, initial),
                    _ => blocks.insert(0, Block::Para(vec![initial])),
                }
                out.extend(blocks);
                return at;
            }
        }
        out.push(Block::List {
            ordered: true,
            items,
        });
        at
    }

    /// `:name: value` lines — a document's bibliographic data, a function's
    /// parameters — as a list of bold names with their values.
    fn field_list(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> usize {
        // Sphinx's per-file settings open a file and are not its content.
        let preamble = out
            .iter()
            .all(|b| matches!(b, Block::Comment(_) | Block::Anchor(_)));
        let mut items = Vec::new();
        let mut at = i;
        while let Some((name, value)) = lines.get(at).and_then(|l| field(l)) {
            let (mut body, next) = indented(lines, at + 1);
            body.insert(0, value);
            at = skip_blank(lines, next);
            if preamble
                && matches!(
                    name.as_str(),
                    "orphan" | "tocdepth" | "nocomments" | "no-search" | "nosearch"
                )
            {
                continue;
            }
            let mut blocks = self.blocks(&body, depth + 1);
            let mut runs = self.inline(&name);
            runs.push(Run::text(":"));
            for run in &mut runs {
                if run.kind == RunKind::Text {
                    run.fmt.bold = true;
                }
            }
            match blocks.first_mut() {
                Some(Block::Para(first)) => {
                    runs.push(Run::text(" "));
                    runs.append(first);
                    *first = runs;
                }
                _ => blocks.insert(0, Block::Para(runs)),
            }
            items.push(Item {
                blocks,
                ..Item::default()
            });
        }
        if !items.is_empty() {
            out.push(Block::List {
                ordered: false,
                items,
            });
        }
        at
    }

    /// `-a, --all   what it does`.
    fn option_list(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> Option<usize> {
        let option = cached_regex!(
            r"^((?:-\w|--?[\w][\w-]*|/\w)(?:[ =][<\w\[][^\s,]*)?(?:, (?:-\w|--?[\w][\w-]*|/\w)(?:[ =][<\w\[][^\s,]*)?)*)(?:  +(\S.*))?$"
        );
        let mut defs = Vec::new();
        let mut at = i;
        while let Some(c) = lines.get(at).and_then(|l| option.captures(l)) {
            let text = c.get(2).map(|m| m.as_str());
            let next = lines.get(at + 1).copied().unwrap_or("");
            if text.is_none() && !next.starts_with(' ') {
                break;
            }
            let (mut body, end) = indented(lines, at + 1);
            body.insert(0, text.unwrap_or(""));
            let term = c.get(1).map_or("", |m| m.as_str());
            defs.push(Definition {
                term: vec![Run::code(term)],
                blocks: self.blocks(&body, depth + 1),
            });
            at = skip_blank(lines, end);
        }
        if defs.is_empty() {
            return None;
        }
        out.push(Block::Definitions(defs));
        Some(at)
    }

    fn definition_list(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> usize {
        let mut defs = Vec::new();
        let mut at = i;
        while let (Some(term), Some(next)) = (lines.get(at), lines.get(at + 1)) {
            if term.is_empty()
                || term.starts_with(' ')
                || !next.starts_with(' ')
                || *term == ".."
                || term.starts_with(".. ")
                || (at > i && (bullet(term).is_some() || field(term).is_some()))
            {
                break;
            }
            let (body, end) = indented(lines, at + 1);
            defs.push(Definition {
                term: self.inline(term),
                blocks: self.blocks(&body, depth + 1),
            });
            at = skip_blank(lines, end);
        }
        out.push(Block::Definitions(defs));
        at
    }

    /// A `..` block: a target, a footnote, a substitution, a directive, or a
    /// comment.
    fn explicit(&mut self, lines: &[&str], i: usize, depth: usize, out: &mut Vec<Block>) -> usize {
        let first = lines[i].strip_prefix("..").unwrap_or_default().trim_start();
        let (body, next) = if first.is_empty() && lines.get(i + 1).is_none_or(|l| l.is_empty()) {
            // An empty comment ends what came before it and takes nothing.
            (Vec::new(), i + 1)
        } else {
            indented(lines, i + 1)
        };
        if first.starts_with("__:") || first.starts_with('|') {
            return next;
        }
        if let Some((name, address)) = target(first) {
            if address.trim().is_empty() {
                out.push(Block::Anchor(make_id(&name)));
            }
            return next;
        }
        if let Some((label, text)) = first
            .strip_prefix('[')
            .and_then(|r| r.split_once(']'))
            .filter(|(l, t)| is_note_label(l) && (t.is_empty() || t.starts_with(' ')))
        {
            let mut body = body;
            body.insert(0, text.trim_start());
            out.push(Block::Footnote {
                label: label.to_string(),
                blocks: self.blocks(&body, depth + 1),
            });
            return next;
        }
        if let Some((name, arg)) = first.split_once("::").filter(|(n, a)| {
            !n.is_empty()
                && (a.is_empty() || a.starts_with(' '))
                && n.chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '+'))
        }) {
            let d = Directive::new(name, arg.trim(), &body);
            self.directive(&d, depth, out);
            return next;
        }
        let mut text = vec![first];
        text.extend(body);
        let text = text.join("\n").trim().to_string();
        if !text.is_empty() {
            out.push(Block::Comment(text));
        }
        next
    }

    fn directive(&mut self, d: &Directive, depth: usize, out: &mut Vec<Block>) {
        let name = d.name.strip_prefix("rst-class").map_or(d.name, |_| "class");
        match name {
            "note" | "tip" | "warning" | "attention" | "caution" | "danger" | "error" | "hint"
            | "important" | "seealso" | "todo" => {
                let mut title = name.to_string();
                if name == "seealso" {
                    title = "See also".into();
                } else if let Some(c) = title.get_mut(..1) {
                    c.make_ascii_uppercase();
                }
                out.push(lead_in(&title));
                out.extend(self.blocks(&d.whole(), depth + 1));
            }
            "admonition" | "topic" | "sidebar" | "rubric" | "dropdown" | "tab-item" | "card"
            | "tab" | "details" | "collapse" | "centered" => {
                self.titled(d, depth, out);
            }
            "versionadded" | "versionchanged" | "deprecated" | "versionremoved" => {
                let what = match name {
                    "versionadded" => "Added in version",
                    "versionchanged" => "Changed in version",
                    "versionremoved" => "Removed in version",
                    _ => "Deprecated since version",
                };
                // The argument is the version, the rest of its line the text.
                let (version, rest) = d.arg.split_once(' ').unwrap_or((&d.arg, ""));
                let mut body = vec![rest];
                body.extend(d.more.iter().copied());
                body.push("");
                body.extend(d.content.iter().copied());
                let mut blocks = self.blocks(&body, depth + 1);
                let stop = if blocks.is_empty() { "." } else { ":" };
                let mut runs = vec![Run {
                    fmt: ITALIC,
                    ..Run::text(format!("{what} {version}{stop}"))
                }];
                if let Some(Block::Para(first)) = blocks.first_mut() {
                    runs.push(Run::text(" "));
                    runs.append(first);
                    *first = runs;
                } else {
                    blocks.insert(0, Block::Para(runs));
                }
                out.extend(blocks);
            }
            "code-block" | "code" | "sourcecode" | "prompt" | "parsed-literal" | "ipython"
            | "jupyter-execute" | "testcode" | "doctest" | "testoutput" | "productionlist" => {
                let language = match name {
                    "code-block" | "code" | "sourcecode" | "prompt" if !d.arg.is_empty() => {
                        d.arg.split_whitespace().next().map(str::to_string)
                    }
                    "doctest" | "testcode" | "ipython" | "jupyter-execute" => Some("python".into()),
                    "parsed-literal" | "testoutput" | "productionlist" => None,
                    _ => self.language.clone(),
                };
                let mut text = d.content.join("\n");
                if name == "parsed-literal" {
                    let lines = if d.content.is_empty() {
                        d.whole()
                    } else {
                        d.content.clone()
                    };
                    let lines: Vec<String> = lines.iter().map(|l| plain(&self.inline(l))).collect();
                    text = lines.join("\n");
                }
                let caption = d
                    .option("caption")
                    .map(|c| self.inline(&c))
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    out.push(Block::Code {
                        text,
                        language,
                        caption,
                    });
                }
            }
            "highlight" => {
                self.language = Some(d.arg.clone()).filter(|l| !l.is_empty() && l != "none")
            }
            "math" => {
                if let Some(label) = d.option("label").or_else(|| d.option("name")) {
                    out.push(Block::Anchor(make_id(&label)));
                }
                // Each paragraph is a formula of its own.
                for part in d.whole().split(|l| l.is_empty()) {
                    let tex = part.join("\n").trim().to_string();
                    if !tex.is_empty() {
                        out.push(Block::Math(tex));
                    }
                }
            }
            "image" | "figure" | "thumbnail" => {
                let src: String = d.arg.split_whitespace().collect();
                let content = self.blocks(&d.content, depth + 1);
                let mut content = content.into_iter().peekable();
                let caption = match content.peek() {
                    Some(Block::Para(runs)) => {
                        let runs = runs.clone();
                        content.next();
                        runs
                    }
                    _ => Vec::new(),
                };
                self.name_labels(out, &plain(&normalize(&caption)));
                if let Some(name) = d.option("name") {
                    out.push(Block::Anchor(make_id(&name)));
                }
                out.push(Block::Picture {
                    src,
                    alt: d.option("alt").unwrap_or_default(),
                    caption,
                });
                out.extend(content);
            }
            "table" | "list-table" | "csv-table" | "flat-table" => self.table(d, depth, out),
            "toctree" => {
                // The entries are all an index page has to say.
                if let Some(caption) = d.option("caption") {
                    out.push(lead_in(&caption));
                }
                let items: Vec<Item> = d
                    .content
                    .iter()
                    .filter(|l| !l.is_empty())
                    .map(|l| {
                        let text = match split_target(l) {
                            Some((text, _)) => text,
                            None => l.trim().to_string(),
                        };
                        Item {
                            blocks: vec![Block::Para(vec![Run::text(text)])],
                            ..Item::default()
                        }
                    })
                    .collect();
                if !items.is_empty() && d.option("hidden").is_none() {
                    out.push(Block::List {
                        ordered: false,
                        items,
                    });
                }
            }
            "include" | "literalinclude" | "mdinclude" => {
                eprintln!(
                    "warning: {}: `.. {}:: {}` is not followed",
                    self.name, d.name, d.arg
                );
            }
            "role" => {
                let (name, base) = match d.arg.split_once('(') {
                    Some((n, b)) => (n.trim(), b.trim_end_matches(')').trim()),
                    None => (d.arg.as_str(), ""),
                };
                let role = match base {
                    "code" | "literal" => Role::Code,
                    "raw" => Role::Raw,
                    _ => Role::Plain,
                };
                self.roles.insert(name.to_string(), role);
            }
            // Instructions to the writer, other formats' markup, and lists a
            // build generates.
            "contents"
            | "index"
            | "meta"
            | "default-role"
            | "sectnum"
            | "section-numbering"
            | "raw"
            | "tabularcolumns"
            | "currentmodule"
            | "currentclass"
            | "py:currentmodule"
            | "py:currentclass"
            | "default-domain"
            | "header"
            | "footer"
            | "title"
            | "target-notes"
            | "restructuredtext-test-directive"
            | "graphviz"
            | "digraph"
            | "graph"
            | "uml"
            | "plot"
            | "testsetup"
            | "testcleanup"
            | "sectionauthor"
            | "codeauthor"
            | "only-suppress" => {
                if matches!(name, "graphviz" | "digraph" | "graph" | "uml" | "plot")
                    && !d.content.is_empty()
                {
                    // A drawing's source is what there is of it here.
                    out.push(Block::Code {
                        text: d.content.join("\n"),
                        language: None,
                        caption: Vec::new(),
                    });
                }
            }
            // Wrappers whose argument is a class name, a condition or a
            // column count rather than text.
            "class" | "container" | "only" | "compound" | "epigraph" | "highlights"
            | "pull-quote" | "tab-set" | "tabs" | "grid" | "grid-item" | "grid-item-card"
            | "hlist" | "ifconfig" | "line-block" | "glossary" | "div"
                if name != "class" || d.content.is_empty() || !is_object(&d.arg) =>
            {
                let body = match name {
                    "epigraph" | "highlights" | "pull-quote" | "compound" | "line-block" => {
                        d.whole()
                    }
                    _ => d.content.clone(),
                };
                out.extend(self.blocks(&body, depth + 1));
            }
            _ if d.arg.is_empty() => out.extend(self.blocks(&d.whole(), depth + 1)),
            _ => {
                let object = name.contains(':')
                    || name.starts_with("auto")
                    || matches!(
                        name,
                        "class"
                            | "function"
                            | "method"
                            | "attribute"
                            | "data"
                            | "exception"
                            | "module"
                            | "option"
                            | "envvar"
                            | "confval"
                            | "describe"
                            | "object"
                            | "program"
                            | "decorator"
                            | "staticmethod"
                            | "classmethod"
                            | "macro"
                            | "type"
                            | "member"
                            | "property"
                            | "setting"
                            | "program-output"
                    );
                if !object {
                    self.titled(d, depth, out);
                    return;
                }
                // One description for several signatures, a line each; one
                // with a bracket open goes on over the next line.
                let mut signatures: Vec<String> = Vec::new();
                for line in std::iter::once(d.arg.as_str()).chain(d.more.iter().copied()) {
                    let line = line.trim().trim_end_matches('\\').trim_end();
                    match signatures
                        .last_mut()
                        .filter(|s| s.matches(['(', '[']).count() > s.matches([')', ']']).count())
                    {
                        Some(open) => *open = format!("{open} {line}"),
                        None => signatures.push(line.to_string()),
                    }
                }
                let last = signatures.len() - 1;
                let mut blocks = self.blocks(&d.content, depth + 1);
                let defs = signatures
                    .iter()
                    .enumerate()
                    .map(|(n, s)| Definition {
                        term: vec![Run::code(s.as_str())],
                        blocks: if n == last {
                            std::mem::take(&mut blocks)
                        } else {
                            Vec::new()
                        },
                    })
                    .collect();
                out.push(Block::Definitions(defs));
            }
        }
    }

    /// A directive whose argument is its title.
    fn titled(&mut self, d: &Directive, depth: usize, out: &mut Vec<Block>) {
        let mut title = vec![d.arg.as_str()];
        title.extend(d.more.iter().copied());
        let mut runs = self.inline(&title.join(" "));
        for run in &mut runs {
            if run.kind == RunKind::Text {
                run.fmt.bold = true;
            }
        }
        if !runs.is_empty() {
            out.push(Block::Para(runs));
        }
        out.extend(self.blocks(&d.content, depth + 1));
    }

    fn table(&mut self, d: &Directive, depth: usize, out: &mut Vec<Block>) {
        let mut title = vec![d.arg.as_str()];
        title.extend(d.more.iter().copied());
        let caption = self.inline(&title.join(" "));
        self.name_labels(out, &plain(&normalize(&caption)));
        let number = |name: &str| {
            d.option(name)
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0)
        };
        let (header_rows, stubs) = (number("header-rows"), number("stub-columns"));
        let rows: Vec<Vec<Vec<Block>>> = match d.name {
            "table" => {
                let mut inner = self.blocks(&d.content, depth + 1);
                if let Some(Block::Table { caption: c, .. }) =
                    inner.iter_mut().find(|b| matches!(b, Block::Table { .. }))
                {
                    *c = caption;
                }
                out.extend(inner);
                return;
            }
            "csv-table" => {
                if let Some(file) = d.option("file").or_else(|| d.option("url")) {
                    eprintln!("warning: {}: csv-table file {file} is not read", self.name);
                }
                let delimiter = match d.option("delim").as_deref() {
                    Some("tab") => '\t',
                    Some("space") => ' ',
                    Some(s) => s.chars().next().unwrap_or(','),
                    None => ',',
                };
                let mut rows = Vec::new();
                if let Some(header) = d.option("header") {
                    rows.extend(csv_rows(&header, delimiter));
                }
                rows.extend(csv_rows(&d.content.join("\n"), delimiter));
                rows.into_iter()
                    .map(|row| {
                        row.iter()
                            .map(|cell| {
                                let lines: Vec<&str> = cell.lines().map(str::trim).collect();
                                self.blocks(&lines, depth + 1)
                            })
                            .collect()
                    })
                    .collect()
            }
            _ => {
                let inner = self.blocks(&d.content, depth + 1);
                let Some(Block::List { items, .. }) = inner.into_iter().next() else {
                    return;
                };
                items
                    .into_iter()
                    .filter_map(|row| {
                        row.blocks.into_iter().find_map(|b| match b {
                            Block::List { items, .. } => {
                                Some(items.into_iter().map(|i| i.blocks).collect())
                            }
                            _ => None,
                        })
                    })
                    .collect()
            }
        };
        let header_rows = header_rows + usize::from(d.option("header").is_some());
        let cells = rows
            .into_iter()
            .enumerate()
            .flat_map(|(r, row)| {
                row.into_iter().enumerate().map(move |(c, blocks)| Cell {
                    row: r,
                    col: c,
                    row_span: 1,
                    col_span: 1,
                    header: r < header_rows,
                    row_header: c < stubs,
                    blocks,
                })
            })
            .collect::<Vec<_>>();
        if !cells.is_empty() {
            out.push(Block::Table { cells, caption });
        }
    }

    /// A grid table, read as docutils does: cells found from their corners.
    /// `None` when the drawing does not close.
    fn grid_table(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> Option<usize> {
        let n = lines[i..]
            .iter()
            .take_while(|l| l.starts_with(['+', '|']))
            .count();
        let mut rows: Vec<Vec<char>> = lines[i..i + n].iter().map(|l| columns(l)).collect();
        let width = rows[0].len();
        let border = |r: &Vec<char>| r.iter().all(|c| matches!(c, '+' | '-'));
        if n < 3 || !border(&rows[0]) || !border(&rows[n - 1]) {
            return None;
        }
        for row in &mut rows {
            if row.len() > width {
                return None;
            }
            row.resize(width, ' ');
        }
        // `+===+` closes the header.
        let mut header_end = None;
        for (r, row) in rows.iter_mut().enumerate() {
            if row.iter().all(|c| matches!(c, '+' | '=')) && header_end.is_none() {
                header_end = Some(r);
                for c in row.iter_mut().filter(|c| **c == '=') {
                    *c = '-';
                }
            }
        }
        let found = grid_cells(&rows)?;
        let mut row_lines: Vec<usize> = found.iter().flat_map(|c| [c.0, c.2]).collect();
        let mut col_lines: Vec<usize> = found.iter().flat_map(|c| [c.1, c.3]).collect();
        for v in [&mut row_lines, &mut col_lines] {
            v.sort_unstable();
            v.dedup();
        }
        let place = |v: &[usize], x: usize| v.binary_search(&x).unwrap_or(0);
        let mut cells = Vec::with_capacity(found.len());
        for (top, left, bottom, right) in found {
            let text: Vec<String> = rows[top + 1..bottom]
                .iter()
                .map(|r| {
                    let s: String = r[left + 1..right].iter().filter(|c| **c != WIDE).collect();
                    s.trim_end().to_string()
                })
                .collect();
            let (row, col) = (place(&row_lines, top), place(&col_lines, left));
            cells.push(Cell {
                row,
                col,
                row_span: place(&row_lines, bottom) - row,
                col_span: place(&col_lines, right) - col,
                header: header_end.is_some_and(|h| top < h),
                row_header: false,
                blocks: self.cell(&text, depth),
            });
        }
        cells.sort_by_key(|c| (c.row, c.col));
        out.push(Block::Table {
            cells,
            caption: Vec::new(),
        });
        Some(i + n)
    }

    /// A cell's lines, their common indentation removed.
    fn cell(&mut self, lines: &[String], depth: usize) -> Vec<Block> {
        let indent = lines
            .iter()
            .filter(|l| !l.is_empty())
            .map(|l| indent_of(l))
            .min()
            .unwrap_or(0);
        let lines: Vec<&str> = lines.iter().map(|l| dedent(l, indent)).collect();
        self.blocks(&lines, depth + 1)
    }

    /// A simple table: `====  ====` borders, columns by position, a line with
    /// an empty first column going on with the row above it.
    fn simple_table(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        out: &mut Vec<Block>,
    ) -> Option<usize> {
        let spans = column_spans(lines[i], '=');
        if spans.len() < 2 {
            return None;
        }
        // The table ends at a border with nothing under it.
        let mut borders = Vec::new();
        for (k, line) in lines.iter().enumerate().skip(i + 1) {
            if is_simple_border(line) && column_spans(line, '=').len() == spans.len() {
                borders.push(k);
                if lines.get(k + 1).is_none_or(|l| l.is_empty()) {
                    break;
                }
            }
        }
        let end = *borders.last()?;
        let header_end = (borders.len() > 1).then(|| borders[0]);
        let mut rows: Vec<SimpleRow> = Vec::new();
        for (k, line) in lines.iter().enumerate().take(end).skip(i + 1) {
            if borders.binary_search(&k).is_ok() {
                continue;
            }
            let chars = columns(line);
            if !line.is_empty() && line.chars().all(|c| matches!(c, '-' | ' ' | '=')) {
                // A span underline: which columns the cells above it cover.
                let under = column_spans(line, if line.contains('=') { '=' } else { '-' });
                if let Some(row) = rows.last_mut() {
                    row.regroup(&under, &spans);
                }
                continue;
            }
            let first: String = column_text(&chars, spans[0], spans.get(1).map(|s| s.0));
            if first.is_empty()
                && rows
                    .last()
                    .is_some_and(|r| r.header == header_end.is_some_and(|h| k < h))
            {
                if let Some(row) = rows.last_mut() {
                    row.lines.push(chars);
                }
                continue;
            }
            rows.push(SimpleRow {
                header: header_end.is_some_and(|h| k < h),
                lines: vec![chars],
                groups: spans.iter().enumerate().map(|(c, s)| (c, 1, s.0)).collect(),
            });
        }
        let mut cells = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            for (g, (col, span, start)) in row.groups.iter().enumerate() {
                let next = row.groups.get(g + 1).map(|n| n.2);
                let text: Vec<String> = row
                    .lines
                    .iter()
                    .map(|l| column_slice(l, *start, next))
                    .collect();
                cells.push(Cell {
                    row: r,
                    col: *col,
                    row_span: 1,
                    col_span: *span,
                    header: row.header,
                    row_header: false,
                    blocks: self.cell(&text, depth),
                });
            }
        }
        out.push(Block::Table {
            cells,
            caption: Vec::new(),
        });
        Some(end + 1)
    }

    /// Put every link's address in place, number the footnotes that number
    /// themselves, and give a `:ref:` its block's title.
    fn resolve(&mut self, blocks: &mut [Block]) {
        let mut taken: Vec<String> = Vec::new();
        visit_blocks(blocks, &mut |b| {
            if let Block::Footnote { label, .. } = b {
                if !label.starts_with(['#', '*']) {
                    taken.push(label.clone());
                }
            }
        });
        let mut next = 1;
        let mut symbols = "*†‡§¶#".chars().cycle();
        let mut named: HashMap<String, String> = HashMap::new();
        let mut auto: Vec<String> = Vec::new();
        let mut starred: Vec<String> = Vec::new();
        visit_blocks(blocks, &mut |b| {
            let Block::Footnote { label, .. } = b else {
                return;
            };
            if label == "*" {
                let symbol = symbols.next().unwrap_or('*').to_string();
                starred.push(symbol.clone());
                *label = symbol;
            } else if let Some(name) = label.strip_prefix('#') {
                while taken.contains(&next.to_string()) {
                    next += 1;
                }
                let number = next.to_string();
                next += 1;
                if name.is_empty() {
                    auto.push(number.clone());
                } else {
                    named.insert(normal_name(name), number.clone());
                }
                *label = number;
            } else {
                named.insert(normal_name(label), label.clone());
            }
        });
        let (mut auto, mut starred) = (auto.into_iter(), starred.into_iter());
        let mut anonymous = std::mem::take(&mut self.anonymous).into_iter();
        visit_runs(blocks, &mut |run| {
            let Some(href) = run.href.take() else { return };
            if let Some(name) = href.strip_prefix(REF) {
                run.href = self.address(name, 0);
            } else if let Some(name) = href.strip_prefix(WORD) {
                run.href = self.address(name, 0);
                if run.href.is_none() {
                    run.text.push('_');
                }
            } else if let Some(name) = href.strip_prefix(LABEL) {
                let id = make_id(name);
                if let Some(title) = self.titles.get(&id).filter(|t| !t.is_empty()) {
                    run.text.clone_from(title);
                }
                if self.targets.contains_key(name) || self.titles.contains_key(&id) {
                    run.href = Some(format!("#{id}"));
                }
            } else if href == ANONYMOUS {
                run.href = anonymous.next().and_then(|a| self.follow(&a, 0));
            } else if let Some(label) = href.strip_prefix(NOTE) {
                let label = match label {
                    "#" => auto.next(),
                    "*" => starred.next(),
                    _ => named
                        .get(&normal_name(label.trim_start_matches('#')))
                        .cloned(),
                };
                if let Some(label) = label {
                    run.text = format!("[{label}]");
                    run.href = Some(format!("#{}", footnote_id(&label)));
                }
            } else {
                run.href = Some(href);
            }
        });
    }

    fn address(&self, name: &str, depth: usize) -> Option<String> {
        if let Some(address) = self.targets.get(name) {
            if address.is_empty() {
                return Some(format!("#{}", make_id(name)));
            }
            return self.follow(address, depth);
        }
        self.sections.get(name).map(|id| format!("#{id}"))
    }

    /// An address as written: `name_` names another target.
    fn follow(&self, address: &str, depth: usize) -> Option<String> {
        if let Some(name) = address
            .strip_suffix('_')
            .filter(|n| depth < 8 && !n.ends_with('\\') && !n.contains("://") && !n.contains('/'))
        {
            return self.address(&normal_name(name.trim_matches('`')), depth + 1);
        }
        Some(address.replace("\\_", "_"))
    }

    fn inline(&mut self, text: &str) -> Vec<Run> {
        let mut i = Inline {
            c: text.chars().collect(),
            i: 0,
            buf: String::new(),
            out: Vec::new(),
            unclosed: Vec::new(),
            p: self,
        };
        i.run();
        i.out
    }

    fn substitute(&mut self, name: &str) -> Option<Vec<Run>> {
        let s = self.substitutions.get(&normal_name(name))?.clone();
        match s.directive.as_str() {
            "replace" if self.expanding < 8 => {
                self.expanding += 1;
                let runs = self.inline(&s.arg);
                self.expanding -= 1;
                Some(runs)
            }
            "image" => Some(vec![Run::image(s.arg, s.alt)]),
            "unicode" => {
                let text = s.arg.split(".. ").next().unwrap_or_default();
                let mut out = String::new();
                for word in text.split_whitespace() {
                    let code = ["0x", "U+", "u+", "\\u", "\\x", "x"]
                        .iter()
                        .find_map(|p| word.strip_prefix(p))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| word.parse().ok())
                        .and_then(char::from_u32);
                    match code {
                        Some(c) => out.push(c),
                        None => out.push_str(word),
                    }
                }
                Some(vec![Run::text(out)])
            }
            _ => None,
        }
    }
}

/// `_name: address` / ``_`a name`: address`` of an explicit target.
fn target(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('_')?;
    if let Some(rest) = rest.strip_prefix('`') {
        let (name, rest) = rest.split_once('`')?;
        return Some((name.to_string(), rest.strip_prefix(':')?));
    }
    // A colon in the name is escaped; the one that ends it has a blank or
    // nothing after it.
    let mut name = String::new();
    let mut chars = rest.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => name.extend(chars.next().map(|(_, c)| c)),
            ':' => {
                let after = rest.get(at + 1..).unwrap_or_default();
                if after.is_empty() || after.starts_with(' ') {
                    return (!name.is_empty()).then_some((name, after));
                }
                name.push(c);
            }
            _ => name.push(c),
        }
    }
    None
}

fn is_note_label(label: &str) -> bool {
    !label.is_empty()
        && (label == "*"
            || label
                .strip_prefix('#')
                .unwrap_or(label)
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+')))
}

/// Whether a `class::` argument is a Python class's signature rather than
/// the style docutils' directive of that name takes.
fn is_object(arg: &str) -> bool {
    arg.contains(['(', '.']) || arg.chars().next().is_some_and(char::is_uppercase)
}

struct Directive<'a> {
    name: &'a str,
    arg: String,
    /// The argument's further lines.
    more: Vec<&'a str>,
    options: Vec<(String, String)>,
    content: Vec<&'a str>,
}

impl<'a> Directive<'a> {
    fn new(name: &'a str, arg: &'a str, body: &[&'a str]) -> Self {
        let mut d = Directive {
            name,
            arg: arg.to_string(),
            more: Vec::new(),
            options: Vec::new(),
            content: Vec::new(),
        };
        let mut i = 0;
        while let Some(line) = body.get(i).filter(|l| !l.is_empty() && field(l).is_none()) {
            d.more.push(line);
            i += 1;
        }
        while let Some((name, value)) = body.get(i).and_then(|l| field(l)) {
            i += 1;
            let mut value = value.to_string();
            while let Some(line) = body.get(i).filter(|l| l.starts_with(' ')) {
                value.push('\n');
                value.push_str(line.trim());
                i += 1;
            }
            d.options.push((name, value));
        }
        let rest = body.get(i..).unwrap_or_default();
        let blank = rest.iter().take_while(|l| l.is_empty()).count();
        d.content = rest.get(blank..).unwrap_or_default().to_vec();
        d
    }

    fn option(&self, name: &str) -> Option<String> {
        self.options
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.trim().to_string())
    }

    /// The argument and the content as one text: a directive that takes no
    /// argument, whose first line is already its body.
    fn whole(&self) -> Vec<&str> {
        let mut lines = vec![self.arg.as_str()];
        lines.extend(self.more.iter().copied());
        lines.push("");
        lines.extend(self.content.iter().copied());
        lines
    }
}

/// The line after the paragraph `lines[i]` opens: a blank line ends it, and
/// so does an indented one.
fn paragraph_end(lines: &[&str], i: usize, at_indent: bool) -> usize {
    let n = lines[i..]
        .iter()
        .take_while(|l| !(l.is_empty() || at_indent && l.starts_with(' ')))
        .count();
    i + n.max(1)
}

fn skip_blank(lines: &[&str], i: usize) -> usize {
    i + lines[i.min(lines.len())..]
        .iter()
        .take_while(|l| l.is_empty())
        .count()
}

/// The indented lines from `i` on — blank ones between them too — without
/// their common indentation, and the line after them.
fn indented<'a>(lines: &[&'a str], i: usize) -> (Vec<&'a str>, usize) {
    let mut end = i;
    let mut last = i;
    while let Some(line) = lines.get(end) {
        if line.starts_with(' ') {
            last = end + 1;
        } else if !line.is_empty() {
            break;
        }
        end += 1;
    }
    let body = lines.get(i..last).unwrap_or_default();
    let indent = body
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| indent_of(l))
        .min()
        .unwrap_or(0);
    (body.iter().map(|l| dedent(l, indent)).collect(), last)
}

/// A list item's text: its own line from `offset` on, and the lines indented
/// as far.
fn item_body<'a>(lines: &[&'a str], i: usize, offset: usize) -> (Vec<&'a str>, usize) {
    let mut body = vec![lines[i].get(offset..).unwrap_or_default()];
    let mut end = i + 1;
    let mut last = end;
    while let Some(line) = lines.get(end) {
        if line.is_empty() {
            body.push("");
        } else if line.starts_with(' ') {
            body.push(dedent(line, offset));
            last = end + 1;
        } else {
            break;
        }
        end += 1;
    }
    body.truncate(last - i);
    (body, last)
}

/// A bullet and the offset of the text after it.
fn bullet(line: &str) -> Option<(char, usize)> {
    let c = line.chars().next()?;
    if !matches!(c, '*' | '+' | '-' | '•' | '‣' | '⁃') {
        return None;
    }
    let rest = line.strip_prefix(c)?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| (c, c.len_utf8() + indent_of(rest)))
}

/// `:name: value`.
fn field(line: &str) -> Option<(String, &str)> {
    let rest = line.strip_prefix(':')?;
    if rest.starts_with([' ', ':']) {
        return None;
    }
    let mut name = String::new();
    let mut chars = rest.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => name.extend(chars.next().map(|(_, c)| c)),
            '`' => return None,
            ':' => {
                let after = rest.get(at + 1..).unwrap_or_default();
                if after.is_empty() || after.starts_with(' ') {
                    return Some((name, after.trim_start()));
                }
                name.push(c);
            }
            _ => name.push(c),
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Auto,
    Decimal,
    Alpha,
    Roman,
}

#[derive(Debug)]
struct Enumerator {
    kind: Kind,
    ordinal: usize,
    label: String,
    open: bool,
    close: char,
    offset: usize,
    /// The item's place in the list says its number.
    numbered: bool,
}

impl Enumerator {
    /// Whether this is the item after `prev`: the same form, the next
    /// ordinal. A letter that is also a roman numeral is read as the list has
    /// it.
    fn follow(&mut self, prev: &Enumerator) -> bool {
        if (self.open, self.close) != (prev.open, prev.close) {
            return false;
        }
        if self.kind == Kind::Auto {
            self.kind = prev.kind;
            self.ordinal = prev.ordinal + 1;
            self.label = match prev.kind {
                Kind::Alpha => letters(self.ordinal),
                Kind::Roman => roman(self.ordinal),
                _ => self.ordinal.to_string(),
            };
            if prev.label.chars().next().is_some_and(char::is_uppercase) {
                self.label = self.label.to_uppercase();
            }
            return true;
        }
        if prev.kind == Kind::Roman && self.kind != Kind::Decimal {
            self.kind = Kind::Roman;
            self.ordinal = roman_value(&self.label).unwrap_or(0);
        }
        let case = |s: &str| s.chars().next().is_some_and(char::is_uppercase);
        self.kind == prev.kind
            && self.ordinal == prev.ordinal + 1
            && (self.kind == Kind::Decimal || case(&self.label) == case(&prev.label))
    }

    fn marker(&self) -> String {
        match self.kind {
            Kind::Decimal | Kind::Auto => format!("{}.", self.ordinal),
            _ => {
                let open = if self.open { "(" } else { "" };
                format!("{open}{}{}", self.label, self.close)
            }
        }
    }
}

/// A roman numeral's value.
fn roman_value(s: &str) -> Option<usize> {
    let value = |c: char| {
        Some(match c.to_ascii_lowercase() {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return None,
        })
    };
    let digits: Vec<usize> = s.chars().map(value).collect::<Option<_>>()?;
    // A smaller digit before a larger one is taken off it.
    let (mut total, mut less) = (0usize, 0usize);
    for (i, d) in digits.iter().enumerate() {
        match digits.get(i + 1) {
            Some(next) if next > d => less += d,
            _ => total += d,
        }
    }
    total.checked_sub(less)
}

fn enumerator(line: &str) -> Option<Enumerator> {
    let c =
        cached_regex!(r"^(\(?)([0-9]{1,9}|[A-Za-z]|[ivxlcdm]{2,12}|[IVXLCDM]{2,12}|#)([.)])( +|$)")
            .captures(line)?;
    let label = c[2].to_string();
    let open = !c[1].is_empty();
    let close = if &c[3] == ")" { ')' } else { '.' };
    if open && close == '.' {
        return None;
    }
    let (kind, ordinal) = if label == "#" {
        (Kind::Auto, 1)
    } else if let Ok(n) = label.parse() {
        (Kind::Decimal, n)
    } else if let (Some(letter), 1) = (label.bytes().next(), label.len()) {
        let first = if letter.is_ascii_uppercase() {
            b'A'
        } else {
            b'a'
        };
        (Kind::Alpha, usize::from(letter - first) + 1)
    } else {
        (Kind::Roman, roman_value(&label)?)
    };
    Some(Enumerator {
        kind,
        ordinal,
        label,
        open,
        close,
        offset: c[0].len(),
        numbered: false,
    })
}

/// docutils' test for an item against a sentence that opens like one (`A.
/// Einstein was …`): the next line is blank, indented, or another item.
fn opens_item(e: &Enumerator, next: &str) -> bool {
    next.is_empty()
        || next.starts_with(' ')
        || enumerator(next).is_some_and(|mut n| {
            n.label == "#" || n.follow(e) || (e.label == "i" && n.label == "ii")
        })
}

/// A column a wide character covers besides its own, so that a table drawn
/// over Chinese or Japanese text keeps its columns.
const WIDE: char = '\u{0}';

fn columns(line: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(line.len());
    for c in line.chars() {
        out.push(c);
        if matches!(c as u32,
            0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0xa4cf | 0xac00..=0xd7a3
            | 0xf900..=0xfaff | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6
            | 0x1f300..=0x1f64f | 0x1f900..=0x1f9ff | 0x20000..=0x3fffd)
        {
            out.push(WIDE);
        }
    }
    out
}

/// `(top, left, bottom, right)` of a grid table's cells — docutils'
/// `GridTableParser`: from each corner right along the edge, down, and back.
fn grid_cells(rows: &[Vec<char>]) -> Option<Vec<(usize, usize, usize, usize)>> {
    let (bottom, right) = (rows.len() - 1, rows[0].len() - 1);
    // What the search may cost: a drawing of crosses alone would otherwise
    // take the cube of its size.
    let mut budget = 200 * rows.len() * rows[0].len() + 10_000;
    let mut done = vec![0usize; right + 1];
    let mut corners = std::collections::BTreeSet::from([(0usize, 0usize)]);
    let mut cells = Vec::new();
    while let Some((top, left)) = corners.pop_first() {
        if top == bottom || left == right || (top > 0 && top < done[left]) {
            continue;
        }
        if top > 0 && done[left] > top {
            continue;
        }
        let Some((b, r)) = scan_cell(rows, top, left, &mut budget)? else {
            continue;
        };
        for d in &mut done[left..r] {
            *d = b;
        }
        cells.push((top, left, b, r));
        corners.insert((top, r));
        corners.insert((b, left));
    }
    // Every column filled down to the last line, or the drawing is broken.
    (done[..right].iter().all(|d| *d == bottom) && !cells.is_empty()).then_some(cells)
}

/// The smallest closed box at a corner: `Some(None)` when there is none,
/// `None` when the search is over its budget.
fn scan_cell(
    rows: &[Vec<char>],
    top: usize,
    left: usize,
    budget: &mut usize,
) -> Option<Option<(usize, usize)>> {
    if rows[top][left] != '+' {
        return Some(None);
    }
    for right in left + 1..rows[top].len() {
        match rows[top][right] {
            '+' => {}
            '-' => continue,
            _ => return Some(None),
        }
        for bottom in top + 1..rows.len() {
            *budget = budget.checked_sub(1)?;
            match rows[bottom][right] {
                '+' => {}
                '|' => continue,
                _ => break,
            }
            *budget = budget.checked_sub(right - left + bottom - top)?;
            let floor = rows[bottom][left] == '+'
                && rows[bottom][left..=right]
                    .iter()
                    .all(|c| matches!(c, '+' | '-'));
            let wall = rows[top..=bottom]
                .iter()
                .all(|r| matches!(r[left], '+' | '|'));
            if floor && wall {
                return Some(Some((bottom, right)));
            }
        }
    }
    Some(None)
}

/// A simple table's row: its lines, and its cells as `(column, columns
/// spanned, where the text starts)`.
struct SimpleRow {
    header: bool,
    lines: Vec<Vec<char>>,
    groups: Vec<(usize, usize, usize)>,
}

impl SimpleRow {
    fn regroup(&mut self, under: &[(usize, usize)], spans: &[(usize, usize)]) {
        let groups: Vec<(usize, usize, usize)> = under
            .iter()
            .filter_map(|(start, end)| {
                let inside = |s: &&(usize, usize)| s.0 >= *start && s.0 < *end;
                let first = spans.iter().position(|s| inside(&s))?;
                Some((first, spans.iter().filter(inside).count(), *start))
            })
            .collect();
        if !groups.is_empty() {
            self.groups = groups;
        }
    }
}

fn is_simple_border(line: &str) -> bool {
    line.starts_with("==") && line.contains(' ') && line.chars().all(|c| matches!(c, '=' | ' '))
}

/// The `(start, end)` columns of a border's runs of `mark`.
fn column_spans(line: &str, mark: char) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, c) in line.chars().enumerate() {
        if c != mark {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.1 == i => last.1 += 1,
            _ => out.push((i, i + 1)),
        }
    }
    out
}

fn column_slice(line: &[char], start: usize, end: Option<usize>) -> String {
    let end = end.unwrap_or(line.len()).min(line.len());
    let text: String = line
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .filter(|c| **c != WIDE)
        .collect();
    text.trim_end().to_string()
}

fn column_text(line: &[char], span: (usize, usize), next: Option<usize>) -> String {
    column_slice(line, span.0, next).trim().to_string()
}

/// CSV as `csv-table` takes it: quoted fields may hold the delimiter, line
/// ends and doubled quotes.
fn csv_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let (mut quoted, mut fresh) = (false, true);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    cell.push('"');
                    chars.next();
                }
                '"' => quoted = false,
                _ => cell.push(c),
            }
        } else if c == '"' && fresh {
            quoted = true;
            fresh = false;
        } else if c == delimiter {
            row.push(std::mem::take(&mut cell));
            fresh = true;
        } else if c == '\n' {
            if !row.is_empty() || !cell.trim().is_empty() {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            fresh = true;
        } else if !(fresh && c == ' ') {
            cell.push(c);
            fresh = false;
        }
    }
    if !row.is_empty() || !cell.trim().is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

/// `text <target>` of a role or a phrase reference.
fn split_target(text: &str) -> Option<(String, String)> {
    let inner = text.trim_end().strip_suffix('>')?;
    let (title, target) = inner.rsplit_once('<')?;
    if !(title.is_empty() || title.ends_with([' ', '\n'])) {
        return None;
    }
    let target: String = target.split_whitespace().collect();
    Some((title.trim().to_string(), target))
}

struct Inline<'p> {
    c: Vec<char>,
    i: usize,
    buf: String,
    out: Vec<Run>,
    /// Closing marks looked for and not found: what is not in the rest of the
    /// text from here is not in it from further on, and a paragraph of opening
    /// marks is read in one pass.
    unclosed: Vec<&'static str>,
    p: &'p mut Parser,
}

impl Inline<'_> {
    fn at(&self, k: usize) -> Option<char> {
        self.c.get(k).copied()
    }

    /// docutils' rule for where markup may open: after a blank or an opening
    /// bracket or quote, before something other than a blank.
    fn opens(&self, at: usize, len: usize) -> bool {
        let before = at.checked_sub(1).and_then(|k| self.at(k));
        let after = self.at(at + len);
        let start = before.is_none_or(|c| {
            c.is_whitespace()
                || matches!(c, '\'' | '"' | '(' | '[' | '{' | '<' | '-' | '/' | ':')
                || (!c.is_ascii() && !c.is_alphanumeric())
        });
        let quoted = matches!(
            (before, after),
            (Some('"'), Some('"'))
                | (Some('\''), Some('\''))
                | (Some('('), Some(')'))
                | (Some('['), Some(']'))
                | (Some('{'), Some('}'))
                | (Some('<'), Some('>'))
        );
        start && !quoted && after.is_some_and(|c| !c.is_whitespace())
    }

    fn ends(&self, at: usize) -> bool {
        self.at(at).is_none_or(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '\'' | '"'
                        | ')'
                        | ']'
                        | '}'
                        | '>'
                        | '-'
                        | '/'
                        | '\\'
                        | ':'
                        | '.'
                        | ','
                        | ';'
                        | '!'
                        | '?'
                )
                || (!c.is_ascii() && !c.is_alphanumeric())
        })
    }

    /// Where `mark` closes what opened before `from`.
    fn close(&mut self, from: usize, mark: &'static str, raw: bool) -> Option<usize> {
        if self.unclosed.contains(&mark) {
            return None;
        }
        let m: Vec<char> = mark.chars().collect();
        let mut k = from;
        while k < self.c.len() {
            if !raw && self.c[k] == '\\' {
                k += 2;
                continue;
            }
            if k > from
                && self.c[k..].starts_with(&m)
                && !self.c[k - 1].is_whitespace()
                && (mark == "`"
                    || self.ends(k + m.len())
                    || (mark == "|" && self.at(k + 1) == Some('_')))
            {
                return Some(k);
            }
            k += 1;
        }
        self.unclosed.push(mark);
        None
    }

    fn flush(&mut self) {
        if !self.buf.is_empty() {
            self.out.push(Run::text(std::mem::take(&mut self.buf)));
        }
    }

    fn push(&mut self, run: Run) {
        self.flush();
        self.out.push(run);
    }

    fn slice(&self, from: usize, to: usize) -> String {
        self.c.get(from..to).unwrap_or_default().iter().collect()
    }

    fn styled(&mut self, from: usize, to: usize, fmt: Formatting) {
        let text = unescape(&self.slice(from, to));
        self.push(Run {
            fmt,
            ..Run::text(text)
        });
    }

    fn run(&mut self) {
        while let Some(c) = self.at(self.i) {
            if !self.markup(c) {
                self.buf.push(c);
                self.i += 1;
            }
        }
        self.flush();
    }

    /// Read the construct at the cursor, if `c` opens one.
    fn markup(&mut self, c: char) -> bool {
        let i = self.i;
        match c {
            '\\' => {
                if let Some(next) = self.at(i + 1) {
                    // An escaped blank only separates markup.
                    if !next.is_whitespace() {
                        self.buf.push(next);
                    }
                    self.i += 2;
                    return true;
                }
                false
            }
            '*' if self.at(i + 1) == Some('*') && self.opens(i, 2) => {
                let Some(end) = self.close(i + 2, "**", false) else {
                    self.buf.push_str("**");
                    self.i += 2;
                    return true;
                };
                self.styled(i + 2, end, BOLD);
                self.i = end + 2;
                true
            }
            '*' if self.opens(i, 1) => {
                let Some(end) = self.close(i + 1, "*", false) else {
                    return false;
                };
                self.styled(i + 1, end, ITALIC);
                self.i = end + 1;
                true
            }
            '`' if self.at(i + 1) == Some('`') && self.opens(i, 2) => {
                let Some(end) = self.close(i + 2, "``", true) else {
                    self.buf.push_str("``");
                    self.i += 2;
                    return true;
                };
                let text = self.slice(i + 2, end);
                self.push(Run::code(text));
                self.i = end + 2;
                true
            }
            '`' if self.opens(i, 1) => self.interpreted(i + 1, None),
            ':' => self.role(),
            '|' if self.opens(i, 1) => self.substitution(),
            '_' if self.at(i + 1) == Some('`') && self.opens(i, 2) => {
                let Some(end) = self.close(i + 2, "`", false) else {
                    return false;
                };
                let text = unescape(&self.slice(i + 2, end));
                self.buf.push_str(&text);
                self.i = end + 1;
                true
            }
            '_' => self.word_reference(),
            '[' if self.opens(i, 1) => {
                let close = self.c[i..]
                    .iter()
                    .take(80)
                    .position(|c| *c == ']')
                    .map(|n| i + n);
                let Some(end) = close.filter(|e| self.at(e + 1) == Some('_') && self.ends(e + 2))
                else {
                    return false;
                };
                let label = self.slice(i + 1, end);
                if !is_note_label(&label) {
                    return false;
                }
                self.push(Run {
                    href: Some(format!("{NOTE}{label}")),
                    ..Run::text(format!("[{label}]"))
                });
                self.i = end + 2;
                true
            }
            'h' | 'f' | 'm' if self.opens(i, 0) => self.url(),
            _ => false,
        }
    }

    /// A bare address.
    fn url(&mut self) -> bool {
        let i = self.i;
        let rest = &self.c[i..];
        let scheme = ["https://", "http://", "ftp://", "mailto:"]
            .iter()
            .map(|s| s.chars().collect::<Vec<_>>())
            .find(|s| rest.starts_with(s));
        let Some(scheme) = scheme else { return false };
        let mut end = rest
            .iter()
            .position(|c| c.is_whitespace() || matches!(c, '<' | '>' | '`' | '\\'))
            .unwrap_or(rest.len());
        while end > scheme.len() {
            let open = rest[..end].iter().filter(|c| **c == '(').count();
            let closed = rest[..end].iter().filter(|c| **c == ')').count();
            match rest[end - 1] {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '*' | ']' | '}' => end -= 1,
                ')' if closed > open => end -= 1,
                _ => break,
            }
        }
        if end <= scheme.len() {
            return false;
        }
        let text: String = rest[..end].iter().collect();
        self.push(Run {
            href: Some(text.clone()),
            ..Run::text(text)
        });
        self.i = i + end;
        true
    }

    /// `name_` or `name__` with the name already in the buffer.
    fn word_reference(&mut self) -> bool {
        let i = self.i;
        let anonymous = self.at(i + 1) == Some('_');
        let end = i + 1 + usize::from(anonymous);
        if !self.ends(end) {
            return false;
        }
        let name_len = self
            .buf
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
            .count();
        let Some(start) = i.checked_sub(name_len).filter(|_| name_len > 0) else {
            return false;
        };
        let name = self.slice(start, i);
        if !name.chars().next().is_some_and(char::is_alphanumeric)
            || !name.chars().last().is_some_and(char::is_alphanumeric)
            || !self.buf.ends_with(&name)
            || !self.opens(start, 0)
        {
            return false;
        }
        let keep = self.buf.len() - name.len();
        self.buf.truncate(keep);
        let href = if anonymous {
            ANONYMOUS.to_string()
        } else {
            format!("{WORD}{}", normal_name(&name))
        };
        self.push(Run {
            href: Some(href),
            ..Run::text(name)
        });
        self.i = end;
        true
    }

    fn substitution(&mut self) -> bool {
        let i = self.i;
        let Some(end) = self.close(i + 1, "|", false) else {
            return false;
        };
        let name = self.slice(i + 1, end);
        let Some(mut runs) = self.p.substitute(&name) else {
            return false;
        };
        self.i = end + 1;
        // `|name|_` is a link too.
        if self.at(self.i) == Some('_') {
            self.i += 1;
            let href = if self.at(self.i) == Some('_') {
                self.i += 1;
                ANONYMOUS.to_string()
            } else {
                format!("{REF}{}", normal_name(&name))
            };
            if let [one] = runs.as_mut_slice() {
                one.href = Some(href);
            }
        }
        self.flush();
        self.out.append(&mut runs);
        true
    }

    /// ``:role:`text` ``.
    fn role(&mut self) -> bool {
        let i = self.i;
        if !self.opens(i, 1) {
            return false;
        }
        let name = self.c[i + 1..]
            .iter()
            .take(64)
            .take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+'))
            .collect::<String>();
        let len = name.chars().count();
        let Some(role) = name.strip_suffix(':').filter(|n| !n.is_empty()) else {
            return false;
        };
        if self.at(i + 1 + len) != Some('`') || self.at(i + 2 + len) == Some('`') {
            return false;
        }
        self.interpreted(i + 2 + len, Some(role.to_string()))
    }

    /// Interpreted text or a phrase reference, its backquote just before
    /// `from`.
    fn interpreted(&mut self, from: usize, role: Option<String>) -> bool {
        let Some(end) = self.close(from, "`", false) else {
            return false;
        };
        let raw = self.slice(from, end);
        let after = end + 1;
        if role.is_none() && self.at(after) == Some('_') {
            let anonymous = self.at(after + 1) == Some('_');
            let next = after + 1 + usize::from(anonymous);
            if self.ends(next) {
                self.phrase(&raw, anonymous);
                self.i = next;
                return true;
            }
        }
        let mut next = after;
        let role = role.or_else(|| {
            // The role may follow its text.
            let rest = &self.c[after.min(self.c.len())..];
            let name: String = rest
                .iter()
                .take(64)
                .take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+'))
                .collect();
            let role = name.strip_prefix(':')?.strip_suffix(':')?;
            (!role.is_empty() && self.ends(after + name.chars().count())).then(|| {
                next = after + name.chars().count();
                role.to_string()
            })
        });
        if !self.ends(next) {
            return false;
        }
        self.flush();
        let runs = self.p.interpret(role.as_deref().unwrap_or(""), &raw);
        self.out.extend(runs);
        self.i = next;
        true
    }

    /// `` `text <address>`_ `` or `` `a name`_ ``.
    fn phrase(&mut self, raw: &str, anonymous: bool) {
        if let Some((text, target)) = split_target(raw) {
            let text = unescape(&text);
            let text = if text.is_empty() {
                target.clone()
            } else {
                text
            };
            let href = match target.strip_suffix('_').filter(|_| !target.contains("://")) {
                Some(name) if !name.ends_with('\\') => format!("{REF}{}", normal_name(name)),
                _ => unescape(&target),
            };
            if !anonymous && !href.starts_with(REF) {
                // The text names the address for the rest of the document.
                self.p
                    .targets
                    .entry(normal_name(&text))
                    .or_insert_with(|| href.clone());
            }
            self.push(Run {
                href: Some(href),
                ..Run::text(text)
            });
            return;
        }
        let text = unescape(raw);
        let href = if anonymous {
            ANONYMOUS.to_string()
        } else {
            format!("{REF}{}", normal_name(&text))
        };
        self.push(Run {
            href: Some(href),
            ..Run::text(text)
        });
    }
}

impl Parser {
    /// Interpreted text in `role` (`""`: the default one).
    fn interpret(&mut self, role: &str, raw: &str) -> Vec<Run> {
        let script = |script| Formatting {
            script,
            ..Formatting::default()
        };
        let text = unescape(raw);
        let styled = |fmt| {
            vec![Run {
                fmt,
                ..Run::text(text.clone())
            }]
        };
        if let Some(custom) = self.roles.get(role) {
            return match custom {
                Role::Code => vec![Run::code(raw)],
                Role::Raw => Vec::new(),
                Role::Plain => vec![Run::text(text)],
            };
        }
        let (title, target) = match split_target(&text) {
            Some((title, target)) if !title.is_empty() => (Some(title), target),
            _ => (None, text.clone()),
        };
        match role {
            // Markup quotes a formula's backslashes as they are.
            "math" => vec![Run::math(raw)],
            "code" | "literal" | "samp" | "file" | "command" | "program" | "option" | "envvar"
            | "kbd" | "makevar" | "mimetype" | "regexp" | "token" | "keyword" | "newsgroup"
            | "confval" | "setting" => vec![Run::code(raw.replace("\\\\", "\\"))],
            "" | "emphasis" | "title-reference" | "title" | "t" | "dfn" | "cite" => styled(ITALIC),
            "strong" | "guilabel" => styled(BOLD),
            "menuselection" => vec![Run {
                fmt: BOLD,
                ..Run::text(text.replace("-->", ">"))
            }],
            "sub" | "subscript" => styled(script(Script::Sub)),
            "sup" | "superscript" => styled(script(Script::Super)),
            "ref" | "numref" | "std:ref" => {
                let name = normal_name(target.trim_start_matches(['!', '~']));
                match title {
                    Some(title) => vec![Run {
                        href: Some(format!("{REF}{name}")),
                        ..Run::text(title)
                    }],
                    None => vec![Run {
                        href: Some(format!("{LABEL}{name}")),
                        ..Run::text(target)
                    }],
                }
            }
            "eq" | "math:numref" => vec![Run::text(format!("({target})"))],
            "download" => vec![Run {
                href: Some(target.clone()),
                ..Run::text(title.unwrap_or(target))
            }],
            "pep" | "rfc" => {
                let number: String = target.chars().take_while(char::is_ascii_digit).collect();
                let (label, href) = if role == "pep" {
                    ("PEP", format!("https://peps.python.org/pep-{number:0>4}/"))
                } else {
                    (
                        "RFC",
                        format!("https://datatracker.ietf.org/doc/html/rfc{number}"),
                    )
                };
                vec![Run {
                    href: (!number.is_empty()).then_some(href),
                    ..Run::text(title.unwrap_or_else(|| format!("{label} {target}")))
                }]
            }
            "doc" | "term" | "abbr" | "any" | "keyword:" => {
                vec![Run::text(match role {
                    "abbr" => text,
                    _ => title.unwrap_or(target),
                })]
            }
            _ => {
                // A cross reference of a language domain: a name in code.
                let kind = role.rsplit(':').next().unwrap_or(role);
                let object = role.contains(':')
                    || matches!(
                        kind,
                        "func"
                            | "class"
                            | "meth"
                            | "mod"
                            | "attr"
                            | "data"
                            | "exc"
                            | "obj"
                            | "const"
                            | "type"
                            | "macro"
                            | "member"
                            | "var"
                            | "struct"
                            | "enum"
                            | "function"
                            | "method"
                            | "module"
                            | "attribute"
                            | "property"
                    );
                if !object {
                    return vec![Run::text(title.unwrap_or(target))];
                }
                if let Some(title) = title {
                    return vec![Run::code(title)];
                }
                let name = target.trim_start_matches('!');
                let mut name = match name.strip_prefix('~') {
                    Some(path) => path.rsplit(['.', ':']).next().unwrap_or(path).to_string(),
                    None => name.to_string(),
                };
                if matches!(kind, "func" | "meth") && !name.ends_with(')') {
                    name.push_str("()");
                }
                vec![Run::code(name)]
            }
        }
    }
}

/// The text without its backslash escapes; an escaped blank is nothing.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(c) if c.is_whitespace() => {}
            Some(c) => out.push(c),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn md(text: &str) -> String {
        let source =
            SourceDocument::from_bytes("t.rst", InputFormat::Rst, text.as_bytes().to_vec());
        let doc = RstBackend::default().convert(&source).unwrap();
        doc.export_to_markdown().trim_end().to_string()
    }

    /// The order the adornments appear in gives the levels; a lone outermost
    /// section is the title, two of them are sections.
    #[test]
    fn sections_take_their_level_from_the_order_of_their_adornments() {
        assert_eq!(
            md("Title\n=====\n\nOne\n---\n\na\n\nDeep\n~~~~\n\nTwo\n---\n"),
            "# Title\n\n## One\n\na\n\n### Deep\n\n## Two"
        );
        assert_eq!(md("One\n===\n\nTwo\n===\n\nx\n"), "## One\n\n## Two\n\nx");
        // The same character over and under the title is another style.
        assert_eq!(
            md("=====\nTitle\n=====\n\nOne\n=====\n\na\n"),
            "# Title\n\n## One\n\na"
        );
        // A line of punctuation alone divides; a short one is text.
        assert_eq!(md("a\n\n----\n\nb\n"), "a\n\nb");
    }

    #[test]
    fn inline_markup_opens_and_closes_where_docutils_has_it() {
        for (text, want) in [
            ("*a* **b** ``c``", "*a* **b** `c`"),
            ("2 * 3 * 4 and a*b*c", "2 * 3 * 4 and a*b*c"),
            ("\"*\" and (*x*)", "\"*\" and (*x*)"),
            ("a \\*literal\\* b", "a *literal* b"),
            ("un\\ **glued**\\ ly", "un**glued**ly"),
            ("``a \\ b``", "`a \\ b`"),
            (":file:`x/y` :kbd:`C-x`", "`x/y` `C-x`"),
            (
                ":func:`a.b` :class:`~a.B` :class:`C <a.C>`",
                "`a.b()` `B` `C`",
            ),
            (":pep:`8`", "[PEP 8](https://peps.python.org/pep-0008/)"),
            ("**open", "**open"),
            (
                "see https://e.org/a(b).",
                "see [https://e.org/a(b)](https://e.org/a%28b%29).",
            ),
        ] {
            assert_eq!(md(text), want, "{text}");
        }
    }

    #[test]
    fn links_are_resolved_over_the_whole_document() {
        let text = "See Python_, `the docs`_, `here <https://h.org>`_, here_, `a`__ and `b`__.\n\n\
                    Also nowhere_ and alias_.\n\n\
                    .. _Python: https://python.org\n.. _the docs: https://d.org/\n   page\n\
                    .. _alias: Python_\n.. __: https://a.org\n__ https://b.org\n";
        assert_eq!(
            md(text),
            "See [Python](https://python.org), [the docs](https://d.org/page), \
             [here](https://h.org), [here](https://h.org), [a](https://a.org) and \
             [b](https://b.org).\n\nAlso nowhere\\_ and [alias](https://python.org)."
        );
        // A target with no address names the block after it; a `:ref:`
        // without a text takes that block's title.
        assert_eq!(
            md("go :ref:`sec` or x_\n\n.. _sec:\n\nA B\n===\n\n.. _x:\n\npara\n"),
            "go [A B](#sec) or [x](#x)\n\n## A B\n\npara"
        );
    }

    #[test]
    fn lists_keep_their_markers_and_their_blocks() {
        assert_eq!(
            md("3. c\n4. d\n\n(i) one\n(ii) two\n\nA. Writer wrote it.\n"),
            "3. c\n4. d\n\n- (i) one\n- (ii) two\n\nA. Writer wrote it."
        );
        // A sentence that opens like an item is not one.
        assert_eq!(
            md("A. Einstein was\na physicist.\n"),
            "A. Einstein was a physicist."
        );
        assert_eq!(
            md("- a\n\n  ::\n\n    code\n\n  *then* b\n- c\n"),
            "- a\n\n  ```\n  code\n  ```\n\n  *then* b\n\n- c"
        );
        assert_eq!(md("#. a\n#. b\n"), "1. a\n2. b");
        assert_eq!(md("(c) a\n(#) b\n"), "- (c) a\n- (d) b");
        assert_eq!(roman_value("xiv"), Some(14));
    }

    #[test]
    fn literal_blocks_are_indented_or_quoted() {
        assert_eq!(
            md("A::\n\n  x\n\n    y\n\nB ::\n\n> q\n> r\n\n::\n\n  z\n\nno code::\n\ntext\n"),
            "A:\n\n```\nx\n\n  y\n```\n\nB\n\n```\n> q\n> r\n```\n\n```\nz\n```\n\nno code::\n\ntext"
        );
    }

    /// Spans, and a table whose drawing does not close, which is text.
    #[test]
    fn tables() {
        let text = "+---+---+\n| a | b |\n+===+===+\n| wide  |\n+---+---+\n| c | d |\n+   +---+\n|   | e |\n+---+---+\n";
        let source =
            SourceDocument::from_bytes("t.rst", InputFormat::Rst, text.as_bytes().to_vec());
        let doc = RstBackend::default().convert(&source).unwrap();
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let cells: Vec<(String, u64, u64, bool)> = json["tables"][0]["data"]["table_cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["text"].as_str().unwrap().to_string(),
                    c["row_span"].as_u64().unwrap(),
                    c["col_span"].as_u64().unwrap(),
                    c["column_header"].as_bool().unwrap(),
                )
            })
            .collect();
        let cell = |t: &str, r, c, h| (t.to_string(), r, c, h);
        assert_eq!(
            cells,
            [
                cell("a", 1, 1, true),
                cell("b", 1, 1, true),
                cell("wide", 1, 2, false),
                cell("c", 2, 1, false),
                cell("d", 1, 1, false),
                cell("e", 1, 1, false),
            ]
        );
        assert!(md("+---+\n| a\n+--\n").starts_with("+---+ | a +--"));
        // Columns are counted in cells of the screen, not in characters.
        assert!(md("====  ===\n表格  b\n====  ===\n").contains("| 表格"));
        // Cells of a `csv-table` may hold line ends and quotes.
        assert!(md(".. csv-table::\n\n   \"a \"\"q\"\"\", \"b\n   c\"\n").contains("a \"q\""));
    }

    #[test]
    fn directives() {
        assert_eq!(
            md(".. |v| replace:: 1.2\n.. |r| replace:: |r|\n\nIs |v| or |r| or |none|.\n"),
            "Is 1.2 or |r| or |none|."
        );
        assert_eq!(
            md(".. versionadded:: 3.1\n\n.. deprecated:: 3.2 Use *x*.\n"),
            "*Added in version 3.1.*\n\n*Deprecated since version 3.2:* Use *x*."
        );
        assert_eq!(
            md(".. function:: f(a,\n              b)\n              g()\n\n   Does it.\n"),
            "- `f(a, b)`\n- `g()`\n    - Does it."
        );
        // An unknown directive's text is kept.
        assert_eq!(
            md(".. mystery:: Name\n   :opt: 1\n\n   Body.\n"),
            "**Name**\n\nBody."
        );
        assert_eq!(md(".. raw:: html\n\n   <b>x</b>\n\ny\n"), "y");
    }

    #[test]
    fn footnotes_number_themselves() {
        assert_eq!(
            md("a [#]_ b [2]_ c [#n]_ d [*]_\n\n.. [#] x\n.. [2] y\n.. [#n] z\n.. [*] s\n"),
            "a [[1]](#footnote-1) b [[2]](#footnote-2) c [[3]](#footnote-3) d [[*]](#footnote-2a)\n\n\
             [1] x\n\n[2] y\n\n[3] z\n\n[*] s"
        );
    }

    /// What a hostile file could make expensive: marks that never close,
    /// drawings that never end, nesting.
    #[test]
    fn a_long_line_of_openings_is_read_in_one_pass() {
        let started = std::time::Instant::now();
        md(&"*a `b |c **d ``e :r:`f ".repeat(10_000));
        md(&"+-+\n".repeat(10_000));
        md(&"== ==\n".repeat(10_000));
        let deep: String = (0..800)
            .map(|n| format!("{}- a\n\n", " ".repeat(n)))
            .collect();
        md(&deep);
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }
}
