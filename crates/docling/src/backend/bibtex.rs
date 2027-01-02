//! BibTeX (`.bib`, #1693) — the bibliography databases of LaTeX. docling
//! has no BibTeX reader, so this is a docling.rs extension; a `.bib` used to
//! be read as plain text, its entries a wall of paragraphs with the braces
//! and accents as written.
//!
//! * the document is one list, an item per entry in file order — a
//!   reference list reads as one, and a table cannot hold entries whose
//!   fields differ from one type to the next;
//! * an item opens with the citation key in bold, then the reference in
//!   the shape of BibTeX's `plain` style: the names (`author`, else
//!   `editor` with `, editor(s)`), the title (italic for a book-like entry),
//!   the container (`journal` italic, or `In` + `booktitle` italic), the
//!   volume / number / pages, the publisher (or `school`, `institution`,
//!   `organization`, `howpublished`) and `address`, and the date (`month`
//!   and `year`, else biblatex's `date`). biblatex's `journaltitle` and
//!   `location` stand in for `journal` and `address`;
//! * every other field follows as a list under the item, `name: value` in
//!   file order — `doi` linked to `https://doi.org/…`, `url` to itself;
//! * `@string` definitions are expanded, `#` concatenations joined, the
//!   month macros (`jan` … `dec`) spelled out; `@comment`, `@preamble` and
//!   the text between entries are skipped;
//! * LaTeX in the values is decoded: accents (`{\"o}`, `\'{e}`, `\c c`,
//!   `\v{s}`, …) composed, letters (`\ss`, `\o`, `\ae`, …), escaped
//!   specials (`\&`, `\%`), `--` / `---` dashes, quotes and ties; font
//!   commands (`\textit{…}`, `\emph{…}`) keep their text, the case braces
//!   are dropped, `$…$` math stays as written.
//!
//! A file with no entry at all is read as the plain text it used to be.
//!
//! The backend builds its item tree alone; the nodes the Markdown-family
//! exports read are lowered from it (#1426).

use std::collections::HashMap;

use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeFlavor, TreeKind};
use docling_core::DoclingDocument;
use unicode_normalization::UnicodeNormalization;

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// The BibTeX reader (#1693): see the module docs.
#[derive(Debug, Default, Clone, Copy)]
pub struct BibtexBackend;

impl DeclarativeBackend for BibtexBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = source.text()?;
        let entries = parse(&text);
        if entries.is_empty() {
            return Ok(crate::backend::text::paragraphs_document(source, &text));
        }
        let mut tree = ItemTree::default();
        let list = tree.add_list(None);
        for entry in &entries {
            add_entry(&mut tree, list, entry);
        }
        let mut doc = DoclingDocument::new(&source.name);
        tree.inline_whitespace = true;
        doc.tree = Some(tree);
        super::lower::lower_tree(&mut doc, TreeFlavor::Backend);
        Ok(doc)
    }
}

// ---------------------------------------------------------------------------
// Parsing

/// One entry: its type (lower case), citation key and fields, the fields'
/// names lower-cased and their values expanded but not yet decoded.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    kind: String,
    key: String,
    fields: Vec<(String, String)>,
}

impl Entry {
    fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    }
}

/// BibTeX's predefined month macros.
fn month_macro(name: &str) -> Option<&'static str> {
    Some(match name {
        "jan" => "January",
        "feb" => "February",
        "mar" => "March",
        "apr" => "April",
        "may" => "May",
        "jun" => "June",
        "jul" => "July",
        "aug" => "August",
        "sep" => "September",
        "oct" => "October",
        "nov" => "November",
        "dec" => "December",
        _ => return None,
    })
}

/// A cursor over the file's characters (a `Vec<char>`, so no offset can
/// land inside a multi-byte character).
struct Cursor {
    chars: Vec<char>,
    at: usize,
}

impl Cursor {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    /// An identifier: anything up to whitespace or one of BibTeX's
    /// delimiters.
    fn ident(&mut self) -> String {
        let start = self.at;
        while self
            .peek()
            .is_some_and(|c| !c.is_whitespace() && !"{}()=,#\"@".contains(c))
        {
            self.at += 1;
        }
        self.chars[start..self.at].iter().collect()
    }

