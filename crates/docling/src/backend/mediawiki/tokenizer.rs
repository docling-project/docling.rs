//! The wikitext tokenizer: a port of docling's
//! `docling/backend/xml/mediawiki/_tokenizer.py` (docling#5536), itself
//! adapted from mwparserfromhell v0.7.2's pure-Python tokenizer (MIT,
//! © 2012–2025 Ben Kurtovic). Kept call-for-call — the same contexts, the
//! same bad-route memoization, the same closing-position precomputation and
//! the same work accounting — because the token stream *is* the grammar:
//! every backtracking decision (an unclosed `''`, a `{{` that is text, a
//! `<p>` without a closer) decides what the page renders as, and the work
//! budget decides when a page falls back to plain text. A route that fails
//! is Python's `BadRoute` exception, here [`Fail::BadRoute`] threaded
//! through `Result`.

use std::collections::{HashMap, HashSet};

// Local contexts (`_contexts.py`).
const TEMPLATE_NAME: u64 = 1 << 0;
const TEMPLATE_PARAM_KEY: u64 = 1 << 1;
const TEMPLATE_PARAM_VALUE: u64 = 1 << 2;
const TEMPLATE: u64 = TEMPLATE_NAME | TEMPLATE_PARAM_KEY | TEMPLATE_PARAM_VALUE;
const ARGUMENT_NAME: u64 = 1 << 3;
const ARGUMENT_DEFAULT: u64 = 1 << 4;
const ARGUMENT: u64 = ARGUMENT_NAME | ARGUMENT_DEFAULT;
const WIKILINK_TITLE: u64 = 1 << 5;
const WIKILINK_TEXT: u64 = 1 << 6;
const WIKILINK: u64 = WIKILINK_TITLE | WIKILINK_TEXT;
const EXT_LINK_URI: u64 = 1 << 7;
const EXT_LINK_TITLE: u64 = 1 << 8;
const EXT_LINK: u64 = EXT_LINK_URI | EXT_LINK_TITLE;
const HEADING_LEVEL_1: u64 = 1 << 9;
const HEADING: u64 = 0b11_1111 << 9;
const TAG_OPEN: u64 = 1 << 15;
const TAG_ATTR: u64 = 1 << 16;
const TAG_BODY: u64 = 1 << 17;
const TAG_CLOSE: u64 = 1 << 18;
const TAG: u64 = TAG_OPEN | TAG_ATTR | TAG_BODY | TAG_CLOSE;
const STYLE_ITALICS: u64 = 1 << 19;
const STYLE_BOLD: u64 = 1 << 20;
const STYLE_PASS_AGAIN: u64 = 1 << 21;
const STYLE_SECOND_PASS: u64 = 1 << 22;
const STYLE: u64 = STYLE_ITALICS | STYLE_BOLD | STYLE_PASS_AGAIN | STYLE_SECOND_PASS;
const DL_TERM: u64 = 1 << 23;
const HAS_TEXT: u64 = 1 << 24;
const FAIL_ON_TEXT: u64 = 1 << 25;
const FAIL_NEXT: u64 = 1 << 26;
const FAIL_ON_LBRACE: u64 = 1 << 27;
const FAIL_ON_RBRACE: u64 = 1 << 28;
const FAIL_ON_EQUALS: u64 = 1 << 29;
const HAS_TEMPLATE: u64 = 1 << 30;
const TABLE_OPEN: u64 = 1 << 31;
const TABLE_CELL_OPEN: u64 = 1 << 32;
const TABLE_CELL_STYLE: u64 = 1 << 33;
const TABLE_ROW_OPEN: u64 = 1 << 34;
const TABLE_TD_LINE: u64 = 1 << 35;
const TABLE_TH_LINE: u64 = 1 << 36;
const TABLE_CELL_LINE_CONTEXTS: u64 = TABLE_TD_LINE | TABLE_TH_LINE | TABLE_CELL_STYLE;
const TABLE: u64 = TABLE_OPEN
    | TABLE_CELL_OPEN
    | TABLE_CELL_STYLE
    | TABLE_ROW_OPEN
    | TABLE_TD_LINE
    | TABLE_TH_LINE;
// Global context.
const GL_HEADING: u64 = 1;
// Aggregates.
const FAIL: u64 = TEMPLATE | ARGUMENT | WIKILINK | EXT_LINK_TITLE | HEADING | TAG | STYLE | TABLE;
const UNSAFE: u64 = TEMPLATE_NAME
    | WIKILINK_TITLE
    | EXT_LINK_TITLE
    | TEMPLATE_PARAM_KEY
    | ARGUMENT_NAME
    | TAG_CLOSE;
const DOUBLE: u64 = TEMPLATE_PARAM_KEY | TAG_CLOSE | TABLE_ROW_OPEN;
const NO_WIKILINKS: u64 = TEMPLATE_NAME | ARGUMENT_NAME | WIKILINK_TITLE | EXT_LINK_URI;
const NO_EXT_LINKS: u64 = TEMPLATE_NAME | ARGUMENT_NAME | WIKILINK_TITLE | EXT_LINK;

// `TagOpenData` contexts.
const CX_NAME: u32 = 1 << 0;
const CX_ATTR_READY: u32 = 1 << 1;
const CX_ATTR_NAME: u32 = 1 << 2;
const CX_ATTR_VALUE: u32 = 1 << 3;
const CX_QUOTED: u32 = 1 << 4;
const CX_NOTE_SPACE: u32 = 1 << 5;
const CX_NOTE_EQUALS: u32 = 1 << 6;
const CX_NOTE_QUOTE: u32 = 1 << 7;

const MAX_DEPTH: usize = 100;
const MAX_LIST_DEPTH: usize = 32;
/// Upstream's `MAX_WORK_PER_CHAR`: a page may cost this many segment reads
/// per character (plus 1024) before it falls back to plain text.
pub(crate) const MAX_WORK_PER_CHAR: usize = 64;

const URI_SCHEME_CHARS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+.-";

/// One token (`_tokens.py`). Only the fields the renderer reads are kept —
/// the attribute paddings mwparserfromhell records for round-tripping are
/// not needed to render.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Text(String),
    TemplateOpen,
    TemplateParamSeparator,
    TemplateParamEquals,
    TemplateClose,
    ArgumentOpen,
    ArgumentSeparator,
    ArgumentClose,
    WikilinkOpen,
    WikilinkSeparator,
    WikilinkClose,
    ExternalLinkOpen,
    ExternalLinkSeparator,
    ExternalLinkClose,
    HtmlEntityStart,
    HtmlEntityNumeric,
    HtmlEntityHex(String),
    HtmlEntityEnd,
    HeadingStart(usize),
    HeadingEnd,
    CommentStart,
    CommentEnd,
    /// `<` — `wiki_markup` is the wiki syntax the tag came from (`''`,
    /// `*`, `{|`, `|`, …), `None` for a literal HTML tag.
    TagOpenOpen(Option<String>),
    TagAttrStart,
    TagAttrEquals,
    TagAttrQuote,
    TagCloseOpen,
    TagCloseSelfclose,
    TagOpenClose,
    TagCloseClose,
}

/// Why a route stopped.
#[derive(Debug)]
pub(crate) enum Fail {
    /// The current route is invalid (Python's `BadRoute`), with the context
    /// the failing stack had.
    BadRoute(u64),
    /// The page's read budget is spent (`TokenizerWorkLimitError`): the
    /// caller keeps the page as plain text.
    WorkLimit,
    /// An internal invariant broke (`ParserError`).
    Parser(&'static str),
}

type R<T> = Result<T, Fail>;

/// A read relative to the head: a segment, or before the start / past the
/// end of the input (`START` / `END`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Seg<'a> {
    S(&'a str),
    Start,
    End,
}

impl<'a> Seg<'a> {
    fn is(self, s: &str) -> bool {
        matches!(self, Seg::S(x) if x == s)
    }
    fn is_line_start(self) -> bool {
        matches!(self, Seg::Start) || self.is("\n")
    }
    fn is_marker(self) -> bool {
        match self {
            Seg::Start | Seg::End => true,
            Seg::S(s) => {
                let mut c = s.chars();
                matches!((c.next(), c.next()), (Some(ch), None) if "{}[]<>|=&'\"#*;:/-!\n".contains(ch))
            }
        }
    }
    fn is_space(self) -> bool {
        matches!(self, Seg::S(s) if !s.is_empty() && s.chars().all(char::is_whitespace))
    }
    fn contains_space(self) -> bool {
        matches!(self, Seg::S(s) if s.contains(' '))
    }
    fn str(self) -> &'a str {
        match self {
            Seg::S(s) => s,
            _ => "",
        }
    }
}

/// Is `c` one of the characters the input is split at (upstream's `regex`)?
fn is_split_char(c: char) -> bool {
    "{}[]<>|=&'#*;:/\\\"-!\n".contains(c)
}

/// `normalize_tag_name`: right-stripped and lowercased.
pub(crate) fn normalize_tag_name(name: &str) -> String {
    name.trim_end().to_lowercase()
}

