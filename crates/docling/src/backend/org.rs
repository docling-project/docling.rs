//! Org (`.org`), the outline markup of Emacs. docling has no reader for it;
//! before this one an Org file was plain text, its headlines `*` bullets.
//!
//! The reader follows the Org syntax specification and, where a file says
//! more than its text, what Org's own exporters print:
//!
//! * headlines with their TODO keyword; the priority, the tags and the
//!   planning line (`SCHEDULED:` …) are the outline's bookkeeping and are
//!   left out. A `COMMENT` headline and one tagged `:noexport:` are left out
//!   with everything under them, as the author asked;
//! * `#+TITLE:` is the title, subtitle, author and date lines under it;
//! * lists, with check boxes, counters and `term ::` definitions;
//! * tables with their header above the first rule; the alignment row and
//!   the formulas are not content;
//! * `src`, `example`, `quote`, `verse`, LaTeX and the special blocks,
//!   fixed-width lines, captions and names; results stay, as on export;
//! * emphasis, verbatim, links, footnotes, LaTeX fragments, macros. `a_{b}`
//!   is a subscript, a bare `a_b` stays as written: in prose it is far more
//!   often a name than an index, and Org has an option for just that.
//!
//! Nothing is read from outside the document: `#+INCLUDE:` leaves a warning.

use std::collections::HashMap;

use docling_core::tree::Formatting;
use docling_core::{DoclingDocument, Script};

use super::images::ImagePolicy;
use super::markup::{
    dedent, document, footnote_id, indent_of, lines_of, make_id, visit_blocks, visit_runs, Block,
    Cell, Definition, Item, Run, RunKind, MAX_DEPTH,
};
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// The Org reader: see the module docs.
#[derive(Default)]
pub struct OrgBackend {
    /// Which image links resolve to the actual bytes.
    pub images: ImagePolicy,
}

impl DeclarativeBackend for OrgBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = source.text()?;
        Ok(document(
            source,
            self.images.clone(),
            parse(&text, &source.name),
        ))
    }
}

/// A `#+KEY: value` line: the key in lower case.
fn keyword(line: &str) -> Option<(String, &str)> {
    let rest = line.trim_start().strip_prefix("#+")?;
    let (key, value) = rest.split_once(':')?;
    // `#+ATTR_HTML:`, `#+CAPTION[short]:`.
    let key = key.split('[').next().unwrap_or(key);
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    Some((key.to_lowercase(), value.trim()))
}

/// The stars a headline opens with, and its text.
fn headline(line: &str) -> Option<(usize, &str)> {
    let stars = line.bytes().take_while(|b| *b == b'*').count();
    let rest = line.get(stars..)?;
    (stars > 0 && rest.starts_with(' ')).then(|| (stars, rest.trim()))
}

fn parse(text: &str, name: &str) -> Vec<Block> {
    let owned = lines_of(text);
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut p = Parser {
        name: name.to_string(),
        states: vec!["TODO".into(), "DONE".into()],
        ..Parser::default()
    };
    let front = p.settings(&lines);
    let mut out = p.front_matter(front);
    let end = |from: usize| {
        lines
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, l)| headline(l).is_some())
            .map_or(lines.len(), |(i, _)| i)
    };
    let mut at = end(0);
    out.extend(p.blocks(lines.get(..at).unwrap_or_default(), 0));
    // The level of a headline left out with its subtree.
    let mut skipping: Option<usize> = None;
    while let Some((level, title)) = lines.get(at).and_then(|l| headline(l)) {
        let next = end(at + 1);
        let body = lines.get(at + 1..next).unwrap_or_default();
        at = next;
        if skipping.is_some_and(|s| level > s) {
            continue;
        }
        skipping = p.section(level, title, body, &mut out).then_some(level);
    }
    p.finish(&mut out);
    out
}

#[derive(Default)]
struct Parser {
    name: String,
    /// The TODO keywords.
    states: Vec<String>,
    macros: HashMap<String, String>,
    /// `#+LINK: key address`.
    abbreviations: HashMap<String, String>,
    /// Inline footnote definitions, waiting to follow their paragraph.
    notes: Vec<Block>,
    unnamed: usize,
    expanding: usize,
    /// Closing marks the text being read was searched for and does not hold:
    /// what is not after here is not after a later place either, so a line of
    /// opening marks is read in one pass.
    absent: Vec<&'static str>,
    /// Where the lines being read close a block, a drawer or an environment:
    /// each closing line in lower case, with the places it stands at.
    ends: HashMap<String, Vec<usize>>,
}

/// What `#+CAPTION:` and `#+NAME:` say of the element after them.
#[derive(Default)]
struct Affiliated {
    caption: String,
    name: String,
}