    /// The body of a `{…}` group, the cursor on its `{`; nested braces kept.
    /// `None` when it never closes.
    fn braced(&mut self) -> Option<String> {
        let start = self.at + 1;
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(self.chars[start..self.at - 1].iter().collect());
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The body of a `"…"` string, the cursor on its `"`; a quote inside
    /// braces does not end it.
    fn quoted(&mut self) -> Option<String> {
        let start = self.at + 1;
        self.at += 1;
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                '"' if depth == 0 => {
                    return Some(self.chars[start..self.at - 1].iter().collect());
                }
                _ => {}
            }
        }
        None
    }

    /// A value: pieces joined by `#` — braced or quoted text, a number, or
    /// a macro (`@string` name, month) — whitespace runs squashed as BibTeX
    /// does. `None` on a malformed value.
    fn value(&mut self, strings: &HashMap<String, String>) -> Option<String> {
        let mut out = String::new();
        loop {
            self.skip_ws();
            match self.peek()? {
                '{' => out.push_str(&self.braced()?),
                '"' => out.push_str(&self.quoted()?),
                _ => {
                    let name = self.ident();
                    if name.is_empty() {
                        return None;
                    }
                    let lower = name.to_lowercase();
                    if name.chars().all(|c| c.is_ascii_digit()) {
                        out.push_str(&name);
                    } else if let Some(v) = strings.get(&lower) {
                        out.push_str(v);
                    } else if let Some(m) = month_macro(&lower) {
                        out.push_str(m);
                    }
                    // An undefined macro is empty, as BibTeX reads it.
                }
            }
            self.skip_ws();
            if self.peek() == Some('#') {
                self.at += 1;
            } else {
                return Some(out.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
}

/// The entries of a `.bib` file, in file order. A malformed entry is
/// skipped up to the next `@`.
fn parse(text: &str) -> Vec<Entry> {
    let mut cur = Cursor {
        chars: text.chars().collect(),
        at: 0,
    };
    let mut strings: HashMap<String, String> = HashMap::new();
    let mut entries = Vec::new();
    while let Some(c) = cur.peek() {
        cur.at += 1;
        if c != '@' {
            continue;
        }
        cur.skip_ws();
        let kind = cur.ident().to_lowercase();
        cur.skip_ws();
        let close = match cur.peek() {
            Some('{') => '}',
            Some('(') => ')',
            _ => continue,
        };
        match kind.as_str() {
            "comment" | "preamble" => {
                if close == '}' {
                    cur.braced();
                } else {
                    skip_parens(&mut cur);
                }
            }
            "string" => {
                cur.at += 1;
                cur.skip_ws();
                let name = cur.ident().to_lowercase();
                cur.skip_ws();
                if cur.peek() == Some('=') {
                    cur.at += 1;
                    if let Some(v) = cur.value(&strings) {
                        strings.insert(name, v);
                    }
                }
            }
            _ if !kind.is_empty() => {
                cur.at += 1;
                if let Some(entry) = entry_body(&mut cur, kind, close, &strings) {
                    entries.push(entry);
                }
            }
            _ => {}
        }
    }
    entries
}

fn skip_parens(cur: &mut Cursor) {
    let mut depth = 0usize;
    while let Some(c) = cur.peek() {
        cur.at += 1;
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            _ => {}
        }
    }
}

/// An entry's key and fields, the cursor past its opening delimiter.
fn entry_body(
    cur: &mut Cursor,
    kind: String,
    close: char,
    strings: &HashMap<String, String>,
) -> Option<Entry> {
    cur.skip_ws();
    let start = cur.at;
    while cur
        .peek()
        .is_some_and(|c| c != ',' && c != close && !c.is_whitespace())
    {
        cur.at += 1;
    }
    let key: String = cur.chars[start..cur.at].iter().collect();
    let mut fields = Vec::new();
    loop {
        cur.skip_ws();
        match cur.peek() {
            None => break,
            Some(c) if c == close => {
                cur.at += 1;
                break;
            }
            Some(',') => {
                cur.at += 1;
                continue;
            }
            Some('@') => break,
            _ => {}
        }
        let name = cur.ident().to_lowercase();
        cur.skip_ws();
        if name.is_empty() || cur.peek() != Some('=') {
            return None;
        }
        cur.at += 1;
        let value = cur.value(strings)?;
        fields.push((name, value));
    }
    Some(Entry { kind, key, fields })
}

// ---------------------------------------------------------------------------
// LaTeX in the values

/// The combining mark of a LaTeX text accent command (latex2text's table).
fn accent(name: &str) -> Option<char> {
    Some(match name {
        "'" => '\u{301}',
        "`" => '\u{300}',
        "\"" => '\u{308}',
        "^" => '\u{302}',
        "~" => '\u{303}',
        "=" => '\u{304}',
        "." => '\u{307}',
        "c" => '\u{327}',
        "H" => '\u{30B}',
        "k" => '\u{328}',
        "b" => '\u{331}',
        "d" => '\u{323}',
        "r" => '\u{30A}',
        "u" => '\u{306}',
        "v" => '\u{30C}',
        _ => return None,
    })
}

/// A letter command's character.
fn letter(name: &str) -> Option<&'static str> {
    Some(match name {
        "oe" => "\u{153}",
        "OE" => "\u{152}",
        "ae" => "\u{e6}",
        "AE" => "\u{c6}",
        "aa" => "\u{e5}",
        "AA" => "\u{c5}",
        "o" => "\u{f8}",
        "O" => "\u{d8}",
        "ss" => "\u{df}",
        "L" => "\u{141}",
        "l" => "\u{142}",
        "i" => "\u{131}",
        "j" => "\u{237}",
        "dh" => "\u{f0}",
        "DH" => "\u{d0}",
        "th" => "\u{fe}",
        "TH" => "\u{de}",
        "copyright" => "\u{a9}",
        "textregistered" => "\u{ae}",
        "texttrademark" => "\u{2122}",
        "dag" => "\u{2020}",
        "S" => "\u{a7}",
        "P" => "\u{b6}",
        "pounds" => "\u{a3}",
        "euro" => "\u{20ac}",
        "textendash" => "\u{2013}",
        "textemdash" => "\u{2014}",
        "ldots" | "dots" | "textellipsis" => "\u{2026}",
        "LaTeX" => "LaTeX",
        "TeX" => "TeX",
        "BibTeX" => "BibTeX",
        "textbackslash" => "\\",
        "textasciitilde" => "~",
        "textasciicircum" => "^",
        "textbar" => "|",
        "textless" => "<",
        "textgreater" => ">",
        "textquoteleft" => "\u{2018}",
        "textquoteright" => "\u{2019}",
        "textquotedblleft" => "\u{201c}",
        "textquotedblright" => "\u{201d}",
        _ => return None,
    })
}

/// How deep braced groups may nest before the rest is kept as written (a
/// crafted value must not overflow the stack).
const MAX_DEPTH: usize = 64;

/// A value's text: see the module docs.
fn decode(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut at = 0;
    let out = decode_run(&chars, &mut at, 0, false);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Decode from `*at` to the end, or to the `}` closing a group when
/// `in_group`.
fn decode_run(chars: &[char], at: &mut usize, depth: usize, in_group: bool) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.get(*at) {
        *at += 1;
        match c {
            '}' if in_group => return out,
            '}' => {}
            '{' => {
                if depth >= MAX_DEPTH {
                    out.push('{');
                } else {
                    out.push_str(&decode_run(chars, at, depth + 1, true));
                }
            }
            '\\' => out.push_str(&command(chars, at, depth)),
            '$' => {
                // Math as written, up to the closing `$`.
                out.push('$');
                while let Some(&m) = chars.get(*at) {
                    *at += 1;
                    out.push(m);
                    if m == '$' {
                        break;
                    }
                }
            }
            '~' => out.push(' '),
            '-' if chars.get(*at) == Some(&'-') => {
                if chars.get(*at + 1) == Some(&'-') {
                    *at += 2;
                    out.push('\u{2014}');
                } else {
                    *at += 1;
                    out.push('\u{2013}');
                }
            }
            '`' if chars.get(*at) == Some(&'`') => {
                *at += 1;
                out.push('\u{201c}');
            }
            '\'' if chars.get(*at) == Some(&'\'') => {
                *at += 1;
                out.push('\u{201d}');
            }
            c => out.push(c),
        }
    }
    out
}

/// A command's text, the cursor past its backslash.
fn command(chars: &[char], at: &mut usize, depth: usize) -> String {
    let Some(&first) = chars.get(*at) else {
        return String::new();
    };
    *at += 1;
    let name: String = if first.is_ascii_alphabetic() {
        let mut name = String::from(first);
        while let Some(&c) = chars.get(*at).filter(|c| c.is_ascii_alphabetic()) {
            name.push(c);
            *at += 1;
        }
        // A control word swallows the spaces after it.
        while chars.get(*at).is_some_and(|c| c.is_whitespace()) {
            *at += 1;
        }
        name
    } else {
        match first {
            '&' | '%' | '$' | '#' | '_' | '{' | '}' => return first.to_string(),
            '\\' => return " ".to_string(),
            ' ' | ',' | ';' | ':' | '!' => return " ".to_string(),
            '-' | '/' => return String::new(),
            c => c.to_string(),
        }
    };
    if let Some(mark) = accent(&name) {
        // The argument: a group, or the next character (past spaces).
        while chars.get(*at).is_some_and(|c| c.is_whitespace()) {
            *at += 1;
        }
        let base = match chars.get(*at) {
            Some('{') if depth < MAX_DEPTH => {
                *at += 1;
                decode_run(chars, at, depth + 1, true)
            }
            Some('\\') => {
                *at += 1;
                command(chars, at, depth)
            }
            Some(&c) => {
                *at += 1;
                c.to_string()
            }
            None => " ".to_string(),
        };
        let mut out = String::new();
        for ch in base.trim().chars() {
            let ch = match ch {
                '\u{131}' => 'i',
                '\u{237}' => 'j',
                c => c,
            };
            out.extend([ch, mark].into_iter().nfc());
        }
        return out;
    }
    if let Some(text) = letter(&name) {
        // `\ss{}`: the empty group ends the word.
        if chars.get(*at) == Some(&'{') && chars.get(*at + 1) == Some(&'}') {
            *at += 2;
        }
        return text.to_string();
    }
    match name.as_str() {
        // `\href{url}{text}`: the text.
        "href" => {
            skip_group(chars, at);
            group_arg(chars, at, depth).unwrap_or_default()
        }
        // `\url{…}` and the font and box commands: their argument's text;
        // any other command with a group: the group's; without: nothing.
        _ => group_arg(chars, at, depth).unwrap_or_default(),
    }
}

/// The decoded text of a `{…}` argument at the cursor (past spaces).
fn group_arg(chars: &[char], at: &mut usize, depth: usize) -> Option<String> {
    let mut i = *at;
    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    if chars.get(i) != Some(&'{') || depth >= MAX_DEPTH {
        return None;
    }
    *at = i + 1;
    Some(decode_run(chars, at, depth + 1, true))
}

fn skip_group(chars: &[char], at: &mut usize) {
    let _ = group_arg(chars, at, MAX_DEPTH - 1);
}

/// A URL or DOI as written: braces dropped, escaped specials unescaped, no
/// other LaTeX read.
fn verbatim(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' => {}
            '\\' if chars.peek().is_some_and(|n| "&%$#_~{}".contains(*n)) => {
                out.extend(chars.next());
            }
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Names

/// `raw` split at its top-level occurrences of `sep` (whole words for
/// `and`), braces kept.
fn split_top(raw: &str, is_and: bool) -> Vec<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 && !is_and => {
                parts.push(chars[start..i].iter().collect());
                start = i + 1;
            }
            c if depth == 0 && is_and && c.is_whitespace() => {
                let word: Vec<char> = chars[i + 1..].iter().take(4).copied().collect();
                if let [a, n, d, ws] = word.as_slice() {
                    let is_word = a.eq_ignore_ascii_case(&'a')
                        && n.eq_ignore_ascii_case(&'n')
                        && d.eq_ignore_ascii_case(&'d')
                        && ws.is_whitespace();
                    if !is_word {
                        i += 1;
                        continue;
                    }
                    parts.push(chars[start..i].iter().collect());
                    start = i + 4;
                    i += 4;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(chars[start..].iter().collect());
    parts
        .into_iter()
        .map(|p: String| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// One name as it reads: `Last, First` → `First Last`, `von Last, Jr,
/// First` → `First von Last, Jr`.
fn name(raw: &str) -> String {
    let parts = split_top(raw, false);
    let text = match parts.as_slice() {
        [last, first] => format!("{first} {last}"),
        [last, jr, first, ..] => format!("{first} {last}, {jr}"),
        _ => raw.to_string(),
    };
    decode(&text)
}

/// A name list as it reads: `A`, `A and B`, `A, B, and C`, `A et al.`.
fn names(raw: &str) -> (String, usize) {
    let mut list: Vec<String> = split_top(raw, true);
    let others = list
        .last()
        .is_some_and(|n| n.eq_ignore_ascii_case("others"));
    if others {
        list.pop();
    }
    let list: Vec<String> = list.iter().map(|n| name(n)).collect();
    let count = list.len() + usize::from(others);
    let text = if others {
        format!("{} et al.", list.join(", "))
    } else {
        match list.as_slice() {
            [] => String::new(),
            [a] => a.clone(),
            [a, b] => format!("{a} and {b}"),
            [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
        }
    };
    (text, count)
}

// ---------------------------------------------------------------------------
// The tree

/// The fields the reference line reads; the others follow under the item.
const CITED: &[&str] = &[
    "author",
    "title",
    "journal",
    "journaltitle",
    "booktitle",
    "volume",
    "number",
    "pages",
    "publisher",
    "school",
    "institution",
    "organization",
    "howpublished",
    "address",
    "location",
    "month",
    "year",
];

/// Entry types whose title is a book's, set in italics as `plain` does.
fn book_like(kind: &str) -> bool {
    matches!(
        kind,
        "book"
            | "booklet"
            | "manual"
            | "proceedings"
            | "phdthesis"
            | "mastersthesis"
            | "thesis"
            | "misc"
            | "unpublished"
            | "online"
            | "collection"
            | "mvbook"
    )
}

#[derive(Default)]
struct Runs(Vec<(String, bool, bool, Option<String>)>);

impl Runs {
    fn push(&mut self, text: &str, bold: bool, italic: bool, link: Option<String>) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.0.last_mut() {
            if last.1 == bold && last.2 == italic && last.3.is_none() && link.is_none() {
                last.0.push_str(text);
                return;
            }
        }
        self.0.push((text.to_string(), bold, italic, link));
    }

    fn plain(&mut self, text: &str) {
        self.push(text, false, false, None);
    }

    fn ends_with_stop(&self) -> bool {
        self.0
            .last()
            .is_some_and(|r| r.0.trim_end().ends_with(['.', '?', '!']))
    }

    /// Close a sentence of the reference: `. `, unless it already ends in
    /// a stop.
    fn stop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        if self.ends_with_stop() {
            self.plain(" ");
        } else {
            self.plain(". ");
        }
    }
}

fn text_kind(label: &str, text: String, fmt: Option<Formatting>, link: Option<String>) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text,
        orig: None,
        formatting: fmt,
        hyperlink: link,
        level: None,
        list: (label == "list_item").then(ListMeta::default),
    }
}

/// `runs` as the text of a list item of `list`: one run plain, several an
/// inline group.
fn add_item(tree: &mut ItemTree, list: usize, mut runs: Runs) -> usize {
    if let Some(last) = runs.0.last_mut() {
        let trimmed = last.0.trim_end().len();
        last.0.truncate(trimmed);
    }
    runs.0.retain(|r| !r.0.is_empty());
    if let [(text, false, false, link)] = runs.0.as_slice() {
        return tree.add(
            Some(list),
            None,
            text_kind("list_item", text.clone(), None, link.clone()),
        );
    }
    let item = tree.add(
        Some(list),
        None,
        text_kind("list_item", String::new(), None, None),
    );
    let group = tree.add(
        Some(item),
        None,
        TreeKind::Group {
            label: "inline".into(),
            name: "group".into(),
        },
    );
    for (text, bold, italic, link) in runs.0 {
        let fmt = (bold || italic).then(|| Formatting {
            bold,
            italic,
            ..Formatting::default()
        });
        tree.add(Some(group), None, text_kind("text", text, fmt, link));
    }
    item
}

fn add_entry(tree: &mut ItemTree, list: usize, entry: &Entry) {
    let field = |name: &str| entry.get(name).map(decode).filter(|v| !v.is_empty());
    let mut runs = Runs::default();
    let mut used: Vec<&str> = CITED.to_vec();
    if !entry.key.is_empty() {
        runs.push(&entry.key, true, false, None);
        runs.plain(" ");
    }
    let mut started = false;
    if let Some(author) = entry.get("author") {
        runs.plain(&names(author).0);
        started = true;
    } else if let Some(editor) = entry.get("editor") {
        let (text, count) = names(editor);
        runs.plain(&text);
        runs.plain(if count > 1 { ", editors" } else { ", editor" });
        used.push("editor");
        started = true;
    }
    let close = |runs: &mut Runs, started: &mut bool| {
        if *started {
            runs.stop();
        }
        *started = true;
    };
    if let Some(title) = field("title") {
        close(&mut runs, &mut started);
        runs.push(&title, false, book_like(&entry.kind), None);
    }
    let container = field("journal").or_else(|| field("journaltitle"));
    let numbers = {
        let volume = field("volume");
        let number = field("number");
        let pages = field("pages");
        let mut s = String::new();
        if let Some(v) = &volume {
            s.push_str(v);
        }
        if let Some(n) = &number {
            if volume.is_some() {
                s.push_str(&format!("({n})"));
            } else {
                s.push_str(&format!("number {n}"));
            }
        }
        if let Some(p) = &pages {
            if s.is_empty() {
                let word = if p.contains(['\u{2013}', '-', ',']) {
                    "pages"
                } else {
                    "page"
                };
                s.push_str(&format!("{word} {p}"));
            } else {
                s.push(':');
                s.push_str(p);
            }
        }
        s
    };
    if let Some(journal) = container {
        close(&mut runs, &mut started);
        runs.push(&journal, false, true, None);
        if !numbers.is_empty() {
            runs.plain(", ");
            runs.plain(&numbers);
        }
    } else if let Some(book) = field("booktitle") {
        close(&mut runs, &mut started);
        runs.plain("In ");
        runs.push(&book, false, true, None);
        if !numbers.is_empty() {
            runs.plain(", ");
            runs.plain(&numbers);
        }
    } else if !numbers.is_empty() {
        close(&mut runs, &mut started);
        runs.plain(&numbers);
    }
    let by = [
        "publisher",
        "school",
        "institution",
        "organization",
        "howpublished",
    ]
    .iter()
    .filter_map(|f| field(f))
    .collect::<Vec<_>>();
    let place = field("address").or_else(|| field("location"));
    let published: Vec<String> = by.into_iter().chain(place).collect();
    if !published.is_empty() {
        close(&mut runs, &mut started);
        runs.plain(&published.join(", "));
    }
    let date = match (field("month"), field("year")) {
        (Some(m), Some(y)) => Some(format!("{m} {y}")),
        (None, Some(y)) => Some(y),
        (Some(m), None) => Some(m),
        (None, None) => {
            used.push("date");
            field("date")
        }
    };
    if let Some(date) = date {
        if started {
            runs.plain(", ");
        }
        runs.plain(&date);
        started = true;
    }
    if started && !runs.ends_with_stop() {
        runs.plain(".");
    }
    let item = add_item(tree, list, runs);
    let rest: Vec<&(String, String)> = entry
        .fields
        .iter()
        .filter(|(n, v)| !used.contains(&n.as_str()) && !v.trim().is_empty())
        .collect();
    if rest.is_empty() {
        return;
    }
    let fields = tree.add_list(Some(item));
    for (name, raw) in rest {
        let mut runs = Runs::default();
        runs.plain(&format!("{name}: "));
        match name.as_str() {
            "doi" => {
                let doi = verbatim(raw);
                let href = if doi.starts_with("http://") || doi.starts_with("https://") {
                    doi.clone()
                } else {
                    format!("https://doi.org/{doi}")
                };
                runs.push(&doi, false, false, Some(href));
            }
            "url" => {
                let url = verbatim(raw);
                runs.push(&url, false, false, Some(url.clone()));
            }
            _ => runs.plain(&decode(raw)),
        }
        add_item(tree, fields, runs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn markdown(bib: &str) -> String {
        let source =
            SourceDocument::from_bytes("refs.bib", InputFormat::Bibtex, bib.as_bytes().to_vec());
        BibtexBackend
            .convert(&source)
            .expect("converts")
            .export_to_markdown()
    }

    #[test]
    fn parses_strings_concatenation_and_months() {
        let entries = parse(
            "% a comment\n@String{cj = \"The Computer\" # { Journal}}\n\
             @comment{ignored @article{x, title={no}}}\n\
             @Article(knuth84, author = \"Knuth, Donald E.\", journal = cj,\n\
               year = 1984, month = feb, Title = {Literate {P}rogramming})",
        );
        assert_eq!(entries.len(), 1, "{entries:?}");
        let e = &entries[0];
        assert_eq!((e.kind.as_str(), e.key.as_str()), ("article", "knuth84"));
        assert_eq!(e.get("journal"), Some("The Computer Journal"));
        assert_eq!(e.get("month"), Some("February"));
        assert_eq!(e.get("year"), Some("1984"));
        assert_eq!(e.get("title"), Some("Literate {P}rogramming"));
    }

    #[test]
    fn decodes_latex_accents_and_specials() {
        assert_eq!(decode(r#"Schr{\"o}dinger"#), "Schrödinger");
        assert_eq!(decode(r"Erd\H{o}s and Fran\c cois"), "Erdős and François");
        assert_eq!(
            decode(r#"\v{S}koda --- na\"{\i}ve \'{E}cole"#),
            "Škoda — naïve École"
        );
        assert_eq!(
            decode(r"Stra{\ss}e \& {\O}re 10\,\% \o"),
            "Straße & Øre 10 % ø"
        );
        assert_eq!(
            decode(r"pp. 1--10 \emph{in} {\em situ}"),
            "pp. 1–10 in situ"
        );
        assert_eq!(decode(r"``quoted'' $O(n^2)$"), "“quoted” $O(n^2)$");
    }

    #[test]
    fn writes_a_reference_per_entry_with_the_other_fields() {
        let md = markdown(
            "@article{knuth84,\n author = {Knuth, Donald E. and Levy, Silvio and others},\n\
             title = {Literate Programming},\n journal = {The Computer Journal},\n\
             volume = 27, number = 2, pages = {97--111}, year = 1984,\n\
             doi = {10.1093/comjnl/27.2.97}, keywords = {literate, WEB}}\n\
             @book{lamport, author = {Leslie Lamport}, title = {{\\LaTeX}: A Document Preparation System},\n\
             publisher = {Addison-Wesley}, address = {Reading, MA}, year = {1994}}\n",
        );
        assert_eq!(
            md,
            "- **knuth84** Donald E. Knuth, Silvio Levy et al. Literate Programming. \
             *The Computer Journal*, 27(2):97–111, 1984.\n    \
             - doi: [10.1093/comjnl/27.2.97](https://doi.org/10.1093/comjnl/27.2.97)\n    \
             - keywords: literate, WEB\n\
             - **lamport** Leslie Lamport. *LaTeX: A Document Preparation System*. \
             Addison-Wesley, Reading, MA, 1994.\n",
        );
    }

    #[test]
    fn a_file_without_entries_is_plain_text() {
        assert_eq!(markdown("just some text\n"), "just some text\n");
    }

    #[test]
    fn malformed_input_does_not_panic() {
        for bib in [
            "@article{",
            "@article{k, title = {unclosed",
            "@article{k, title = \"x",
            "@string{a = }",
            "@{}",
            "@article{k, = x}",
            "@article{k, title = {\\'}}",
            "@article{é, tïtle = {\\c}}",
            "@preamble(\"x\"",
        ] {
            let _ = markdown(bib);
        }
        let deep = format!(
            "@misc{{k, title = {}x{}}}",
            "{".repeat(500),
            "}".repeat(500)
        );
        assert!(markdown(&deep).contains("**k**"));
    }
}