const PARSER_BLACKLIST: &[&str] = &[
    "categorytree",
    "ce",
    "chem",
    "gallery",
    "graph",
    "hiero",
    "imagemap",
    "inputbox",
    "math",
    "nowiki",
    "pre",
    "score",
    "section",
    "source",
    "syntaxhighlight",
    "templatedata",
    "timeline",
];
const SINGLE_ONLY: &[&str] = &["br", "wbr", "hr", "meta", "link", "img"];
const SINGLE: &[&str] = &[
    "br", "wbr", "hr", "meta", "link", "img", "li", "dt", "dd", "th", "td", "tr",
];

fn is_parsable(tag: &str) -> bool {
    !PARSER_BLACKLIST.contains(&tag.to_lowercase().as_str())
}
fn is_single(tag: &str) -> bool {
    SINGLE.contains(&tag.to_lowercase().as_str())
}
fn is_single_only(tag: &str) -> bool {
    SINGLE_ONLY.contains(&tag.to_lowercase().as_str())
}

/// `is_scheme`: MediaWiki's URL protocols; `true` = needs `//`.
fn is_scheme(scheme: &str, slashes: bool) -> bool {
    const SCHEMES: &[(&str, bool)] = &[
        ("bitcoin", false),
        ("ftp", true),
        ("ftps", true),
        ("geo", false),
        ("git", true),
        ("gopher", true),
        ("http", true),
        ("https", true),
        ("irc", true),
        ("ircs", true),
        ("magnet", false),
        ("mailto", false),
        ("mms", true),
        ("news", false),
        ("nntp", true),
        ("redis", true),
        ("sftp", true),
        ("sip", false),
        ("sips", false),
        ("sms", false),
        ("ssh", true),
        ("svn", true),
        ("tel", false),
        ("telnet", true),
        ("urn", false),
        ("worldwind", true),
        ("xmpp", false),
    ];
    let scheme = scheme.to_lowercase();
    SCHEMES
        .iter()
        .find(|(s, _)| *s == scheme)
        .is_some_and(|&(_, needs_slashes)| slashes || !needs_slashes)
}

fn markup_tag(markup: &str) -> &'static str {
    match markup {
        "#" | "*" => "li",
        ";" => "dt",
        _ => "dd",
    }
}

/// `parse_entity`: the tokens of a valid, `;`-terminated entity body.
fn parse_entity(body: &str, numeric: bool) -> Option<Vec<Tok>> {
    let mut out = vec![Tok::HtmlEntityStart];
    let mut body = body;
    if numeric {
        out.push(Tok::HtmlEntityNumeric);
        let (radix, max_digits) =
            if let Some(first) = body.chars().next().filter(|c| matches!(c, 'x' | 'X')) {
                out.push(Tok::HtmlEntityHex(first.to_string()));
                body = &body[1..];
                (16, 6)
            } else {
                (10, 7)
            };
        let significant = body.trim_start_matches('0');
        if significant.is_empty()
            || significant.chars().count() > max_digits
            || !significant.chars().all(|c| c.is_digit(radix))
            || u32::from_str_radix(significant, radix).map_or(true, |n| n > 0x10FFFF)
        {
            return None;
        }
        body = significant;
    } else if !is_named_entity(body) {
        return None;
    }
    out.push(Tok::Text(body.to_string()));
    out.push(Tok::HtmlEntityEnd);
    Some(out)
}

/// `html.entities.entitydefs` membership. The HTML5 table stands in for
/// Python's HTML 4 list (a superset: a few more names, `&Tab;` say, resolve
/// here than upstream; both decode them the same way).
fn is_named_entity(name: &str) -> bool {
    !name.is_empty()
        && web_atoms::NAMED_ENTITIES
            .get(format!("{name};").as_str())
            .is_some_and(|&(a, _)| a != 0)
}

/// `ClosingPositions`: the last possible position of each closing
/// delimiter, so an opener with no closer after it fails without a scan.
#[derive(Default)]
struct Closers {
    brace: isize,
    bracket: isize,
    comment: isize,
    table: isize,
    tag_end: isize,
    tags: HashMap<String, isize>,
}

impl Closers {
    fn from_segments(segments: &[&str]) -> Self {
        let mut p = Closers {
            brace: -1,
            bracket: -1,
            comment: -1,
            table: -1,
            tag_end: -1,
            tags: HashMap::new(),
        };
        let (mut previous, mut before_previous) = ("", "");
        let mut closing_tag_start: Option<usize> = None;
        for (index, &segment) in segments.iter().enumerate() {
            let i = index as isize;
            match segment {
                "}" => {
                    if previous == "}" {
                        p.brace = i - 1;
                    } else if previous == "|" {
                        p.table = i - 1;
                    }
                }
                "]" => p.bracket = i,
                ">" => {
                    p.tag_end = i;
                    if previous == "-" && before_previous == "-" {
                        p.comment = i - 2;
                    }
                    if let Some(start) = closing_tag_start.take() {
                        let name = normalize_tag_name(&segments[start + 2..index].concat());
                        p.tags.insert(name, start as isize);
                    }
                }
                "<" => closing_tag_start = None,
                "/" if previous == "<" => closing_tag_start = Some(index - 1),
                _ => {}
            }
            before_previous = previous;
            previous = segment;
        }
        p
    }
}

/// `TagOpenData`.
struct TagData {
    context: u32,
    padding_first: String,
    quoter: String,
    reset: usize,
}

impl TagData {
    fn new() -> Self {
        TagData {
            context: CX_NAME,
            padding_first: String::new(),
            quoter: String::new(),
            reset: 0,
        }
    }
}

struct Frame {
    stack: Vec<Tok>,
    context: u64,
    textbuffer: Vec<String>,
    ident: (usize, u64),
}

/// The value a `_parse` returns: the stack, and the heading level when the
/// route ended at a heading closer.
struct Parsed {
    toks: Vec<Tok>,
    level: usize,
}

impl Parsed {
    fn toks(toks: Vec<Tok>) -> Self {
        Parsed { toks, level: 0 }
    }
}

pub(crate) struct Tokenizer<'a> {
    text: Vec<&'a str>,
    /// Characters per segment — Python's `len()` of each, what a read costs.
    lens: Vec<usize>,
    head: usize,
    stacks: Vec<Frame>,
    global: u64,
    depth: usize,
    bad_routes: HashSet<(usize, u64)>,
    closers: Closers,
    /// Reads charged so far (`work`).
    pub(crate) work: usize,
    work_limit: usize,
}