impl Parser {
    /// The settings a file may make anywhere, and its front matter.
    fn settings(&mut self, lines: &[&str]) -> Vec<(String, String)> {
        let mut front: Vec<(String, String)> = Vec::new();
        let mut verbatim = false;
        for line in lines {
            let lower = line.trim_start().to_lowercase();
            if lower.starts_with("#+begin_") {
                verbatim = true;
            } else if lower.starts_with("#+end_") {
                verbatim = false;
            }
            let Some((key, value)) = keyword(line).filter(|_| !verbatim) else {
                continue;
            };
            match key.as_str() {
                "title" | "subtitle" | "author" | "date" if !value.is_empty() => {
                    match front.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, v)) => *v = format!("{v} {value}"),
                        None => front.push((key, value.to_string())),
                    }
                }
                "todo" | "seq_todo" | "typ_todo" => {
                    self.states.extend(
                        value
                            .split_whitespace()
                            .filter(|w| *w != "|")
                            .map(|w| w.split('(').next().unwrap_or(w).to_string()),
                    );
                }
                "macro" => {
                    if let Some((name, text)) = value.split_once(char::is_whitespace) {
                        self.macros
                            .insert(name.to_lowercase(), text.trim().to_string());
                    }
                }
                "link" => {
                    if let Some((name, url)) = value.split_once(char::is_whitespace) {
                        self.abbreviations
                            .insert(name.to_string(), url.trim().to_string());
                    }
                }
                _ => {}
            }
        }
        for (key, value) in &front {
            self.macros
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        front
    }

    fn front_matter(&mut self, front: Vec<(String, String)>) -> Vec<Block> {
        let mut out = Vec::new();
        for key in ["title", "subtitle", "author", "date"] {
            let Some((_, value)) = front.iter().find(|(k, _)| k == key) else {
                continue;
            };
            let runs = self.inline(value);
            out.push(if key == "title" {
                Block::Heading { level: 0, runs }
            } else {
                Block::Para(runs)
            });
        }
        out
    }

    /// A headline and the text under it; whether it is to be left out.
    fn section(&mut self, level: usize, title: &str, body: &[&str], out: &mut Vec<Block>) -> bool {
        let mut title = title;
        // `:tag:tag:` at the end.
        let mut tags = "";
        let last = title.rsplit(' ').next().unwrap_or("");
        if last.len() > 2
            && last.starts_with(':')
            && last.ends_with(':')
            && last
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ':' | '_' | '@' | '#' | '%'))
        {
            tags = last;
            title = title.strip_suffix(last).unwrap_or(title).trim_end();
        }
        let (first, rest) = title.split_once(' ').unwrap_or((title, ""));
        let state = self.states.iter().any(|s| s == first).then_some(first);
        if state.is_some() {
            title = rest.trim_start();
        }
        if let Some(c) = cached_regex!(r"^\[#[A-Z0-9]{1,2}\]\s*").find(title) {
            title = title.get(c.end()..).unwrap_or_default();
        }
        if title == "COMMENT"
            || title.starts_with("COMMENT ")
            || tags.split(':').any(|t| t == "noexport")
        {
            return true;
        }
        let mut body = body;
        // The planning line and the property drawer come first.
        let planning = |l: &str| {
            let l = l.trim_start();
            ["SCHEDULED:", "DEADLINE:", "CLOSED:"]
                .iter()
                .any(|k| l.starts_with(k))
        };
        if let Some(rest) = body
            .split_first()
            .filter(|(l, _)| planning(l))
            .map(|(_, r)| r)
        {
            body = rest;
        }
        let mut ids = Vec::new();
        if body
            .first()
            .is_some_and(|l| l.trim().eq_ignore_ascii_case(":PROPERTIES:"))
        {
            if let Some(end) = body
                .iter()
                .position(|l| l.trim().eq_ignore_ascii_case(":END:"))
            {
                for line in body.get(1..end).unwrap_or_default() {
                    let line = line.trim();
                    for key in [":CUSTOM_ID:", ":ID:"] {
                        if let Some(id) = line.strip_prefix(key) {
                            ids.push(id.trim().to_string());
                        }
                    }
                }
                body = body.get(end + 1..).unwrap_or_default();
            }
        }
        let mut runs = Vec::new();
        if let Some(state) = state {
            runs.push(Run::text(format!("{state} ")));
        }
        let text = self.inline(title);
        ids.push(make_id(&super::markup::plain(&text)));
        runs.extend(text);
        out.extend(ids.into_iter().map(Block::Anchor));
        out.push(Block::Heading {
            level: level.min(99) as u8,
            runs,
        });
        out.append(&mut self.notes);
        // A section called Footnotes holds the definitions; they are footnotes
        // wherever they stand.
        let blocks = self.blocks(body, 0);
        out.extend(blocks);
        false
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
        let ends = std::mem::replace(&mut self.ends, closing_lines(lines));
        let mut pending = Affiliated::default();
        let mut i = 0;
        while let Some(line) = lines.get(i) {
            if line.is_empty() {
                // A caption belongs to the element right after it.
                pending = Affiliated::default();
                i += 1;
                continue;
            }
            let from = out.len();
            let next = self.element(lines, i, depth, &mut pending, &mut out);
            debug_assert!(next > i);
            i = next.max(i + 1);
            if out.len() > from {
                let name = std::mem::take(&mut pending).name;
                if !name.is_empty() {
                    out.insert(from, Block::Anchor(make_id(&name)));
                }
            }
            out.append(&mut self.notes);
        }
        self.ends = ends;
        out
    }

    /// The element `lines[i]` opens; the line after it.
    fn element(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        pending: &mut Affiliated,
        out: &mut Vec<Block>,
    ) -> usize {
        let line = lines[i];
        let text = line.trim_start();
        if let Some(end) = self.delimited(lines, i, depth, pending, out) {
            return end;
        }
        if let Some((key, value)) = keyword(line) {
            match key.as_str() {
                "caption" => {
                    pending.caption = format!("{} {value}", pending.caption).trim().to_string();
                }
                "name" | "label" | "tblname" => pending.name = value.to_string(),
                "include" => {
                    eprintln!("warning: {}: #+INCLUDE: {value} is not followed", self.name);
                }
                _ => {}
            }
            return i + 1;
        }
        // `#+begin_x` with no end, or a comment.
        if text == "#" || text.starts_with("# ") {
            let n = lines[i..]
                .iter()
                .map(|l| l.trim_start())
                .take_while(|l| *l == "#" || l.starts_with("# "))
                .count();
            let comment: Vec<&str> = lines[i..i + n]
                .iter()
                .map(|l| l.trim_start().trim_start_matches('#').trim_start())
                .collect();
            out.push(Block::Comment(comment.join("\n").trim().to_string()));
            return i + n;
        }
        // `: fixed width`.
        if text == ":" || text.starts_with(": ") {
            let code: Vec<&str> = lines[i..]
                .iter()
                .map(|l| l.trim_start())
                .take_while(|l| *l == ":" || l.starts_with(": "))
                .map(|l| l.get(2..).unwrap_or_default())
                .collect();
            let n = code.len();
            out.push(Block::Code {
                text: code.join("\n"),
                language: None,
                caption: self.caption(pending),
            });
            return i + n;
        }
        if text.starts_with('|') {
            return self.table(lines, i, pending, out);
        }
        if let Some((label, rest)) = note_definition(line) {
            let mut body = vec![rest];
            let mut at = i + 1;
            // Two blank lines, another definition or a headline end it.
            while let Some(l) = lines.get(at) {
                if note_definition(l).is_some()
                    || (l.is_empty() && lines.get(at + 1).is_none_or(|n| n.is_empty()))
                {
                    break;
                }
                body.push(l);
                at += 1;
            }
            out.push(Block::Footnote {
                label: label.to_string(),
                blocks: self.blocks(&body, depth + 1),
            });
            return at;
        }
        if text.len() >= 5 && text.bytes().all(|b| b == b'-') {
            return i + 1;
        }
        if bullet(line).is_some() {
            return self.list(lines, i, depth, out);
        }
        self.paragraph(lines, i, pending, out)
    }

    fn caption(&mut self, pending: &Affiliated) -> Vec<Run> {
        let text = pending.caption.clone();
        self.inline(&text)
    }

    /// `#+BEGIN_x … #+END_x`, `:DRAWER: … :END:`, `\begin{env} … \end{env}`
    /// and `\[ … \]`.
    fn delimited(
        &mut self,
        lines: &[&str],
        i: usize,
        depth: usize,
        pending: &mut Affiliated,
        out: &mut Vec<Block>,
    ) -> Option<usize> {
        let text = lines[i].trim_start();
        let find = |end: &str| {
            let places = self.ends.get(&end.to_lowercase())?;
            places
                .get(places.partition_point(|p| *p <= i))
                .copied()
                .filter(|p| *p < lines.len())
        };
        if let Some(c) = cached_regex!(r"(?i)^#\+begin_(\S+)\s*(.*)$").captures(text) {
            let end = find(&format!("#+end_{}", &c[1]))?;
            let body = lines.get(i + 1..end).unwrap_or_default();
            self.block(&c[1].to_lowercase(), &c[2], body, depth, pending, out);
            return Some(end + 1);
        }
        if cached_regex!(r"(?i)^#\+begin:").is_match(text) {
            // A dynamic block: what its generator wrote.
            let end = find("#+end:").or_else(|| find("#+end"))?;
            let body = lines.get(i + 1..end).unwrap_or_default();
            out.extend(self.blocks(body, depth + 1));
            return Some(end + 1);
        }
        if let Some(c) = cached_regex!(r"^:([\w-]+):$").captures(text) {
            let end = find(":end:")?;
            if !matches!(
                c[1].to_ascii_uppercase().as_str(),
                "PROPERTIES" | "LOGBOOK" | "END"
            ) {
                let body = lines.get(i + 1..end).unwrap_or_default();
                out.extend(self.blocks(body, depth + 1));
            }
            return Some(end + 1);
        }
        if let Some(c) = cached_regex!(r"^\\begin\{([A-Za-z0-9*]+)\}").captures(text) {
            // `\begin{a} x \end{a}` may be one line.
            let close = format!("\\end{{{}}}", &c[1]);
            let end = if text.trim_end().ends_with(&close) {
                i
            } else {
                find(&close)?
            };
            let tex: Vec<&str> = lines[i..=end].iter().map(|l| l.trim()).collect();
            out.push(Block::Math(tex.join("\n")));
            return Some(end + 1);
        }
        for (open, close) in [("\\[", "\\]"), ("$$", "$$")] {
            let Some(rest) = text.strip_prefix(open) else {
                continue;
            };
            let n = lines[i..]
                .iter()
                .take_while(|l| !l.is_empty())
                .enumerate()
                .position(|(k, l)| {
                    let l = if k == 0 { rest } else { l };
                    l.trim_end().ends_with(close)
                })?;
            let mut tex: Vec<&str> = lines[i..=i + n].iter().map(|l| l.trim()).collect();
            tex[0] = rest.trim();
            let tex = tex.join("\n");
            let tex = tex.strip_suffix(close).unwrap_or(&tex).trim();
            out.push(Block::Math(tex.to_string()));
            return Some(i + n + 1);
        }
        None
    }

    fn block(
        &mut self,
        kind: &str,
        args: &str,
        body: &[&str],
        depth: usize,
        pending: &Affiliated,
        out: &mut Vec<Block>,
    ) {
        let indent = body
            .iter()
            .filter(|l| !l.is_empty())
            .map(|l| indent_of(l))
            .min()
            .unwrap_or(0);
        match kind {
            "src" | "example" => {
                let code: Vec<String> = body.iter().map(|l| uncomma(dedent(l, indent))).collect();
                out.push(Block::Code {
                    text: code.join("\n"),
                    language: (kind == "src")
                        .then(|| args.split_whitespace().next().unwrap_or(""))
                        .filter(|l| !l.is_empty())
                        .map(str::to_string),
                    caption: self.caption(pending),
                });
            }
            // Another exporter's markup.
            "export" => {
                if args.trim().eq_ignore_ascii_case("latex")
                    && body.iter().any(|l| l.contains("\\begin{equation"))
                {
                    out.push(Block::Math(body.join("\n").trim().to_string()));
                }
            }
            "comment" => {
                let text = body.join("\n").trim().to_string();
                if !text.is_empty() {
                    out.push(Block::Comment(text));
                }
            }
            "verse" => {
                let mut runs = Vec::new();
                for line in body {
                    if !runs.is_empty() {
                        runs.push(Run::text("\n"));
                    }
                    runs.extend(self.inline(dedent(line, indent)));
                }
                out.push(Block::Para(runs));
            }
            _ => {
                let lines: Vec<String> = body.iter().map(|l| uncomma(l)).collect();
                let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
                out.extend(self.blocks(&lines, depth + 1));
            }
        }
    }

    fn paragraph(
        &mut self,
        lines: &[&str],
        i: usize,
        pending: &Affiliated,
        out: &mut Vec<Block>,
    ) -> usize {
        let mut end = i + 1;
        while let Some(line) = lines.get(end) {
            let text = line.trim_start();
            if text.is_empty()
                || text.starts_with("#+")
                || text.starts_with("# ")
                || text.starts_with('|')
                || text.starts_with(": ")
                || text.starts_with("\\begin{")
                || text.starts_with("\\[")
                || bullet(line).is_some()
                || note_definition(line).is_some()
            {
                break;
            }
            end += 1;
        }
        let mut text = String::new();
        for line in &lines[i..end] {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push(' ');
            }
            match line.strip_suffix("\\\\") {
                Some(line) => {
                    text.push_str(line.trim());
                    text.push('\n');
                }
                None => text.push_str(line.trim()),
            }
        }
        let runs = self.inline(&text);
        // A picture on its own takes the caption.
        if let [run] = runs.as_slice() {
            if run.kind == RunKind::Image {
                out.push(Block::Picture {
                    src: run.text.clone(),
                    alt: run.alt.clone(),
                    caption: self.caption(pending),
                });
                return end;
            }
        }
        out.push(Block::Para(runs));
        end
    }

    fn list(&mut self, lines: &[&str], i: usize, depth: usize, out: &mut Vec<Block>) -> usize {
        let indent = indent_of(lines[i]);
        let mut at = i;
        let mut items: Vec<(Item, Option<Vec<Run>>)> = Vec::new();
        let counter = cached_regex!(r"^\[@(\d{1,9})\]\s*");
        let mut number = 0usize;
        let mut ordered = false;
        while let Some(b) = lines
            .get(at)
            .filter(|l| indent_of(l) == indent)
            .and_then(|l| bullet(l))
        {
            // Org takes any bullet at the same column for the same list; a
            // numbered item after bulleted ones opens another here, as does
            // the first `term ::` after plain items and the other way round.
            let defines =
                b.number.is_none() && (b.text.contains(" :: ") || b.text.ends_with(" ::"));
            if items.is_empty() {
                ordered = b.number.is_some();
            } else if ordered != b.number.is_some()
                || items
                    .last()
                    .is_some_and(|(_, term)| term.is_some() != defines)
            {
                break;
            }
            // The item goes on over the lines indented under its bullet; two
            // blank lines end the list.
            let mut end = at + 1;
            let mut last = end;
            while let Some(line) = lines.get(end) {
                if line.is_empty() {
                    if lines.get(end + 1).is_none_or(|l| l.is_empty()) {
                        break;
                    }
                } else if indent_of(line) > indent {
                    last = end + 1;
                } else {
                    break;
                }
                end += 1;
            }
            let rest = lines.get(at + 1..last).unwrap_or_default();
            let inner = rest
                .iter()
                .filter(|l| !l.is_empty())
                .map(|l| indent_of(l))
                .min()
                .unwrap_or(0);
            let mut text = b.text;
            let mut item = Item::default();
            number += 1;
            if let Some(c) = counter.captures(text) {
                number = c[1].parse().unwrap_or(number);
                text = text.get(c[0].len()..).unwrap_or_default();
            }
            if let Some(n) = b.number {
                let counted = n.parse::<usize>().is_err();
                // Org numbers a list itself, whatever digits it was typed
                // with; only a letter or a counter says something else.
                if counted {
                    item.marker = Some(format!("{n}{}", b.close));
                } else if number != items.len() + 1 {
                    item.marker = Some(format!("{number}."));
                }
            }
            for (mark, state) in [("[ ]", false), ("[-]", false), ("[X]", true), ("[x]", true)] {
                if let Some(t) = text
                    .strip_prefix(mark)
                    .filter(|t| t.is_empty() || t.starts_with(' '))
                {
                    item.checked = Some(state);
                    text = t.trim_start();
                    break;
                }
            }
            let mut term = None;
            if b.number.is_none() {
                if let Some((t, d)) = text
                    .split_once(" :: ")
                    .or_else(|| text.strip_suffix(" ::").map(|t| (t, "")))
                {
                    term = Some(self.inline(t));
                    text = d.trim_start();
                }
            }
            let mut body = vec![text];
            body.extend(rest.iter().map(|l| dedent(l, inner)));
            item.blocks = self.blocks(&body, depth + 1);
            items.push((item, term));
            at = last;
            // One blank line may stand between two items.
            if lines.get(at).is_some_and(|l| l.is_empty())
                && lines
                    .get(at + 1)
                    .is_some_and(|l| indent_of(l) == indent && bullet(l).is_some())
            {
                at += 1;
            }
        }
        if items.iter().all(|(_, term)| term.is_some()) {
            out.push(Block::Definitions(
                items
                    .into_iter()
                    .map(|(item, term)| Definition {
                        term: term.unwrap_or_default(),
                        blocks: item.blocks,
                    })
                    .collect(),
            ));
        } else {
            out.push(Block::List {
                ordered,
                items: items
                    .into_iter()
                    .map(|(mut item, term)| {
                        if let Some(mut term) = term {
                            term.push(Run::text(":"));
                            item.blocks.insert(0, Block::Para(term));
                        }
                        item
                    })
                    .collect(),
            });
        }
        at
    }

    fn table(
        &mut self,
        lines: &[&str],
        i: usize,
        pending: &Affiliated,
        out: &mut Vec<Block>,
    ) -> usize {
        let n = lines[i..]
            .iter()
            .take_while(|l| l.trim_start().starts_with('|'))
            .count();
        let mut rows: Vec<Vec<&str>> = Vec::new();
        let mut header = None;
        // `<l>`, `<10>`, `<r5>`: how to lay the columns out.
        let cookie = cached_regex!(r"^<[lcr]?\d*>$");
        for line in &lines[i..i + n] {
            let line = line.trim();
            if line.starts_with("|-") {
                if header.is_none() && !rows.is_empty() {
                    header = Some(rows.len());
                }
                continue;
            }
            let line = line.strip_prefix('|').unwrap_or(line);
            let line = line.strip_suffix('|').unwrap_or(line);
            let row: Vec<&str> = line.split('|').map(str::trim).collect();
            if row.iter().any(|c| cookie.is_match(c))
                && row.iter().all(|c| c.is_empty() || cookie.is_match(c))
            {
                continue;
            }
            rows.push(row);
        }
        let header = header.filter(|h| *h < rows.len()).unwrap_or(0);
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut cells = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            for c in 0..width {
                let runs = self.inline(row.get(c).copied().unwrap_or(""));
                cells.push(Cell {
                    row: r,
                    col: c,
                    row_span: 1,
                    col_span: 1,
                    header: r < header,
                    row_header: false,
                    blocks: if runs.is_empty() {
                        Vec::new()
                    } else {
                        vec![Block::Para(runs)]
                    },
                });
            }
        }
        if !cells.is_empty() {
            let caption = self.caption(pending);
            out.push(Block::Table { cells, caption });
        }
        i + n
    }

    /// Number the footnotes in the order they are referred to, as Org's
    /// exporters do, and point each reference at its note.
    fn finish(&mut self, blocks: &mut [Block]) {
        let mut numbers: HashMap<String, String> = HashMap::new();
        let number = |numbers: &mut HashMap<String, String>, label: &str| {
            let next = (numbers.len() + 1).to_string();
            numbers.entry(label.to_string()).or_insert(next).clone()
        };
        visit_runs(blocks, &mut |run| {
            if let Some(label) = run.href.as_deref().and_then(|h| h.strip_prefix(NOTE)) {
                let n = number(&mut numbers, label);
                run.text = format!("[{n}]");
                run.href = Some(format!("#{}", footnote_id(&n)));
            }
        });
        visit_blocks(blocks, &mut |block| {
            if let Block::Footnote { label, .. } = block {
                *label = number(&mut numbers, label);
            }
        });
    }

    fn inline(&mut self, text: &str) -> Vec<Run> {
        let mut out = Vec::new();
        if !text.is_empty() {
            let text = self.expand(text);
            let chars: Vec<char> = text.chars().collect();
            self.runs(&chars, Formatting::default(), 0, &mut out);
        }
        out
    }

    /// `{{{name(a,b)}}}`.
    fn expand(&self, text: &str) -> String {
        let call = cached_regex!(r"\{\{\{([A-Za-z][\w-]*)(?:\((.*?)\))?\}\}\}");
        let mut text = text.to_string();
        for _ in 0..8 {
            if !text.contains("{{{") || text.len() > 1_000_000 {
                break;
            }
            let mut found = false;
            let next = call.replace_all(&text, |c: &regex::Captures| {
                found = true;
                let Some(body) = self.macros.get(&c[1].to_lowercase()) else {
                    // One a setup file defines: what it was given is what
                    // there is to read (`{{{kbd(TAB)}}}`).
                    return c
                        .get(2)
                        .map_or_else(String::new, |a| a.as_str().to_string());
                };
                let args: Vec<&str> = c.get(2).map_or(Vec::new(), |a| {
                    a.as_str().split(',').map(str::trim).collect()
                });
                let mut body = body.clone();
                for (n, arg) in args.iter().enumerate() {
                    body = body.replace(&format!("${}", n + 1), arg);
                }
                body
            });
            text = next.into_owned();
            if !found {
                break;
            }
        }
        text
    }

    /// The runs of `c` in the style `fmt`.
    fn runs(&mut self, c: &[char], fmt: Formatting, depth: usize, out: &mut Vec<Run>) {
        let absent = std::mem::take(&mut self.absent);
        let mut buf = String::new();
        // Marks with no end in the rest of the text, looked for once.
        let mut unclosed: Vec<char> = Vec::new();
        let mut i = 0;
        let flush = |buf: &mut String, out: &mut Vec<Run>| {
            if !buf.is_empty() {
                out.push(Run {
                    fmt,
                    ..Run::text(std::mem::take(buf))
                });
            }
        };
        while let Some(&ch) = c.get(i) {
            let rest = c.get(i..).unwrap_or_default();
            let construct = match ch {
                '[' | '<' | '\\' | '@' | '$' | 's' | 'h' | 'f' | 'm' | '^' | '_' => {
                    self.object(c, i, fmt, depth)
                }
                _ => None,
            };
            if let Some((runs, len)) = construct {
                flush(&mut buf, out);
                out.extend(runs);
                i += len;
                continue;
            }
            if matches!(ch, '*' | '/' | '_' | '+' | '=' | '~')
                && depth < 16
                && !unclosed.contains(&ch)
                && opens(i.checked_sub(1).and_then(|k| c.get(k)).copied())
                && rest.get(1).is_some_and(|n| !n.is_whitespace())
            {
                let end = (i + 2..c.len()).find(|k| {
                    c[*k] == ch && !c[*k - 1].is_whitespace() && closes(c.get(*k + 1).copied())
                });
                let Some(end) = end else {
                    unclosed.push(ch);
                    buf.push(ch);
                    i += 1;
                    continue;
                };
                flush(&mut buf, out);
                let inner = &c[i + 1..end];
                let mut style = fmt;
                match ch {
                    '*' => style.bold = true,
                    '/' => style.italic = true,
                    '_' => style.underline = true,
                    '+' => style.strikethrough = true,
                    _ => {}
                }
                if matches!(ch, '=' | '~') {
                    out.push(Run {
                        fmt,
                        ..Run::code(inner.iter().collect::<String>())
                    });
                } else {
                    self.runs(inner, style, depth + 1, out);
                }
                i = end + 1;
                continue;
            }
            buf.push(ch);
            i += 1;
        }
        flush(&mut buf, out);
        self.absent = absent;
    }

    /// [`position`], not looked for again once it was not found.
    fn find(&mut self, c: &[char], from: usize, mark: &'static str) -> Option<usize> {
        if self.absent.contains(&mark) {
            return None;
        }
        let at = position(c, from, mark);
        if at.is_none() && c.len() > from {
            self.absent.push(mark);
        }
        at
    }

    /// The object at `i` other than emphasis: its runs and its length.
    fn object(
        &mut self,
        c: &[char],
        i: usize,
        fmt: Formatting,
        depth: usize,
    ) -> Option<(Vec<Run>, usize)> {
        let rest = c.get(i..)?;
        let before = i.checked_sub(1).and_then(|k| c.get(k)).copied();
        let starts = |s: &str| {
            let mut n = 0;
            s.chars().all(|ch| {
                n += 1;
                rest.get(n - 1) == Some(&ch)
            })
        };
        let text = |from: usize, to: usize| -> String {
            rest.get(from..to).unwrap_or_default().iter().collect()
        };
        match rest.first()? {
            '[' if starts("[[") => {
                let end = self.find(rest, 2, "]]")?;
                let inner = text(2, end);
                let (target, label) = match inner.split_once("][") {
                    Some((t, d)) => (t.to_string(), Some(d.to_string())),
                    None => (inner, None),
                };
                Some((self.link(&target, label.as_deref(), fmt, depth), end + 2))
            }
            '[' if starts("[fn:") => {
                // Brackets may nest in an inline definition.
                if self.absent.contains(&"[fn:") {
                    return None;
                }
                let mut open = 0usize;
                let end = rest.iter().position(|ch| {
                    match ch {
                        '[' => open += 1,
                        ']' => open -= 1,
                        _ => {}
                    }
                    open == 0
                });
                if end.is_none() {
                    self.absent.push("[fn:");
                }
                let end = end?;
                let inner = text(4, end);
                let (label, definition) = match inner.split_once(':') {
                    Some((l, d)) => (l.to_string(), Some(d.trim().to_string())),
                    None => (inner, None),
                };
                let label = if label.is_empty() {
                    self.unnamed += 1;
                    format!("\u{1}{}", self.unnamed)
                } else {
                    label
                };
                if let Some(definition) = definition.filter(|_| depth < 8) {
                    self.expanding += 1;
                    let runs = if self.expanding < 8 {
                        self.inline(&definition)
                    } else {
                        vec![Run::text(definition)]
                    };
                    self.expanding -= 1;
                    self.notes.push(Block::Footnote {
                        label: label.clone(),
                        blocks: vec![Block::Para(runs)],
                    });
                }
                let run = Run {
                    href: Some(format!("{NOTE}{label}")),
                    ..Run::text("[]")
                };
                Some((vec![run], end + 1))
            }
            '<' if starts("<<<") => {
                // A radio target is text, and its own address.
                let end = self.find(rest, 3, ">>>")?;
                Some((
                    vec![Run {
                        fmt,
                        ..Run::text(text(3, end))
                    }],
                    end + 3,
                ))
            }
            '<' if starts("<<") => {
                let end = self.find(rest, 2, ">>")?;
                self.notes.push(Block::Anchor(make_id(&text(2, end))));
                Some((Vec::new(), end + 2))
            }
            '<' => {
                let end = self.find(rest, 1, ">")?;
                let url = text(1, end);
                is_url(&url).then(|| {
                    (
                        vec![Run {
                            fmt,
                            href: Some(url.clone()),
                            ..Run::text(url)
                        }],
                        end + 1,
                    )
                })
            }
            '@' if starts("@@") => {
                // `@@html:<b>@@`: one exporter's markup.
                let end = self.find(rest, 2, "@@")?;
                text(2, end).contains(':').then(|| (Vec::new(), end + 2))
            }
            '\\' if starts("\\(") => {
                let end = self.find(rest, 2, "\\)")?;
                Some((vec![Run::math(text(2, end))], end + 2))
            }
            '\\' if starts("\\[") => {
                let end = self.find(rest, 2, "\\]")?;
                Some((vec![Run::math(text(2, end))], end + 2))
            }
            '\\' => {
                let name: String = rest
                    .iter()
                    .skip(1)
                    .take(32)
                    .take_while(|ch| ch.is_ascii_alphanumeric())
                    .collect();
                let value = entity(&name)?;
                // `\name{}` ends the name where a letter follows it.
                let mut len = 1 + name.len();
                if rest.get(len) == Some(&'{') && rest.get(len + 1) == Some(&'}') {
                    len += 2;
                }
                Some((
                    vec![Run {
                        fmt,
                        ..Run::text(value)
                    }],
                    len,
                ))
            }
            '$' if starts("$$") => {
                let end = self.find(rest, 2, "$$")?;
                Some((vec![Run::math(text(2, end))], end + 2))
            }
            '$' => {
                // Org's rule for a lone dollar: no blank inside, no digit or
                // letter after — a price is not a formula.
                if before == Some('$') || rest.get(1).is_none_or(|n| n.is_whitespace()) {
                    return None;
                }
                let end = self.find(rest, 2, "$")?;
                let inside = rest.get(end - 1)?;
                let after = rest.get(end + 1);
                (!inside.is_whitespace()
                    && !matches!(inside, '.' | ',')
                    && after.is_none_or(|a| !a.is_alphanumeric()))
                .then(|| (vec![Run::math(text(1, end))], end + 1))
            }
            's' if starts("src_") && before.is_none_or(|b| !b.is_alphanumeric()) => {
                let mut at = 4;
                while rest
                    .get(at)
                    .is_some_and(|ch| !matches!(ch, '{' | '[' | ' '))
                {
                    at += 1;
                }
                if rest.get(at) == Some(&'[') {
                    at = self.find(rest, at, "]")? + 1;
                }
                (at > 4 && rest.get(at) == Some(&'{')).then_some(())?;
                let end = self.find(rest, at, "}")?;
                Some((vec![Run::code(text(at + 1, end))], end + 1))
            }
            'h' | 'f' | 'm' if before.is_none_or(|b| !b.is_alphanumeric()) => {
                if !["https://", "http://", "ftp://", "mailto:"]
                    .iter()
                    .any(|s| starts(s))
                {
                    return None;
                }
                let mut end = rest
                    .iter()
                    .position(|ch| ch.is_whitespace() || matches!(ch, '<' | '>' | '[' | ']'))
                    .unwrap_or(rest.len());
                while end > 8
                    && matches!(
                        rest[end - 1],
                        '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '*'
                    )
                {
                    end -= 1;
                }
                let url = rest.get(..end)?;
                if url.last() == Some(&')') && !url.contains(&'(') {
                    end -= 1;
                }
                let url = text(0, end);
                Some((
                    vec![Run {
                        fmt,
                        href: Some(url.clone()),
                        ..Run::text(url)
                    }],
                    end,
                ))
            }
            mark @ ('^' | '_')
                if rest.get(1) == Some(&'{') && before.is_some_and(|b| !b.is_whitespace()) =>
            {
                let end = self.find(rest, 2, "}")?;
                let style = Formatting {
                    script: if *mark == '^' {
                        Script::Super
                    } else {
                        Script::Sub
                    },
                    ..fmt
                };
                Some((
                    vec![Run {
                        fmt: style,
                        ..Run::text(text(2, end))
                    }],
                    end + 1,
                ))
            }
            _ => None,
        }
    }

    fn link(
        &mut self,
        target: &str,
        label: Option<&str>,
        fmt: Formatting,
        depth: usize,
    ) -> Vec<Run> {
        let target = target.trim();
        let mut address = target.to_string();
        if let Some((key, tag)) = target.split_once(':') {
            if let Some(url) = self.abbreviations.get(key) {
                address = if url.contains("%s") {
                    url.replace("%s", tag)
                } else {
                    format!("{url}{tag}")
                };
            }
        }
        let file = address
            .strip_prefix("file:")
            .or_else(|| address.strip_prefix("attachment:"))
            // `file:notes.org::*Heading` looks inside the file.
            .map(|f| f.split("::").next().unwrap_or(f).to_string());
        let path = file.as_deref().unwrap_or(&address);
        let local = ["./", "../", "/", "~/"].iter().any(|p| path.starts_with(p));
        let image = |p: &str| {
            let p = p.split(['?', '#']).next().unwrap_or(p).to_ascii_lowercase();
            [
                ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".bmp", ".tif", ".tiff", ".avif",
            ]
            .iter()
            .any(|e| p.ends_with(e))
        };
        // Org shows a link to a picture as the picture when nothing
        // describes it.
        if image(path) && (file.is_some() || local || is_url(path)) {
            match label {
                None => return vec![Run::image(path, "")],
                // A picture that is itself a link's text.
                Some(l) if image(l) => {
                    let l = l.strip_prefix("file:").unwrap_or(l);
                    return vec![Run::image(l, "")];
                }
                _ => {}
            }
        }
        let (href, shown) = if let Some(file) = &file {
            (file.clone(), file.clone())
        } else if local || is_url(&address) || address.starts_with("doi:") {
            let href = match address.strip_prefix("doi:") {
                Some(doi) => format!("https://doi.org/{doi}"),
                None => address.clone(),
            };
            (href, address.clone())
        } else if let Some(id) = address.strip_prefix('#') {
            (format!("#{id}"), id.to_string())
        } else if let Some(id) = address.strip_prefix("id:") {
            (format!("#{id}"), id.to_string())
        } else {
            let name = address.strip_prefix('*').unwrap_or(&address);
            (format!("#{}", make_id(name)), name.to_string())
        };
        let mut runs = Vec::new();
        match label {
            Some(label) if !label.is_empty() => {
                let chars: Vec<char> = label.chars().collect();
                if depth < 16 {
                    self.runs(&chars, fmt, depth + 1, &mut runs);
                } else {
                    runs.push(Run::text(label));
                }
            }
            _ => runs.push(Run {
                fmt,
                ..Run::text(shown)
            }),
        }
        for run in &mut runs {
            run.href = Some(href.clone());
        }
        runs
    }
}

/// A footnote reference's address until the notes are numbered.
const NOTE: &str = "\u{1}note:";

fn is_url(text: &str) -> bool {
    ["https://", "http://", "ftp://", "mailto:", "news:", "tel:"]
        .iter()
        .any(|s| text.starts_with(s))
}

/// See [`Parser::ends`].
fn closing_lines(lines: &[&str]) -> HashMap<String, Vec<usize>> {
    let mut out: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        let lower = line.get(..5).unwrap_or(line).to_ascii_lowercase();
        let end = if lower.starts_with("#+end") || lower == ":end:" {
            line
        } else {
            // A formula's last line may hold more than its end.
            match line.rfind("\\end{").and_then(|at| line.get(at..)) {
                Some(end) if end.ends_with('}') => end,
                _ => continue,
            }
        };
        out.entry(end.to_lowercase()).or_default().push(i);
    }
    out
}

/// Where `mark` next is, from `from` on.
fn position(c: &[char], from: usize, mark: &str) -> Option<usize> {
    let mark: Vec<char> = mark.chars().collect();
    c.get(from..)?
        .windows(mark.len())
        .position(|w| w == mark)
        .map(|n| from + n)
}

fn opens(before: Option<char>) -> bool {
    before.is_none_or(|c| {
        c.is_whitespace() || matches!(c, '-' | '(' | '\'' | '"' | '{' | '—' | '“' | '„' | '«')
    })
}