/// The input split as upstream's `regex.split` does: every marker character
/// on its own, the runs between them whole, no empty segments.
fn split_segments(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if is_split_char(c) {
            if start < i {
                out.push(&text[start..i]);
            }
            out.push(&text[i..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `tag_splitter.split`: runs of whitespace / quotes / backslashes and the
/// runs between them, empties dropped.
fn tag_split(text: &str) -> Vec<&str> {
    let class = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\');
    let mut out = Vec::new();
    let mut start = 0;
    let mut current: Option<bool> = None;
    for (i, c) in text.char_indices() {
        let k = class(c);
        if current.is_some_and(|cur| cur != k) {
            out.push(&text[start..i]);
            start = i;
        }
        current = Some(k);
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

impl<'a> Tokenizer<'a> {
    /// `tokenize`: the token list of `text`, reads capped at
    /// `max_work_per_char` per character (+1024) and at what `budget` has
    /// left; the reads are charged to `budget` either way.
    pub(crate) fn tokenize(
        text: &'a str,
        max_work_per_char: usize,
        budget: Option<&mut super::WorkBudget>,
    ) -> Result<(Vec<Tok>, usize), TokenizeError> {
        let chars = text.chars().count();
        let mut limit = max_work_per_char.saturating_mul(chars).saturating_add(1024);
        let mut budget = budget;
        if let Some(b) = budget.as_deref_mut() {
            b.charge(chars)?;
            limit = limit.min(b.remaining());
        }
        let segments = split_segments(text);
        let lens = segments.iter().map(|s| s.chars().count()).collect();
        let closers = Closers::from_segments(&segments);
        let mut t = Tokenizer {
            text: segments,
            lens,
            head: 0,
            stacks: Vec::new(),
            global: 0,
            depth: 0,
            bad_routes: HashSet::new(),
            closers,
            work: 0,
            work_limit: limit,
        };
        let result = t.parse(0, true);
        if let Some(b) = budget {
            b.charge(t.work)?;
        }
        match result {
            Ok(parsed) => {
                if !t.stacks.is_empty() {
                    return Err(TokenizeError::Parser(
                        "tokenizer exited with a non-empty stack",
                    ));
                }
                Ok((parsed.toks, t.work))
            }
            Err(Fail::WorkLimit) => Err(TokenizeError::WorkLimit),
            Err(Fail::BadRoute(_)) => Err(TokenizeError::Parser("tokenizer exited with BadRoute")),
            Err(Fail::Parser(m)) => Err(TokenizeError::Parser(m)),
        }
    }

    // ---- stack plumbing -------------------------------------------------

    fn frame(&mut self) -> &mut Frame {
        self.stacks.last_mut().expect("token stack")
    }
    fn context(&self) -> u64 {
        self.stacks.last().map_or(0, |f| f.context)
    }
    fn set_context(&mut self, c: u64) {
        self.frame().context = c;
    }
    fn stack(&self) -> &Vec<Tok> {
        &self.stacks.last().expect("token stack").stack
    }
    fn stack_ident(&self) -> (usize, u64) {
        self.stacks.last().expect("token stack").ident
    }

    fn push(&mut self, context: u64) -> R<()> {
        let ident = (self.head, context);
        if self.bad_routes.contains(&ident) {
            return Err(Fail::BadRoute(context));
        }
        self.stacks.push(Frame {
            stack: Vec::new(),
            context,
            textbuffer: Vec::new(),
            ident,
        });
        self.depth += 1;
        Ok(())
    }

    fn push_textbuffer(&mut self) {
        let f = self.frame();
        if !f.textbuffer.is_empty() {
            let text = f.textbuffer.concat();
            f.textbuffer.clear();
            f.stack.push(Tok::Text(text));
        }
    }

    fn pop(&mut self) -> Vec<Tok> {
        self.push_textbuffer();
        self.depth -= 1;
        self.stacks.pop().expect("token stack").stack
    }

    fn pop_keep_context(&mut self) -> Vec<Tok> {
        self.push_textbuffer();
        self.depth -= 1;
        let f = self.stacks.pop().expect("token stack");
        self.set_context(f.context);
        f.stack
    }

    fn can_recurse(&self) -> bool {
        self.depth < MAX_DEPTH
    }

    fn memoize_bad_route(&mut self) {
        let ident = self.stack_ident();
        self.bad_routes.insert(ident);
    }

    fn fail_route<T>(&mut self) -> R<T> {
        let context = self.context();
        self.memoize_bad_route();
        self.pop();
        Err(Fail::BadRoute(context))
    }

    fn emit(&mut self, tok: Tok) {
        self.push_textbuffer();
        self.frame().stack.push(tok);
    }

    fn emit_first(&mut self, tok: Tok) {
        self.push_textbuffer();
        self.frame().stack.insert(0, tok);
    }

    fn emit_text(&mut self, text: &str) {
        self.frame().textbuffer.push(text.to_string());
    }

    fn emit_all(&mut self, mut toks: Vec<Tok>) {
        if let Some(Tok::Text(_)) = toks.first() {
            if let Tok::Text(t) = toks.remove(0) {
                self.frame().textbuffer.push(t);
            }
        }
        self.push_textbuffer();
        self.frame().stack.extend(toks);
    }

    fn emit_text_then_stack(&mut self, text: &str) {
        let stack = self.pop();
        self.emit_text(text);
        if !stack.is_empty() {
            self.emit_all(stack);
        }
        self.head -= 1;
    }

    /// `_read`: the segment at `head + delta`, charged to the work limit.
    fn read(&mut self, delta: isize) -> R<Seg<'a>> {
        let index = self.head as isize + delta;
        let seg = (index >= 0 && (index as usize) < self.text.len()).then_some(index as usize);
        self.work += seg.map_or(1, |i| self.lens[i]);
        if self.work > self.work_limit {
            return Err(Fail::WorkLimit);
        }
        Ok(match seg {
            Some(i) => Seg::S(self.text[i]),
            None if index < 0 => Seg::Start,
            None => Seg::End,
        })
    }

    /// The tag name a tag's stack holds at index 1 (`self._stack[1]["text"]`).
    fn stack_tag_name(&self) -> String {
        match self.stack().get(1) {
            Some(Tok::Text(t)) => t.clone(),
            _ => String::new(),
        }
    }

    // ---- templates and arguments ---------------------------------------

    fn parse_template(&mut self, has_content: bool) -> R<()> {
        let reset = self.head;
        let mut context = TEMPLATE_NAME;
        if has_content {
            context |= HAS_TEMPLATE;
        }
        let template = match self.parse(context, true) {
            Ok(p) => p.toks,
            Err(e) => {
                self.head = reset;
                return Err(e);
            }
        };
        self.emit_first(Tok::TemplateOpen);
        self.emit_all(template);
        self.emit(Tok::TemplateClose);
        Ok(())
    }

    fn parse_argument(&mut self) -> R<()> {
        let reset = self.head;
        let argument = match self.parse(ARGUMENT_NAME, true) {
            Ok(p) => p.toks,
            Err(e) => {
                self.head = reset;
                return Err(e);
            }
        };
        self.emit_first(Tok::ArgumentOpen);
        self.emit_all(argument);
        self.emit(Tok::ArgumentClose);
        Ok(())
    }

    fn parse_template_or_argument(&mut self) -> R<()> {
        if self.head as isize >= self.closers.brace {
            self.emit_text("{");
            return Ok(());
        }
        self.head += 2;
        let mut braces = 2;
        while self.read(0)?.is("{") {
            self.head += 1;
            braces += 1;
        }
        let mut has_content = false;
        self.push(0)?;
        while braces > 0 {
            if braces == 1 {
                self.emit_text_then_stack("{");
                return Ok(());
            }
            if braces == 2 {
                match self.parse_template(has_content) {
                    Ok(()) => {}
                    Err(Fail::BadRoute(_)) => {
                        self.emit_text_then_stack("{{");
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
                break;
            }
            match self.parse_argument() {
                Ok(()) => braces -= 3,
                Err(Fail::BadRoute(_)) => match self.parse_template(has_content) {
                    Ok(()) => braces -= 2,
                    Err(Fail::BadRoute(_)) => {
                        let text = "{".repeat(braces);
                        self.emit_text_then_stack(&text);
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                },
                Err(e) => return Err(e),
            }
            if braces > 0 {
                has_content = true;
                self.head += 1;
            }
        }
        let stack = self.pop();
        self.emit_all(stack);
        if self.context() & FAIL_NEXT != 0 {
            let c = self.context() ^ FAIL_NEXT;
            self.set_context(c);
        }
        Ok(())
    }

    fn handle_template_param(&mut self) -> R<()> {
        let ctx = self.context();
        if ctx & TEMPLATE_NAME != 0 {
            if ctx & (HAS_TEXT | HAS_TEMPLATE) == 0 {
                return self.fail_route();
            }
            self.set_context(ctx ^ TEMPLATE_NAME);
        } else if ctx & TEMPLATE_PARAM_VALUE != 0 {
            self.set_context(ctx ^ TEMPLATE_PARAM_VALUE);
        } else {
            let stack = self.pop();
            self.emit_all(stack);
        }
        let c = self.context() | TEMPLATE_PARAM_KEY;
        self.set_context(c);
        self.emit(Tok::TemplateParamSeparator);
        self.push(c)
    }

    fn handle_template_param_value(&mut self) {
        let stack = self.pop();
        self.emit_all(stack);
        let c = (self.context() ^ TEMPLATE_PARAM_KEY) | TEMPLATE_PARAM_VALUE;
        self.set_context(c);
        self.emit(Tok::TemplateParamEquals);
    }

    fn handle_template_end(&mut self) -> R<Parsed> {
        let ctx = self.context();
        if ctx & TEMPLATE_NAME != 0 {
            if ctx & (HAS_TEXT | HAS_TEMPLATE) == 0 {
                return self.fail_route();
            }
        } else if ctx & TEMPLATE_PARAM_KEY != 0 {
            let stack = self.pop();
            self.emit_all(stack);
        }
        self.head += 1;
        Ok(Parsed::toks(self.pop()))
    }

    fn handle_argument_separator(&mut self) {
        let c = (self.context() ^ ARGUMENT_NAME) | ARGUMENT_DEFAULT;
        self.set_context(c);
        self.emit(Tok::ArgumentSeparator);
    }

    // ---- links -----------------------------------------------------------

    fn parse_wikilink(&mut self) -> R<()> {
        let reset = self.head + 1;
        self.head += 2;
        match self.really_parse_external_link(true) {
            Ok((link, _)) => {
                if self.context() & EXT_LINK_TITLE != 0 {
                    // An external link that looks like a wikilink inside an
                    // external link's title is text.
                    self.head = reset;
                    self.emit_text("[[");
                    return Ok(());
                }
                self.emit_text("[");
                self.emit(Tok::ExternalLinkOpen);
                self.emit_all(link);
                self.emit(Tok::ExternalLinkClose);
                Ok(())
            }
            Err(Fail::BadRoute(_)) => {
                self.head = reset + 1;
                let parsed = if (self.closers.bracket) < self.head as isize {
                    Err(Fail::BadRoute(0))
                } else {
                    self.parse(WIKILINK_TITLE, true)
                };
                match parsed {
                    Ok(p) => {
                        self.emit(Tok::WikilinkOpen);
                        self.emit_all(p.toks);
                        self.emit(Tok::WikilinkClose);
                    }
                    Err(Fail::BadRoute(_)) => {
                        self.head = reset;
                        self.emit_text("[[");
                    }
                    Err(e) => return Err(e),
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn handle_wikilink_separator(&mut self) {
        let c = (self.context() ^ WIKILINK_TITLE) | WIKILINK_TEXT;
        self.set_context(c);
        self.emit(Tok::WikilinkSeparator);
    }

    fn parse_bracketed_uri_scheme(&mut self) -> R<()> {
        self.push(EXT_LINK_URI)?;
        if self.read(0)?.is("/") && self.read(1)?.is("/") {
            self.emit_text("//");
            self.head += 2;
        } else {
            let mut scheme = String::new();
            loop {
                let this = self.read(0)?;
                match this {
                    Seg::S(s) if s.chars().all(|c| URI_SCHEME_CHARS.contains(c)) => {
                        scheme.push_str(s);
                        self.emit_text(s);
                        self.head += 1;
                    }
                    _ => break,
                }
            }
            if !self.read(0)?.is(":") {
                return self.fail_route();
            }
            self.emit_text(":");
            self.head += 1;
            let slashes = self.read(0)?.is("/") && self.read(1)?.is("/");
            if slashes {
                self.emit_text("//");
                self.head += 2;
            }
            if !is_scheme(&scheme, slashes) {
                return self.fail_route();
            }
        }
        Ok(())
    }

    fn parse_free_uri_scheme(&mut self) -> R<()> {
        let mut scheme: Vec<char> = Vec::new();
        'outer: for chunk in self
            .stacks
            .last()
            .expect("token stack")
            .textbuffer
            .iter()
            .rev()
        {
            for c in chunk.chars().rev() {
                // Stop at the first non-word character.
                if !(c.is_alphanumeric() || c == '_') {
                    break 'outer;
                }
                if !URI_SCHEME_CHARS.contains(c) {
                    return Err(Fail::BadRoute(0));
                }
                scheme.push(c);
            }
        }
        let scheme: String = scheme.into_iter().rev().collect();
        let slashes = self.read(0)?.is("/") && self.read(1)?.is("/");
        if !is_scheme(&scheme, slashes) {
            return Err(Fail::BadRoute(0));
        }
        let c = self.context() | EXT_LINK_URI;
        self.push(c)?;
        self.emit_text(&scheme);
        self.emit_text(":");
        if slashes {
            self.emit_text("//");
            self.head += 2;
        }
        Ok(())
    }

    /// `_handle_free_link_text`: text of a free link, holding back trailing
    /// punctuation in `tail`.
    fn handle_free_link_text(&mut self, punct: &mut String, tail: &mut String, this: &str) {
        if this.contains('(') && punct.contains(')') {
            punct.pop(); // ')' is no longer valid punctuation
        }
        let chars: Vec<char> = this.chars().collect();
        let mut this = this.to_string();
        if chars.last().is_some_and(|c| punct.contains(*c)) {
            let mut i = 0;
            let mut j = chars.len() - 1;
            while j > 0 {
                if !punct.contains(chars[j - 1]) {
                    i = j;
                    break;
                }
                j -= 1;
            }
            let stripped: String = chars[..i].iter().collect();
            if !stripped.is_empty() && !tail.is_empty() {
                let t = std::mem::take(tail);
                self.emit_text(&t);
            }
            tail.extend(&chars[i..]);
            this = stripped;
        } else if !tail.is_empty() {
            let t = std::mem::take(tail);
            self.emit_text(&t);
        }
        self.emit_text(&this);
    }

    fn is_uri_end(&mut self, this: Seg, nxt: Seg) -> R<bool> {
        let after = self.read(2)?;
        let ctx = self.context();
        Ok(matches!(this, Seg::End)
            || ["\n", "[", "]", "<", ">", "\""].iter().any(|s| this.is(s))
            || this.contains_space()
            || (this.is("'") && nxt.is("'"))
            || (this.is("|") && ctx & TEMPLATE != 0)
            || (this.is("=") && ctx & (TEMPLATE_PARAM_KEY | HEADING) != 0)
            || (this.is("}") && nxt.is("}") && ctx & TEMPLATE != 0)
            || (this.is("}") && nxt.is("}") && after.is("}") && ctx & ARGUMENT != 0))
    }

    fn really_parse_external_link(&mut self, brackets: bool) -> R<(Vec<Tok>, Option<String>)> {
        let invalid: &[&str];
        let mut punct = String::new();
        if brackets {
            if self.closers.bracket < self.head as isize {
                return Err(Fail::BadRoute(0));
            }
            self.parse_bracketed_uri_scheme()?;
            invalid = &["\n", " ", "]"];
        } else {
            self.parse_free_uri_scheme()?;
            invalid = &["\n", " ", "[", "]"];
            punct = ",;\\.:!?)".to_string();
        }
        match self.read(0)? {
            Seg::S(s) if !invalid.iter().any(|i| s.starts_with(i)) => {}
            _ => return self.fail_route(),
        }
        let mut tail = String::new();
        loop {
            let this = self.read(0)?;
            let nxt = self.read(1)?;
            if this.is("&") {
                if !tail.is_empty() {
                    let t = std::mem::take(&mut tail);
                    self.emit_text(&t);
                }
                self.parse_entity()?;
            } else if this.is("<") && nxt.is("!") && self.read(2)?.is("-") && self.read(3)?.is("-")
            {
                if !tail.is_empty() {
                    let t = std::mem::take(&mut tail);
                    self.emit_text(&t);
                }
                self.parse_comment()?;
            } else if this.is("{") && nxt.is("{") && self.can_recurse() {
                if !tail.is_empty() {
                    let t = std::mem::take(&mut tail);
                    self.emit_text(&t);
                }
                self.parse_template_or_argument()?;
            } else if brackets {
                if matches!(this, Seg::End) || this.is("\n") {
                    return self.fail_route();
                }
                if this.is("]") {
                    return Ok((self.pop(), None));
                }
                if self.is_uri_end(this, nxt)? {
                    if this.contains_space() {
                        let (before, after) = this.str().split_once(' ').expect("space");
                        self.emit_text(before);
                        self.emit(Tok::ExternalLinkSeparator);
                        if !after.is_empty() {
                            self.emit_text(after);
                        }
                        self.head += 1;
                    } else {
                        self.emit(Tok::ExternalLinkSeparator);
                    }
                    let c = (self.context() ^ EXT_LINK_URI) | EXT_LINK_TITLE;
                    self.set_context(c);
                    return Ok((self.parse(0, false)?.toks, None));
                }
                self.emit_text(this.str());
            } else {
                if self.is_uri_end(this, nxt)? {
                    if !matches!(this, Seg::End) && this.contains_space() {
                        let (before, after) = this.str().split_once(' ').expect("space");
                        self.handle_free_link_text(&mut punct, &mut tail, before);
                        tail.push(' ');
                        tail.push_str(after);
                    } else {
                        self.head -= 1;
                    }
                    return Ok((self.pop(), Some(tail)));
                }
                self.handle_free_link_text(&mut punct, &mut tail, this.str());
            }
            self.head += 1;
        }
    }

    fn remove_uri_scheme_from_textbuffer(&mut self, scheme: &str) {
        let mut length = scheme.chars().count();
        let buf = &mut self.frame().textbuffer;
        while length > 0 {
            let Some(last) = buf.last_mut() else { break };
            let n = last.chars().count();
            if length < n {
                let keep: String = last.chars().take(n - length).collect();
                *last = keep;
                break;
            }
            length -= n;
            buf.pop();
        }
    }

    fn parse_external_link(&mut self, brackets: bool) -> R<()> {
        if self.context() & NO_EXT_LINKS != 0 || !self.can_recurse() {
            if !brackets && self.context() & DL_TERM != 0 {
                self.handle_dl_term()?;
            } else {
                let s = self.read(0)?.str();
                self.emit_text(s);
            }
            return Ok(());
        }
        let reset = self.head;
        self.head += 1;
        match self.really_parse_external_link(brackets) {
            Ok((link, extra)) => {
                if !brackets {
                    if let Some(Tok::Text(t)) = link.first() {
                        let scheme = t.split(':').next().unwrap_or("").to_string();
                        self.remove_uri_scheme_from_textbuffer(&scheme);
                    }
                }
                self.emit(Tok::ExternalLinkOpen);
                self.emit_all(link);
                self.emit(Tok::ExternalLinkClose);
                if let Some(extra) = extra.filter(|e| !e.is_empty()) {
                    self.emit_text(&extra);
                }
                Ok(())
            }
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                if !brackets && self.context() & DL_TERM != 0 {
                    self.handle_dl_term()?;
                } else {
                    let s = self.read(0)?.str();
                    self.emit_text(s);
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    // ---- headings, entities, comments ---------------------------------

    fn parse_heading(&mut self) -> R<()> {
        self.global |= GL_HEADING;
        let reset = self.head;
        self.head += 1;
        let mut best = 1;
        let result = (|| {
            while self.read(0)?.is("=") {
                best += 1;
                self.head += 1;
            }
            let context = HEADING_LEVEL_1 << (best - 1).min(5);
            match self.parse(context, true) {
                Ok(p) => {
                    self.emit(Tok::HeadingStart(p.level));
                    if p.level < best {
                        let t = "=".repeat(best - p.level);
                        self.emit_text(&t);
                    }
                    self.emit_all(p.toks);
                    self.emit(Tok::HeadingEnd);
                    Ok(())
                }
                Err(Fail::BadRoute(_)) => {
                    self.head = reset + best - 1;
                    let t = "=".repeat(best);
                    self.emit_text(&t);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        })();
        self.global ^= GL_HEADING;
        result
    }

    fn handle_heading_end(&mut self) -> R<Parsed> {
        let reset = self.head;
        self.head += 1;
        let mut best = 1;
        while self.read(0)?.is("=") {
            best += 1;
            self.head += 1;
        }
        let current = ((self.context() / HEADING_LEVEL_1) as f64).log2() as usize + 1;
        let level = current.min(best.min(6));
        let ctx = self.context();
        match self.parse(ctx, true) {
            Ok(after) => {
                let t = "=".repeat(best);
                self.emit_text(&t);
                self.emit_all(after.toks);
                Ok(Parsed {
                    toks: self.pop(),
                    level: after.level,
                })
            }
            Err(Fail::BadRoute(_)) => {
                if level < best {
                    let t = "=".repeat(best - level);
                    self.emit_text(&t);
                }
                self.head = reset + best - 1;
                Ok(Parsed {
                    toks: self.pop(),
                    level,
                })
            }
            Err(e) => Err(e),
        }
    }

    fn parse_entity(&mut self) -> R<()> {
        let numeric = self.read(1)?.is("#");
        let end: isize = if numeric { 3 } else { 2 };
        let body = self.read(end - 1)?;
        if let Seg::S(body) = body {
            if self.read(end)?.is(";") {
                if let Some(entity) = parse_entity(body, numeric) {
                    self.emit_all(entity);
                    self.head += end as usize;
                    return Ok(());
                }
            }
        }
        self.emit_text("&");
        Ok(())
    }

    fn parse_comment(&mut self) -> R<()> {
        self.head += 4;
        let reset = self.head - 1;
        if self.closers.comment < self.head as isize {
            self.head = reset;
            self.emit_text("<!--");
            return Ok(());
        }
        self.push(0)?;
        loop {
            let this = self.read(0)?;
            if matches!(this, Seg::End) {
                self.pop();
                self.head = reset;
                self.emit_text("<!--");
                return Ok(());
            }
            if this.is("-") && self.read(1)?.is("-") && self.read(2)?.is(">") {
                self.emit_first(Tok::CommentStart);
                self.emit(Tok::CommentEnd);
                let stack = self.pop();
                self.emit_all(stack);
                self.head += 2;
                if self.context() & FAIL_NEXT != 0 {
                    // `_verify_safe` set this while parsing a template or
                    // link on what might have been a comment: it was one.
                    let c = self.context() ^ FAIL_NEXT;
                    self.set_context(c);
                }
                return Ok(());
            }
            self.emit_text(this.str());
            self.head += 1;
        }
    }

    // ---- HTML tags --------------------------------------------------------

    fn push_tag_buffer(&mut self, data: &mut TagData) {
        if data.context & CX_QUOTED != 0 {
            self.emit_first(Tok::TagAttrQuote);
            let stack = self.pop();
            self.emit_all(stack);
        }
        self.emit_first(Tok::TagAttrStart);
        let stack = self.pop();
        self.emit_all(stack);
        data.padding_first.clear();
    }

    fn handle_tag_space(&mut self, data: &mut TagData, text: &str) {
        let ctx = data.context;
        let end_of_value = ctx & CX_ATTR_VALUE != 0 && ctx & (CX_QUOTED | CX_NOTE_QUOTE) == 0;
        if end_of_value || (ctx & CX_QUOTED != 0 && ctx & CX_NOTE_SPACE != 0) {
            self.push_tag_buffer(data);
            data.context = CX_ATTR_READY;
        } else if ctx & CX_NOTE_SPACE != 0 {
            data.context = CX_ATTR_READY;
        } else if ctx & CX_ATTR_NAME != 0 {
            data.context |= CX_NOTE_EQUALS;
        }
        if ctx & CX_QUOTED != 0 && ctx & CX_NOTE_SPACE == 0 {
            self.emit_text(text);
        } else if data.context & CX_ATTR_READY != 0 {
            data.padding_first.push_str(text);
        }
    }

    fn handle_tag_text(&mut self, text: &str) -> R<()> {
        let nxt = self.read(1)?;
        let seg = Seg::S(text);
        if !self.can_recurse() || !seg.is_marker() {
            self.emit_text(text);
        } else if text == "{" && nxt.is("{") {
            self.parse_template_or_argument()?;
        } else if text == "[" && nxt.is("[") {
            self.parse_wikilink()?;
        } else if text == "<" {
            self.parse_tag()?;
        } else {
            self.emit_text(text);
        }
        Ok(())
    }

    /// `_handle_tag_data`. `Ok(true)` = "break early" (the quoted value was
    /// re-routed and the head moved back).
    fn handle_tag_data(&mut self, data: &mut TagData, text: &str) -> R<()> {
        for chunk in tag_split(text) {
            let is_space = chunk.chars().all(char::is_whitespace);
            if data.context & CX_NAME != 0 {
                if Seg::S(chunk).is_marker() || is_space {
                    return self.fail_route(); // Tags must start with text.
                }
                data.context = CX_NOTE_SPACE;
            } else if is_space {
                self.handle_tag_space(data, chunk);
                continue;
            } else if data.context & CX_NOTE_SPACE != 0 {
                if data.context & CX_QUOTED != 0 {
                    data.context = CX_ATTR_VALUE;
                    self.memoize_bad_route();
                    self.pop();
                    self.head = data.reset - 1; // Will be auto-incremented.
                    return Ok(());
                }
                return self.fail_route();
            } else if data.context & CX_ATTR_READY != 0 {
                data.context = CX_ATTR_NAME;
                self.push(TAG_ATTR)?;
            } else if data.context & CX_ATTR_NAME != 0 {
                if chunk == "=" {
                    data.context = CX_ATTR_VALUE | CX_NOTE_QUOTE;
                    self.emit(Tok::TagAttrEquals);
                    continue;
                }
                if data.context & CX_NOTE_EQUALS != 0 {
                    self.push_tag_buffer(data);
                    data.context = CX_ATTR_NAME;
                    self.push(TAG_ATTR)?;
                }
            } else {
                // CX_ATTR_VALUE
                let escaped = self.read(-1)?.is("\\") && !self.read(-2)?.is("\\");
                if data.context & CX_NOTE_QUOTE != 0 {
                    data.context ^= CX_NOTE_QUOTE;
                    if (chunk == "'" || chunk == "\"") && !escaped {
                        data.context |= CX_QUOTED;
                        data.quoter = chunk.to_string();
                        data.reset = self.head;
                        let ctx = self.context();
                        match self.push(ctx) {
                            Ok(()) => {}
                            Err(Fail::BadRoute(_)) => {
                                // Already failed to parse this as a quoted string.
                                data.context = CX_ATTR_VALUE;
                                self.head -= 1;
                                return Ok(());
                            }
                            Err(e) => return Err(e),
                        }
                        continue;
                    }
                } else if data.context & CX_QUOTED != 0 && chunk == data.quoter && !escaped {
                    data.context |= CX_NOTE_SPACE;
                    continue;
                }
            }
            self.handle_tag_text(chunk)?;
        }
        Ok(())
    }

    fn handle_tag_close_open(&mut self, data: &mut TagData, selfclose: bool) {
        if data.context & (CX_ATTR_NAME | CX_ATTR_VALUE) != 0 {
            self.push_tag_buffer(data);
        }
        self.emit(if selfclose {
            Tok::TagCloseSelfclose
        } else {
            Tok::TagCloseOpen
        });
        self.head += 1;
    }

    fn handle_tag_open_close(&mut self) -> R<()> {
        self.emit(Tok::TagOpenClose);
        self.push(TAG_CLOSE)?;
        self.head += 1;
        Ok(())
    }

    fn handle_tag_close_close(&mut self) -> R<Parsed> {
        let closing = self.pop();
        let name = self.stack_tag_name();
        let ok = matches!(closing.as_slice(), [Tok::Text(t)] if normalize_tag_name(t) == normalize_tag_name(&name));
        if !ok {
            return self.fail_route();
        }
        self.emit_all(closing);
        self.emit(Tok::TagCloseClose);
        Ok(Parsed::toks(self.pop()))
    }

    fn handle_blacklisted_tag(&mut self) -> R<Parsed> {
        loop {
            let this = self.read(0)?;
            let nxt = self.read(1)?;
            if matches!(this, Seg::End) {
                return self.fail_route();
            } else if this.is("<") && nxt.is("/") {
                self.head += 3;
                let close = self.read(0)?;
                let name_seg = self.read(-1)?;
                if !close.is(">")
                    || normalize_tag_name(name_seg.str())
                        != normalize_tag_name(&self.stack_tag_name())
                {
                    self.head -= 1;
                    self.emit_text("</");
                    continue;
                }
                self.emit(Tok::TagOpenClose);
                self.emit_text(name_seg.str());
                self.emit(Tok::TagCloseClose);
                return Ok(Parsed::toks(self.pop()));
            } else if this.is("&") {
                self.parse_entity()?;
            } else {
                self.emit_text(this.str());
            }
            self.head += 1;
        }
    }

    fn handle_single_only_tag_end(&mut self) -> R<Parsed> {
        self.push_textbuffer();
        self.frame().stack.pop();
        self.emit(Tok::TagCloseSelfclose);
        self.head -= 1; // Offset the displacement of `handle_tag_close_open`.
        Ok(Parsed::toks(self.pop()))
    }

    fn handle_single_tag_end(&mut self) -> R<Parsed> {
        self.push_textbuffer();
        let stack = &mut self.frame().stack;
        let mut depth = 1i32;
        let mut found = None;
        for (index, tok) in stack.iter().enumerate().skip(2) {
            match tok {
                Tok::TagOpenOpen(_) => depth += 1,
                Tok::TagCloseOpen => {
                    depth -= 1;
                    if depth == 0 {
                        found = Some(index);
                        break;
                    }
                }
                Tok::TagCloseSelfclose => {
                    depth -= 1;
                    if depth == 0 {
                        return Err(Fail::Parser("unexpected TagCloseSelfclose"));
                    }
                }
                _ => {}
            }
        }
        let Some(index) = found else {
            return Err(Fail::Parser("missed a TagCloseOpen"));
        };
        stack[index] = Tok::TagCloseSelfclose;
        Ok(Parsed::toks(self.pop()))
    }

    fn really_parse_tag(&mut self) -> R<Vec<Tok>> {
        if self.head as isize > self.closers.tag_end {
            return Err(Fail::BadRoute(0));
        }
        let mut data = TagData::new();
        self.push(TAG_OPEN)?;
        self.emit(Tok::TagOpenOpen(None));
        loop {
            let this = self.read(0)?;
            let nxt = self.read(1)?;
            let can_exit =
                data.context & (CX_QUOTED | CX_NAME) == 0 || data.context & CX_NOTE_SPACE != 0;
            if matches!(this, Seg::End) {
                if self.context() & TAG_ATTR != 0 {
                    if data.context & CX_QUOTED != 0 {
                        // Unclosed attribute quote: reset, don't die.
                        data.context = CX_ATTR_VALUE;
                        self.memoize_bad_route();
                        self.pop();
                        self.head = data.reset;
                        continue;
                    }
                    self.pop();
                }
                return self.fail_route();
            } else if this.is(">") && can_exit {
                self.handle_tag_close_open(&mut data, false);
                self.set_context(TAG_BODY);
                let name = self.stack_tag_name();
                if is_single_only(&name) {
                    return Ok(self.handle_single_only_tag_end()?.toks);
                }
                // A differently named closer cannot end this tag's body.
                let last_close = self
                    .closers
                    .tags
                    .get(&normalize_tag_name(&name))
                    .copied()
                    .unwrap_or(-1);
                if !is_single(&name) && last_close < self.head as isize {
                    return self.fail_route();
                }
                if is_parsable(&name) {
                    return Ok(self.parse(0, false)?.toks);
                }
                return Ok(self.handle_blacklisted_tag()?.toks);
            } else if this.is("/") && nxt.is(">") && can_exit {
                self.handle_tag_close_open(&mut data, true);
                return Ok(self.pop());
            } else {
                self.handle_tag_data(&mut data, this.str())?;
            }
            self.head += 1;
        }
    }

    fn handle_invalid_tag_start(&mut self) -> R<()> {
        let reset = self.head + 1;
        self.head += 2;
        let attempt = (|| {
            let this = self.read(0)?;
            let first = tag_split(this.str()).first().copied().unwrap_or("");
            if matches!(this, Seg::End) || !is_single_only(first) {
                return Err(Fail::BadRoute(0));
            }
            self.really_parse_tag()
        })();
        match attempt {
            Ok(tag) => {
                // The `invalid` flag upstream sets on the TagOpenOpen is not read.
                self.emit_all(tag);
                Ok(())
            }
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                self.emit_text("</");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn parse_tag(&mut self) -> R<()> {
        let reset = self.head;
        self.head += 1;
        match self.really_parse_tag() {
            Ok(tag) => {
                self.emit_all(tag);
                Ok(())
            }
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                self.emit_text("<");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    // ---- bold and italics ---------------------------------------------

    fn emit_style_tag(&mut self, tag: &str, markup: &str, body: Vec<Tok>) {
        self.emit(Tok::TagOpenOpen(Some(markup.to_string())));
        self.emit_text(tag);
        self.emit(Tok::TagCloseOpen);
        self.emit_all(body);
        self.emit(Tok::TagOpenClose);
        self.emit_text(tag);
        self.emit(Tok::TagCloseClose);
    }

    fn parse_italics(&mut self) -> R<()> {
        let reset = self.head;
        let stack = match self.parse(STYLE_ITALICS, true) {
            Ok(p) => p.toks,
            Err(Fail::BadRoute(route)) => {
                self.head = reset;
                if route & STYLE_PASS_AGAIN != 0 {
                    match self.parse(STYLE_ITALICS | STYLE_SECOND_PASS, true) {
                        Ok(p) => p.toks,
                        Err(Fail::BadRoute(_)) => {
                            self.head = reset;
                            self.emit_text("''");
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    self.emit_text("''");
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        };
        self.emit_style_tag("i", "''", stack);
        Ok(())
    }

    fn parse_bold(&mut self) -> R<bool> {
        let reset = self.head;
        match self.parse(STYLE_BOLD, true) {
            Ok(p) => {
                self.emit_style_tag("b", "'''", p.toks);
                Ok(false)
            }
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                if self.context() & STYLE_SECOND_PASS != 0 {
                    self.emit_text("'");
                    return Ok(true);
                }
                if self.context() & STYLE_ITALICS != 0 {
                    let c = self.context() | STYLE_PASS_AGAIN;
                    self.set_context(c);
                    self.emit_text("'''");
                } else {
                    self.emit_text("'");
                    self.parse_italics()?;
                }
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn parse_italics_and_bold(&mut self) -> R<()> {
        let reset = self.head;
        match self.parse(STYLE_BOLD, true) {
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                match self.parse(STYLE_ITALICS, true) {
                    Err(Fail::BadRoute(_)) => {
                        self.head = reset;
                        self.emit_text("'''''");
                    }
                    Err(e) => return Err(e),
                    Ok(stack) => {
                        let reset = self.head;
                        match self.parse(STYLE_BOLD, true) {
                            Err(Fail::BadRoute(_)) => {
                                self.head = reset;
                                self.emit_text("'''");
                                self.emit_style_tag("i", "''", stack.toks);
                            }
                            Err(e) => return Err(e),
                            Ok(stack2) => {
                                self.push(0)?;
                                self.emit_style_tag("i", "''", stack.toks);
                                self.emit_all(stack2.toks);
                                let inner = self.pop();
                                self.emit_style_tag("b", "'''", inner);
                            }
                        }
                    }
                }
            }
            Err(e) => return Err(e),
            Ok(stack) => {
                let reset = self.head;
                match self.parse(STYLE_ITALICS, true) {
                    Err(Fail::BadRoute(_)) => {
                        self.head = reset;
                        self.emit_text("''");
                        self.emit_style_tag("b", "'''", stack.toks);
                    }
                    Err(e) => return Err(e),
                    Ok(stack2) => {
                        self.push(0)?;
                        self.emit_style_tag("b", "'''", stack.toks);
                        self.emit_all(stack2.toks);
                        let inner = self.pop();
                        self.emit_style_tag("i", "''", inner);
                    }
                }
            }
        }
        Ok(())
    }

    /// `_parse_style`: `Some` = return this stack from `_parse`.
    fn parse_style(&mut self) -> R<Option<Parsed>> {
        self.head += 2;
        let mut ticks = 2;
        while self.read(0)?.is("'") {
            self.head += 1;
            ticks += 1;
        }
        let ctx = self.context();
        let italics = ctx & STYLE_ITALICS != 0;
        let bold = ctx & STYLE_BOLD != 0;
        if ticks > 5 {
            let t = "'".repeat(ticks - 5);
            self.emit_text(&t);
            ticks = 5;
        } else if ticks == 4 {
            self.emit_text("'");
            ticks = 3;
        }
        // A failed bold parse inside italics leaves three apostrophes: two
        // close the italics, the last is literal text after them.
        if italics && ticks == 3 && ctx & STYLE_SECOND_PASS != 0 {
            self.head -= 1;
            return Ok(Some(Parsed::toks(self.pop())));
        }
        if (italics && (ticks == 2 || ticks == 5)) || (bold && (ticks == 3 || ticks == 5)) {
            if ticks == 5 {
                self.head -= if italics { 3 } else { 2 };
            }
            return Ok(Some(Parsed::toks(self.pop())));
        }
        if !self.can_recurse() {
            if ticks == 3 {
                if ctx & STYLE_SECOND_PASS != 0 {
                    self.emit_text("'");
                    return Ok(Some(Parsed::toks(self.pop())));
                }
                if ctx & STYLE_ITALICS != 0 {
                    self.set_context(ctx | STYLE_PASS_AGAIN);
                }
            }
            let t = "'".repeat(ticks);
            self.emit_text(&t);
        } else if ticks == 2 {
            self.parse_italics()?;
        } else if ticks == 3 {
            if self.parse_bold()? {
                return Ok(Some(Parsed::toks(self.pop())));
            }
        } else {
            self.parse_italics_and_bold()?;
        }
        self.head -= 1;
        Ok(None)
    }

    // ---- lists, rules, definition terms -------------------------------

    fn handle_list_marker(&mut self) -> R<()> {
        let markup = self.read(0)?.str().to_string();
        if markup == ";" {
            let c = self.context() | DL_TERM;
            self.set_context(c);
        }
        let tag = markup_tag(&markup);
        self.emit(Tok::TagOpenOpen(Some(markup)));
        self.emit_text(tag);
        self.emit(Tok::TagCloseSelfclose);
        Ok(())
    }

    fn handle_list(&mut self) -> R<()> {
        let markers = ["#", "*", ";", ":"];
        for _ in 0..MAX_LIST_DEPTH {
            self.handle_list_marker()?;
            let next = self.read(1)?;
            if !markers.iter().any(|m| next.is(m)) {
                return Ok(());
            }
            self.head += 1;
        }
        loop {
            let marker = self.read(0)?;
            if !markers.iter().any(|m| marker.is(m)) {
                break;
            }
            self.emit_text(marker.str());
            self.head += 1;
        }
        self.head -= 1;
        Ok(())
    }

    fn handle_hr(&mut self) -> R<()> {
        let mut length = 4;
        self.head += 3;
        while self.read(1)?.is("-") {
            length += 1;
            self.head += 1;
        }
        self.emit(Tok::TagOpenOpen(Some("-".repeat(length))));
        self.emit_text("hr");
        self.emit(Tok::TagCloseSelfclose);
        Ok(())
    }

    fn handle_dl_term(&mut self) -> R<()> {
        let c = self.context() ^ DL_TERM;
        self.set_context(c);
        if self.read(0)?.is(":") {
            self.handle_list_marker()?;
        } else {
            self.emit_text("\n");
        }
        Ok(())
    }

    // ---- tables -----------------------------------------------------------

    fn emit_table_tag(
        &mut self,
        open_open_markup: &str,
        tag: &str,
        style: Option<Vec<Tok>>,
        contents: Vec<Tok>,
    ) {
        self.emit(Tok::TagOpenOpen(Some(open_open_markup.to_string())));
        self.emit_text(tag);
        if let Some(style) = style.filter(|s| !s.is_empty()) {
            self.emit_all(style);
        }
        self.emit(Tok::TagCloseOpen);
        if !contents.is_empty() {
            self.emit_all(contents);
        }
        self.emit(Tok::TagOpenClose);
        self.emit_text(tag);
        self.emit(Tok::TagCloseClose);
    }

    fn handle_table_style(&mut self, end_token: &str) -> R<()> {
        let mut data = TagData::new();
        data.context = CX_ATTR_READY;
        loop {
            let this = self.read(0)?;
            let can_exit = data.context & CX_QUOTED == 0 || data.context & CX_NOTE_SPACE != 0;
            if this.is(end_token) && can_exit {
                if data.context & (CX_ATTR_NAME | CX_ATTR_VALUE) != 0 {
                    self.push_tag_buffer(&mut data);
                }
                return Ok(());
            }
            if matches!(this, Seg::End) || this.is(end_token) {
                if self.context() & TAG_ATTR != 0 {
                    if data.context & CX_QUOTED != 0 {
                        // Unclosed attribute quote: reset, don't die.
                        data.context = CX_ATTR_VALUE;
                        self.memoize_bad_route();
                        self.pop();
                        self.head = data.reset;
                        continue;
                    }
                    self.pop();
                }
                return self.fail_route();
            }
            self.handle_tag_data(&mut data, this.str())?;
            self.head += 1;
        }
    }

    fn parse_table(&mut self) -> R<()> {
        let reset = self.head;
        self.head += 2;
        let styled = (|| {
            self.push(TABLE_OPEN)?;
            self.handle_table_style("\n")
        })();
        match styled {
            Ok(()) => {}
            Err(Fail::BadRoute(_)) => {
                self.head = reset;
                self.emit_text("{");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        let style = self.pop();
        self.head += 1;
        let restore_point = self.stack_ident();
        let table = match self.parse(TABLE_OPEN, true) {
            Ok(p) => p.toks,
            Err(Fail::BadRoute(_)) => {
                while self.stack_ident() != restore_point {
                    self.memoize_bad_route();
                    self.pop();
                }
                self.head = reset;
                self.emit_text("{");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        self.emit_table_tag("{|", "table", Some(style), table);
        // Offset the displacement of `_parse`.
        self.head -= 1;
        Ok(())
    }

    fn handle_table_row(&mut self) -> R<()> {
        self.head += 2;
        if !self.can_recurse() {
            self.emit_text("|-");
            self.head -= 1;
            return Ok(());
        }
        self.push(TABLE_OPEN | TABLE_ROW_OPEN)?;
        self.handle_table_style("\n")?;
        let style = self.pop();
        // Don't parse the style separator.
        self.head += 1;
        let row = self.parse(TABLE_OPEN | TABLE_ROW_OPEN, true)?.toks;
        self.emit_table_tag("|-", "tr", Some(style), row);
        self.head -= 1;
        Ok(())
    }

    fn handle_table_cell(&mut self, markup: &str, tag: &str, line_context: u64) -> R<()> {
        let old_context = self.context();
        let mut style = None;
        self.head += markup.chars().count();
        let reset = self.head;
        if !self.can_recurse() {
            self.emit_text(markup);
            self.head -= 1;
            return Ok(());
        }
        let mut cell = self
            .parse(
                TABLE_OPEN | TABLE_CELL_OPEN | line_context | TABLE_CELL_STYLE,
                true,
            )?
            .toks;
        let mut cell_context = self.context();
        self.set_context(old_context);
        let reset_for_style = cell_context & TABLE_CELL_STYLE != 0;
        if reset_for_style {
            self.head = reset;
            self.push(TABLE_OPEN | TABLE_CELL_OPEN | line_context)?;
            self.handle_table_style("|")?;
            style = Some(self.pop());
            // Don't parse the style separator.
            self.head += 1;
            cell = self
                .parse(TABLE_OPEN | TABLE_CELL_OPEN | line_context, true)?
                .toks;
            cell_context = self.context();
            self.set_context(old_context);
        }
        // The `|` between a cell's style and content is the TagCloseOpen's
        // markup upstream — the renderer reads the TagOpenOpen's only.
        self.emit_table_tag(markup, tag, style, cell);
        // Keep header/cell line contexts.
        let c = self.context() | (cell_context & (TABLE_TH_LINE | TABLE_TD_LINE));
        self.set_context(c);
        self.head -= 1;
        Ok(())
    }

    fn handle_table_cell_end(&mut self, reset_for_style: bool) -> Parsed {
        let c = if reset_for_style {
            self.context() | TABLE_CELL_STYLE
        } else {
            self.context() & !TABLE_CELL_STYLE
        };
        self.set_context(c);
        Parsed::toks(self.pop_keep_context())
    }

    // ---- the main loop ------------------------------------------------

    fn handle_end(&mut self) -> R<Parsed> {
        let ctx = self.context();
        if ctx & FAIL != 0 {
            if ctx & TAG_BODY != 0 && is_single(&self.stack_tag_name()) {
                return self.handle_single_tag_end();
            }
            if ctx & TABLE_CELL_OPEN != 0 {
                self.pop();
            }
            if self.context() & DOUBLE != 0 {
                self.pop();
            }
            return self.fail_route();
        }
        Ok(Parsed::toks(self.pop()))
    }

    fn verify_safe(&mut self, this: Seg) -> R<bool> {
        let context = self.context();
        if context & FAIL_NEXT != 0 {
            return Ok(false);
        }
        if context & WIKILINK_TITLE != 0 {
            if this.is("]") || this.is("{") {
                self.set_context(context | FAIL_NEXT);
            } else if this.is("\n") || this.is("[") || this.is("}") || this.is(">") {
                return Ok(false);
            } else if this.is("<") {
                if self.read(1)?.is("!") {
                    self.set_context(context | FAIL_NEXT);
                } else {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if context & EXT_LINK_TITLE != 0 {
            return Ok(!this.is("\n"));
        }
        if context & TEMPLATE_NAME != 0 {
            if this.is("{") {
                self.set_context(context | HAS_TEMPLATE | FAIL_NEXT);
                return Ok(true);
            }
            if this.is("}") || (this.is("<") && self.read(1)?.is("!")) {
                self.set_context(context | FAIL_NEXT);
                return Ok(true);
            }
            if this.is("[") || this.is("]") || this.is("<") || this.is(">") {
                return Ok(false);
            }
            if this.is("|") {
                return Ok(true);
            }
            if context & HAS_TEXT != 0 {
                if context & FAIL_ON_TEXT != 0 {
                    if matches!(this, Seg::End) || !this.is_space() {
                        return Ok(false);
                    }
                } else if this.is("\n") {
                    self.set_context(context | FAIL_ON_TEXT);
                }
            } else if matches!(this, Seg::End) || !this.is_space() {
                self.set_context(context | HAS_TEXT);
            }
            return Ok(true);
        }
        if context & TAG_CLOSE != 0 {
            return Ok(!this.is("<"));
        }
        if context & FAIL_ON_EQUALS != 0 {
            if this.is("=") {
                return Ok(false);
            }
        } else if context & FAIL_ON_LBRACE != 0 {
            if this.is("{") || (self.read(-1)?.is("{") && self.read(-2)?.is("{")) {
                if context & TEMPLATE != 0 {
                    self.set_context(context | FAIL_ON_EQUALS);
                } else {
                    self.set_context(context | FAIL_NEXT);
                }
                return Ok(true);
            }
            self.set_context(context ^ FAIL_ON_LBRACE);
        } else if context & FAIL_ON_RBRACE != 0 {
            if this.is("}") {
                self.set_context(context | FAIL_NEXT);
                return Ok(true);
            }
            self.set_context(context ^ FAIL_ON_RBRACE);
        } else if this.is("{") {
            self.set_context(context | FAIL_ON_LBRACE);
        } else if this.is("}") {
            self.set_context(context | FAIL_ON_RBRACE);
        }
        Ok(true)
    }

    fn after_line_start(&mut self) -> R<bool> {
        Ok(self.read(-1)?.is_line_start()
            || (self.read(-2)?.is_line_start() && self.read(-1)?.is_space()))
    }

    fn parse(&mut self, context: u64, push: bool) -> R<Parsed> {
        if push {
            self.push(context)?;
        }
        loop {
            let this = self.read(0)?;
            if self.context() & UNSAFE != 0 && !self.verify_safe(this)? {
                if self.context() & DOUBLE != 0 {
                    self.pop();
                }
                return self.fail_route();
            }
            if !this.is_marker() {
                self.emit_text(this.str());
                self.head += 1;
                continue;
            }
            if matches!(this, Seg::End) {
                return self.handle_end();
            }
            let nxt = self.read(1)?;
            let ctx = self.context();
            if this.is("{") && nxt.is("{") {
                if self.can_recurse() {
                    self.parse_template_or_argument()?;
                } else {
                    self.emit_text("{");
                }
            } else if this.is("|") && ctx & TEMPLATE != 0 {
                self.handle_template_param()?;
            } else if this.is("=") && ctx & TEMPLATE_PARAM_KEY != 0 {
                if self.global & GL_HEADING == 0 && self.read(-1)?.is_line_start() && nxt.is("=") {
                    self.parse_heading()?;
                } else {
                    self.handle_template_param_value();
                }
            } else if this.is("}") && nxt.is("}") && ctx & TEMPLATE != 0 {
                return self.handle_template_end();
            } else if this.is("|") && ctx & ARGUMENT_NAME != 0 {
                self.handle_argument_separator();
            } else if this.is("}") && nxt.is("}") && ctx & ARGUMENT != 0 {
                if self.read(2)?.is("}") {
                    self.head += 2;
                    return Ok(Parsed::toks(self.pop()));
                }
                self.emit_text("}");
            } else if this.is("[") && nxt.is("[") && self.can_recurse() {
                if ctx & NO_WIKILINKS == 0 {
                    self.parse_wikilink()?;
                } else {
                    self.emit_text("[");
                }
            } else if this.is("|") && ctx & WIKILINK_TITLE != 0 {
                self.handle_wikilink_separator();
            } else if this.is("]") && nxt.is("]") && ctx & WIKILINK != 0 {
                self.head += 1;
                return Ok(Parsed::toks(self.pop()));
            } else if this.is("[") {
                self.parse_external_link(true)?;
            } else if this.is(":") && !self.read(-1)?.is_marker() {
                self.parse_external_link(false)?;
            } else if this.is("]") && ctx & EXT_LINK_TITLE != 0 {
                return Ok(Parsed::toks(self.pop()));
            } else if this.is("=") && self.global & GL_HEADING == 0 && ctx & TEMPLATE == 0 {
                if self.read(-1)?.is_line_start() {
                    self.parse_heading()?;
                } else {
                    self.emit_text("=");
                }
            } else if this.is("=") && ctx & HEADING != 0 {
                return self.handle_heading_end();
            } else if this.is("\n") && ctx & (HEADING | STYLE) != 0 {
                // Wiki quote formatting is line-scoped: an unmatched opener
                // must not consume the headings and paragraphs after it.
                return self.fail_route();
            } else if this.is("&") {
                self.parse_entity()?;
            } else if this.is("<") && nxt.is("!") {
                if self.read(2)?.is("-") && self.read(3)?.is("-") {
                    self.parse_comment()?;
                } else {
                    self.emit_text("<");
                }
            } else if this.is("<") && nxt.is("/") && !matches!(self.read(2)?, Seg::End) {
                if ctx & TAG_BODY != 0 {
                    self.handle_tag_open_close()?;
                } else {
                    self.handle_invalid_tag_start()?;
                }
            } else if this.is("<") && ctx & TAG_CLOSE == 0 {
                if self.can_recurse() {
                    self.parse_tag()?;
                } else {
                    self.emit_text("<");
                }
            } else if this.is(">") && ctx & TAG_CLOSE != 0 {
                return self.handle_tag_close_close();
            } else if this.is("'") && nxt.is("'") {
                if let Some(result) = self.parse_style()? {
                    return Ok(result);
                }
            } else if self.read(-1)?.is_line_start()
                && ["#", "*", ";", ":"].iter().any(|m| this.is(m))
            {
                self.handle_list()?;
            } else if self.read(-1)?.is_line_start()
                && this.is("-")
                && nxt.is("-")
                && self.read(2)?.is("-")
                && self.read(3)?.is("-")
            {
                self.handle_hr()?;
            } else if (this.is("\n") || this.is(":")) && ctx & DL_TERM != 0 {
                self.handle_dl_term()?;
                if this.is("\n") {
                    // Kill potential table contexts.
                    let c = self.context() & !TABLE_CELL_LINE_CONTEXTS;
                    self.set_context(c);
                }
            } else if this.is("{") && nxt.is("|") && self.after_line_start()? {
                if self.can_recurse() && (self.head as isize) < self.closers.table {
                    self.parse_table()?;
                } else {
                    self.emit_text("{");
                }
            } else if ctx & TABLE_OPEN != 0 {
                if this.is("|") && nxt.is("|") && ctx & TABLE_TD_LINE != 0 {
                    if ctx & TABLE_CELL_OPEN != 0 {
                        return Ok(self.handle_table_cell_end(false));
                    }
                    self.handle_table_cell("||", "td", TABLE_TD_LINE)?;
                } else if this.is("|") && nxt.is("|") && ctx & TABLE_TH_LINE != 0 {
                    if ctx & TABLE_CELL_OPEN != 0 {
                        return Ok(self.handle_table_cell_end(false));
                    }
                    self.handle_table_cell("||", "th", TABLE_TH_LINE)?;
                } else if this.is("!") && nxt.is("!") && ctx & TABLE_TH_LINE != 0 {
                    if ctx & TABLE_CELL_OPEN != 0 {
                        return Ok(self.handle_table_cell_end(false));
                    }
                    self.handle_table_cell("!!", "th", TABLE_TH_LINE)?;
                } else if this.is("|") && ctx & TABLE_CELL_STYLE != 0 {
                    return Ok(self.handle_table_cell_end(true));
                } else if this.is("\n") && ctx & TABLE_CELL_LINE_CONTEXTS != 0 {
                    // On a newline, clear the cell line contexts.
                    self.set_context(ctx & !TABLE_CELL_LINE_CONTEXTS);
                    self.emit_text("\n");
                } else if self.after_line_start()? {
                    if this.is("|") && nxt.is("}") {
                        if ctx & TABLE_CELL_OPEN != 0 {
                            return Ok(self.handle_table_cell_end(false));
                        }
                        if ctx & TABLE_ROW_OPEN != 0 {
                            return Ok(Parsed::toks(self.pop()));
                        }
                        self.head += 2;
                        return Ok(Parsed::toks(self.pop()));
                    }
                    if this.is("|") && nxt.is("-") {
                        if ctx & TABLE_CELL_OPEN != 0 {
                            return Ok(self.handle_table_cell_end(false));
                        }
                        if ctx & TABLE_ROW_OPEN != 0 {
                            return Ok(Parsed::toks(self.pop()));
                        }
                        self.handle_table_row()?;
                    } else if this.is("|") {
                        if ctx & TABLE_CELL_OPEN != 0 {
                            return Ok(self.handle_table_cell_end(false));
                        }
                        self.handle_table_cell("|", "td", TABLE_TD_LINE)?;
                    } else if this.is("!") {
                        if ctx & TABLE_CELL_OPEN != 0 {
                            return Ok(self.handle_table_cell_end(false));
                        }
                        self.handle_table_cell("!", "th", TABLE_TH_LINE)?;
                    } else {
                        self.emit_text(this.str());
                    }
                } else {
                    self.emit_text(this.str());
                }
            } else {
                self.emit_text(this.str());
            }
            self.head += 1;
        }
    }
}

/// What tokenizing a page can end in besides a token list.
#[derive(Debug)]
pub(crate) enum TokenizeError {
    /// The page spent its own read budget: keep it as plain text.
    WorkLimit,
    /// The input's total budget (`max_total_tokenizer_work`) is spent: the
    /// whole input fails.
    Budget(String),
    Parser(&'static str),
}

impl From<super::BudgetExceeded> for TokenizeError {
    fn from(e: super::BudgetExceeded) -> Self {
        TokenizeError::Budget(e.0)
    }
}