fn closes(after: Option<char>) -> bool {
    after.is_none_or(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '-' | '.'
                    | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | '\''
                    | '"'
                    | ')'
                    | '}'
                    | '\\'
                    | '['
                    | '—'
                    | '”'
                    | '“'
                    | '»'
                    | '…'
            )
    })
}

/// The characters Org's entities name; HTML's names cover the rest of what
/// people write.
fn entity(name: &str) -> Option<String> {
    let own = match name {
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "leftrightarrow" => "↔",
        "dots" | "ldots" | "hellip" => "…",
        "pm" => "±",
        "div" => "÷",
        "cdot" => "⋅",
        "degree" | "deg" => "°",
        "leq" => "≤",
        "geq" => "≥",
        "neq" => "≠",
        "approx" => "≈",
        "infty" => "∞",
        "EUR" | "EURO" | "euro" => "€",
        "checkmark" => "✓",
        "S" => "§",
        "P" => "¶",
        "nbsp" => "\u{a0}",
        "slash" => "/",
        "vert" => "|",
        "under" => "_",
        "star" | "ast" => "*",
        "tilde" => "~",
        "plus" => "+",
        "equal" => "=",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        _ => {
            // Only letters' and signs' names: `\n`, `\t` in prose are not.
            if name.len() < 2 {
                return None;
            }
            let table = super::uspto_entities::NAMED_ENTITIES;
            let at = table.binary_search_by(|(n, _)| (*n).cmp(name)).ok()?;
            return table.get(at).map(|(_, v)| v.to_string());
        }
    };
    Some(own.to_string())
}

/// `,* x` and `,#+x` stand for the line without the comma.
fn uncomma(line: &str) -> String {
    let indent = indent_of(line);
    let text = dedent(line, indent);
    match text.strip_prefix(',') {
        Some(rest) if rest.trim_start_matches(',').starts_with(['*', '#']) => {
            format!("{}{rest}", " ".repeat(indent))
        }
        _ => line.to_string(),
    }
}

/// `[fn:label] text` at a line's start.
fn note_definition(line: &str) -> Option<(&str, &str)> {
    let (label, rest) = line.strip_prefix("[fn:")?.split_once(']')?;
    (!label.is_empty() && !label.contains([':', ' ', '['])).then(|| (label, rest.trim_start()))
}

struct Bullet<'a> {
    /// `3`, `a` of an ordered item.
    number: Option<&'a str>,
    close: char,
    text: &'a str,
}

fn bullet(line: &str) -> Option<Bullet<'_>> {
    let text = line.trim_start();
    if let Some(rest) = text.strip_prefix(['-', '+', '*']) {
        return (rest.is_empty() || rest.starts_with(' ')).then(|| Bullet {
            number: None,
            close: ' ',
            text: rest.trim_start(),
        });
    }
    let (number, rest) = text.split_once(['.', ')'])?;
    let digits =
        !number.is_empty() && number.len() < 10 && number.bytes().all(|b| b.is_ascii_digit());
    // `a)` is a bullet; `a.` only with a setting of the reader's Emacs, and
    // it opens a sentence in many languages.
    let close = text.chars().nth(number.chars().count())?;
    let letter =
        close == ')' && number.len() == 1 && number.bytes().all(|b| b.is_ascii_alphabetic());
    ((digits || letter) && (rest.is_empty() || rest.starts_with(' '))).then(|| Bullet {
        number: Some(number),
        close,
        text: rest.trim_start(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn md(text: &str) -> String {
        let source =
            SourceDocument::from_bytes("t.org", InputFormat::Org, text.as_bytes().to_vec());
        let doc = OrgBackend::default().convert(&source).unwrap();
        doc.export_to_markdown().trim_end().to_string()
    }

    #[test]
    fn headlines_lose_their_bookkeeping() {
        assert_eq!(
            md("#+title: T\n* TODO [#A] One :a:b:\nSCHEDULED: <2024-01-01>\n:PROPERTIES:\n:ID: x\n:END:\nx\n*** Three :\n"),
            "# T\n\n## TODO One\n\nx\n\n#### Three :"
        );
        assert_eq!(
            md("#+TODO: OPEN(o) | SHUT\n* OPEN a\n* COMMENT b\n** c\n* d :noexport:\nx\n* e\n"),
            "## OPEN a\n\n## e"
        );
    }

    #[test]
    fn emphasis_needs_its_borders() {
        for (text, want) in [
            ("*a* /b/ =c*d*= ~e~ +f+", "**a** *b* `c*d*` `e` ~~f~~"),
            ("*/both/*", "***both***"),
            ("a*b*c x/y/z 2 * 3 * 4", "a*b*c x/y/z 2 * 3 * 4"),
            ("a_b_c and x^{2} y_{i}", "a\\_b\\_c and x2 yi"),
            ("path /usr/bin or x/y.", "path /usr/bin or x/y."),
            (
                "\\alpha{}x \\to \\unknown C:\\new",
                "αx → \\unknown C:\\new",
            ),
            ("pay $5 or $6, $x$ and \\(y\\)", "pay $5 or $6, $x$ and $y$"),
            ("@@html:<b>@@x src_sh{ls -l}", "x `ls -l`"),
        ] {
            assert_eq!(md(text), want, "{text}");
        }
    }

    #[test]
    fn links_and_targets() {
        for (text, want) in [
            (
                "[[https://a.org][b]] <https://c.org>",
                "[b](https://a.org) [https://c.org](https://c.org)",
            ),
            ("[[file:notes.org::*X][n]]", "[n](notes.org)"),
            (
                "#+LINK: bug https://b.org/%s\n[[bug:7][#7]]",
                "[#7](https://b.org/7)",
            ),
            (
                "* A B\n[[*A B]] [[#id][i]]",
                "## A B\n\n[A B](#a-b) [i](#id)",
            ),
            ("[[./a.png]]", "<!-- image -->"),
            (
                "[[https://a.org][[broken]",
                "[[[https://a.org](https://a.org)][[broken]",
            ),
        ] {
            assert_eq!(md(text), want, "{text}");
        }
    }

    #[test]
    fn lists() {
        assert_eq!(
            md("1. [@4] a\n2. b\n\n\n- x\n  more\n\n  para\n- y\n\nc) z\n"),
            "4. a\n5. b\n\n- x more\n\n  para\n\n- y\n\n- c) z"
        );
        // Kinds at one column are lists of their own.
        assert_eq!(
            md("- a\n1. b\n- t :: d\n"),
            "- a\n\n1. b\n\n- **t**\n    - d"
        );
        // A star is a bullet only where it is not a headline.
        assert_eq!(md(" * a\n * b\n"), "- a\n- b");
    }

    #[test]
    fn blocks() {
        assert_eq!(
            md("#+begin_src python :results output\n  if x:\n    ,* y\n#+end_src\n\n#+RESULTS:\n: 1\n"),
            "```python\nif x:\n  * y\n```\n\n```\n1\n```"
        );
        assert_eq!(
            md(":LOGBOOK:\n- x\n:END:\n:NOTES:\nkept\n:END:\n#+begin_center\nc\n#+end_center\n"),
            "kept\n\nc"
        );
        // One with no end is text, not the rest of the file.
        assert_eq!(md("#+begin_quote\nx\n"), "#+begin\\_quote x");
        assert_eq!(
            md("\\begin{align*}\na &= b\n\\end{align*}\n"),
            "$$\\begin{align*}\na &= b\n\\end{align*}$$"
        );
    }

    #[test]
    fn footnotes_are_numbered_by_their_references() {
        assert_eq!(
            md("a[fn:z] b[fn:: in /line/] c[fn:z]\n\n[fn:z] the z\n"),
            "a[[1]](#footnote-1) b[[2]](#footnote-2) c[[1]](#footnote-1)\n\n[2] in *line*\n\n[1] the z"
        );
    }

    #[test]
    fn macros_take_arguments_and_end() {
        assert_eq!(
            md("#+MACRO: m <$1|$2>\n#+MACRO: r {{{r}}}\n{{{m(a,b)}}} {{{r}}} {{{kbd(TAB)}}}\n"),
            "&lt;a|b&gt; {{{r}}} TAB"
        );
    }

    /// Marks and blocks that never close.
    #[test]
    fn a_long_line_of_openings_is_read_in_one_pass() {
        let started = std::time::Instant::now();
        md(&"[[a [fn:b <<c *d /e \\(f $g @@h src_i{j ".repeat(10_000));
        md(&"#+begin_src\n:x:\n\\begin{a}\n".repeat(10_000));
        let deep: String = (0..800)
            .map(|n| format!("{}- a\n", " ".repeat(n)))
            .collect();
        md(&deep);
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }
}
