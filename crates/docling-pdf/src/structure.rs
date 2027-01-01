//! Document structure from the text layer alone — the rule-based stand-in
//! for the layout model behind `text_layer_only = structured`.
//!
//! The text-layer path hands assembly one `text` region per line, so a
//! heading, a list and a wrapped paragraph all come out as flat lines. What
//! tells them apart is mostly in the text layer already: the drawn font size
//! and weight, the line pitch, the left edges and the list markers. This
//! pass reads those and returns regions labelled the way the layout model
//! labels them (`section_header`, `list_item`, `text`, `table`,
//! `page_header` / `page_footer`), so everything after it — reading order,
//! list markers, table grids, hyperlinks — is the pipeline's own assembly.
//!
//! No page is rendered and no model is loaded: the cost is a few hundred
//! microseconds a page, against some 400 ms for the layout model. It is a
//! heuristic and reads less than the model does: pictures, captions,
//! footnotes, formulas and code are `text` here.

use std::collections::BTreeMap;

use crate::assemble;
use crate::layout::Region;
use crate::pdfium_backend::{PdfPage, TextCell};

/// How a text-layer cell is set, read off its glyphs
/// ([`crate::textparse::PageTextParser::set_line_styles`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineStyle {
    /// The drawn font size in points — most of the cell's glyphs', so a
    /// superscript or a larger initial does not decide it.
    pub size: f32,
    /// The share of the cell's characters set in a bold face.
    pub bold: f32,
    /// The share set in an italic one.
    pub italic: f32,
}

/// One printed line: the cells `add_orphan_regions` joins on a row.
struct Line {
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    text: String,
    chars: usize,
    size: f32,
    bold: f32,
    italic: f32,
    /// A bullet is drawn in front of it, as a shape and not as a character.
    bullet: bool,
    /// Inside a table region: no paragraph takes it.
    tabled: bool,
}

impl Line {
    fn width(&self) -> f32 {
        (self.r - self.l).max(0.1)
    }

    /// See [`list_marker`]; a drawn bullet is one.
    fn marker(&self) -> Option<bool> {
        list_marker(&self.text).or(self.bullet.then_some(true))
    }

    fn is_bold(&self) -> bool {
        self.bold > 0.9
    }

    /// The shared width with `o`, over the narrower of the two.
    fn overlap_x(&self, o: &Line) -> f32 {
        (self.r.min(o.r) - self.l.max(o.l)).max(0.0) / self.width().min(o.width())
    }

    /// On the same row as `o`: they share at least half a line of height.
    fn beside(&self, o: &Line) -> bool {
        let shared = self.b.min(o.b) - self.t.max(o.t);
        shared > 0.5 * (self.b - self.t).min(o.b - o.t)
    }
}

/// A heading's size over the body's at which it is one whatever its weight.
const HEADING_SCALE: f32 = 1.15;
/// The most a heading holds; a longer block set large or bold is prose.
const HEADING_CHARS: usize = 180;
const HEADING_LINES: usize = 3;
/// Two sizes within this of each other are one size.
const SAME_SIZE: f32 = 0.06;

/// Reads a document's pages in order, carrying what one page says about the
/// next: how large its body text is.
#[derive(Default)]
pub(crate) struct Reader {
    /// Characters seen, by font size in tenths of a point.
    sizes: BTreeMap<u32, usize>,
}

impl Reader {
    /// The regions of `page`, labelled from its text layer.
    pub(crate) fn regions(&mut self, page: &PdfPage, styles: &[LineStyle]) -> Vec<Region> {
        let lines = lines(page, styles);
        for l in &lines {
            *self
                .sizes
                .entry((l.size * 10.0).round() as u32)
                .or_default() += l.chars;
        }
        regions(lines, &self.sizes, page.height)
    }
}

fn regions(mut lines: Vec<Line>, sizes: &BTreeMap<u32, usize>, page_h: f32) -> Vec<Region> {
    if lines.is_empty() {
        return Vec::new();
    }
    let body = body_style(&lines, sizes);
    let mut out = tables(&mut lines);
    let next = successors(&lines);
    let pitch = line_pitch(&lines, &next);

    let mut has_prev = vec![false; lines.len()];
    for &n in next.iter().flatten() {
        has_prev[n] = true;
    }
    for head in (0..lines.len()).filter(|&i| !has_prev[i] && !lines[i].tabled) {
        let mut column = vec![head];
        while let Some(n) = next[column[column.len() - 1]] {
            column.push(n);
        }
        for block in blocks(&lines, &column, pitch) {
            out.push(region(
                label(&lines, &block, &body, page_h),
                block.iter().map(|&i| &lines[i]),
            ));
        }
    }
    out
}

fn region<'a>(label: &'static str, lines: impl Iterator<Item = &'a Line>) -> Region {
    let mut r = Region {
        label,
        // Above every threshold assembly compares a score with.
        score: 1.0,
        l: f32::INFINITY,
        t: f32::INFINITY,
        r: f32::NEG_INFINITY,
        b: f32::NEG_INFINITY,
    };
    for l in lines {
        r.l = r.l.min(l.l);
        r.t = r.t.min(l.t);
        r.r = r.r.max(l.r);
        r.b = r.b.max(l.b);
    }
    r
}

/// The page's printed lines, top to bottom.
fn lines(page: &PdfPage, styles: &[LineStyle]) -> Vec<Line> {
    let mut regions = Vec::new();
    assemble::add_orphan_regions(&mut regions, &page.cells);
    let owned = assemble::assign_cells(&regions, &page.cells);
    // The shapes small enough to be a bullet, by height on the page: a plot
    // has tens of thousands, so a line looks only at its own.
    let mut dots: Vec<[f32; 4]> = page
        .shapes
        .boxes
        .iter()
        .copied()
        .filter(|[l, t, r, b]| r - l < 30.0 && b - t < 30.0)
        .collect();
    dots.sort_by(|a, b| (a[1] + a[3]).total_cmp(&(b[1] + b[3])));
    let mut lines: Vec<Line> = regions
        .iter()
        .zip(owned)
        .filter_map(|(r, mut cells)| {
            cells.sort_by(|&a, &b| page.cells[a].l.total_cmp(&page.cells[b].l));
            let mut line = Line {
                l: r.l,
                t: r.t,
                r: r.r,
                b: r.b,
                text: String::new(),
                chars: 0,
                size: 0.0,
                bold: 0.0,
                italic: 0.0,
                bullet: false,
                tabled: false,
            };
            let mut widest = 0;
            for &i in &cells {
                let cell: &TextCell = &page.cells[i];
                let n = cell.text.chars().filter(|c| !c.is_whitespace()).count();
                let style = styles.get(i).copied().unwrap_or_default();
                if n > widest {
                    widest = n;
                    line.size = style.size;
                }
                line.bold += style.bold * n as f32;
                line.italic += style.italic * n as f32;
                line.chars += n;
                if !line.text.is_empty() {
                    line.text.push(' ');
                }
                line.text.push_str(cell.text.trim());
            }
            if line.chars == 0 {
                return None;
            }
            line.bold /= line.chars as f32;
            line.italic /= line.chars as f32;
            if line.size <= 0.0 {
                line.size = (line.b - line.t) * 0.8;
            }
            let from = dots.partition_point(|d| d[1] + d[3] <= 2.0 * line.t);
            line.bullet = dots[from..]
                .iter()
                .take_while(|d| d[1] + d[3] < 2.0 * line.b)
                .any(|d| is_drawn_bullet(d, &line));
            Some(line)
        })
        .collect();
    lines.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.l.total_cmp(&b.l)));
    lines
}

/// Whether the painted shape `[l, t, r, b]` is a bullet of `line`: small, as
/// tall as wide, just left of the line and within its height — how a browser
/// prints `<ul>`.
fn is_drawn_bullet(&[l, t, r, b]: &[f32; 4], line: &Line) -> bool {
    let (w, h, em) = (r - l, b - t, line.size);
    let side = 0.15 * em..0.75 * em;
    let y = (t + b) / 2.0;
    side.contains(&w)
        && side.contains(&h)
        && (w - h).abs() < 0.25 * w.max(h)
        && r <= line.l
        && line.l - r < 2.0 * em
        && line.t < y
        && y < line.b
}

/// What most of the text is set in.
struct Body {
    size: f32,
    /// Most of it is bold, so weight says nothing about a line.
    bold: bool,
}

/// The body style over `seen`, the characters read so far by size: the whole
/// document's and not this page's, or a page of references would make a
/// heading of every paragraph beside them.
fn body_style(lines: &[Line], seen: &BTreeMap<u32, usize>) -> Body {
    let sizes: Vec<(f32, usize)> = seen.iter().map(|(&s, &n)| (s as f32 / 10.0, n)).collect();
    // The densest run of near-equal sizes: half-point steps of one size
    // (a scaled page, a hinted font) count as that size.
    let mut best = (0usize, sizes[0].0);
    for (i, &(size, _)) in sizes.iter().enumerate() {
        let n: usize = sizes[i..]
            .iter()
            .take_while(|s| s.0 <= size * (1.0 + SAME_SIZE))
            .map(|s| s.1)
            .sum();
        if n > best.0 {
            best = (n, size);
        }
    }
    let chars: usize = lines.iter().map(|l| l.chars).sum();
    let bold: f32 = lines.iter().map(|l| l.bold * l.chars as f32).sum();
    Body {
        size: best.1,
        bold: bold > 0.5 * chars as f32,
    }
}

/// For each line the one it runs on into: the nearest line below that shares
/// its column, when that line has no nearer one above. A line over two
/// columns runs on into neither.
fn successors(lines: &[Line]) -> Vec<Option<usize>> {
    let below = |i: usize| -> Option<usize> {
        let a = &lines[i];
        let reach = a.b + 2.0 * (a.b - a.t);
        lines
            .iter()
            .enumerate()
            .skip(i + 1)
            .take_while(|(_, b)| b.t <= reach)
            .find(|(_, b)| !a.beside(b) && a.overlap_x(b) > 0.3)
            .map(|(j, _)| j)
    };
    let mut next: Vec<Option<usize>> = (0..lines.len())
        .map(|i| (!lines[i].tabled).then(|| below(i)).flatten())
        .collect();
    let mut above: Vec<Vec<usize>> = vec![Vec::new(); lines.len()];
    for (i, n) in next.iter().enumerate() {
        if let Some(n) = n {
            above[*n].push(i);
        }
    }
    for (n, from) in above.iter().enumerate() {
        // Two lines side by side over one: a row above a full-width line.
        if from.len() > 1 || lines[n].tabled {
            let keep = from
                .iter()
                .copied()
                .filter(|_| !lines[n].tabled)
                .max_by(|&a, &b| lines[a].b.total_cmp(&lines[b].b));
            let side_by_side = from
                .iter()
                .any(|&a| from.iter().any(|&b| a != b && lines[a].beside(&lines[b])));
            for &i in from {
                if Some(i) != keep || side_by_side {
                    next[i] = None;
                }
            }
        }
    }
    next
}

/// The page's usual line pitch in units of the font size: the median over
/// neighbouring lines of one size.
fn line_pitch(lines: &[Line], next: &[Option<usize>]) -> f32 {
    let mut steps: Vec<f32> = next
        .iter()
        .enumerate()
        .filter_map(|(i, n)| Some((&lines[i], &lines[(*n)?])))
        .filter(|(a, b)| same_size(a, b))
        .map(|(a, b)| (b.b - a.b) / a.size.max(1.0))
        .filter(|s| (0.8..2.2).contains(s))
        .collect();
    if steps.is_empty() {
        return 1.3;
    }
    steps.sort_by(f32::total_cmp);
    // Under the median: a page of short paragraphs has as many gaps as lines.
    steps[steps.len() * 2 / 5]
}

fn same_size(a: &Line, b: &Line) -> bool {
    (a.size - b.size).abs() <= SAME_SIZE * a.size.max(b.size)
}

/// The blocks a column's lines fall into: headings, list items, paragraphs.
fn blocks(lines: &[Line], column: &[usize], pitch: f32) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    for (k, &i) in column.iter().enumerate() {
        let joined = k > 0
            && out
                .last()
                .is_some_and(|block| runs_on(lines, column, k, block, pitch));
        match out.last_mut() {
            Some(block) if joined => block.push(i),
            _ => out.push(vec![i]),
        }
    }
    out
}

/// Whether line `column[k]` continues `block`, which ends at the line before.
fn runs_on(lines: &[Line], column: &[usize], k: usize, block: &[usize], pitch: f32) -> bool {
    let (a, b) = (&lines[column[k - 1]], &lines[column[k]]);
    let em = a.size.max(1.0);
    if !same_size(a, b) || a.is_bold() != b.is_bold() && (a.bold < 0.1 || b.bold < 0.1) {
        return false;
    }
    if (b.b - a.b) / em > pitch * 1.25 + 0.05 {
        return false;
    }
    if b.marker().is_some() {
        return false;
    }
    // Broken inside a word: whatever the edges say, it goes on.
    if broken_word(&a.text) && b.text.starts_with(char::is_lowercase) {
        return true;
    }
    let first = &lines[block[0]];
    if let Some(bullet) = first.marker() {
        // Back at the marker's own edge under a hanging indent: the text
        // after the list, not the item's.
        let hangs = block.len() > 1 && lines[block[1]].l > first.l + 0.5 * em;
        if hangs && b.l < first.l + 0.5 * em {
            return false;
        }
        // Left of the marker altogether.
        if bullet && b.l < first.l - 0.5 * em {
            return false;
        }
    } else if b.l > a.l + 0.8 * em && b.l < a.l + 5.0 * em && !centred(a, b) {
        // A first-line indent — unless it is the block's first line that
        // hangs out (a bibliography entry).
        if block.len() > 1 || ends_sentence(&a.text) {
            return false;
        }
    }
    // Right-to-left text starts at the edge the rule below measures.
    if a.text.chars().any(is_rtl) {
        return true;
    }
    // A line that stops short of the column although the next line's first
    // word would have fitted was ended on purpose.
    let edge = column
        .iter()
        .map(|&i| &lines[i])
        .filter(|l| same_size(l, a) && (l.l - a.l).abs() < 6.0 * em)
        .map(|l| l.r)
        .fold(a.r, f32::max);
    let word = b.text.split_whitespace().next().unwrap_or("");
    let advance = b.width() / b.text.chars().count().max(1) as f32;
    let fits = a.r + (word.chars().count() as f32 + 1.5) * advance < edge;
    // Ragged text breaks early by less than a long word; a sentence's end
    // needs only the one word, anything else a clear gap.
    let slack = edge - a.r;
    !(fits && !a.is_bold() && (ends_sentence(&a.text) || slack > 0.35 * (edge - a.l)))
}

/// Whether the line ends in a hyphen set against a letter.
fn broken_word(text: &str) -> bool {
    let mut end = text.trim_end().chars().rev();
    matches!(end.next(), Some('-' | '\u{ad}' | '\u{2010}' | '\u{2}'))
        && end.next().is_some_and(char::is_alphabetic)
}

/// Two lines set about one axis.
fn centred(a: &Line, b: &Line) -> bool {
    ((a.l + a.r) - (b.l + b.r)).abs() < 0.6 * a.size
}

/// Hebrew, Arabic and their presentation forms.
fn is_rtl(c: char) -> bool {
    matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}')
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(['"', '\'', ')', '”', '“', '’', '»'])
        .ends_with(['.', '!', '?', ':', ';', '。'])
}

/// The list marker a line opens with: `Some(true)` for a bullet glyph,
/// `Some(false)` for a number or a letter (`3.`, `(a)`, `b)`).
fn list_marker(text: &str) -> Option<bool> {
    let text = text.trim_start();
    let (marker, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let mut chars = marker.chars();
    let first = chars.next()?;
    let alone = chars.next().is_none();
    if assemble::is_bullet(first) {
        // `-` and `*` are bullets only when they stand alone.
        let glyph = !matches!(first, '-' | '*' | '+' | '·');
        return ((alone && !rest.is_empty()) || (glyph && !alone)).then_some(true);
    }
    if rest.is_empty() {
        return None;
    }
    // A symbol font's own code (`\u{f0b7}`, a Wingdings box): a bullet in all
    // but its name.
    if alone && ('\u{f000}'..='\u{f0ff}').contains(&first) {
        return Some(true);
    }
    // `[12] Author, …`: a reference list.
    if let Some(n) = marker.strip_prefix('[').and_then(|m| m.strip_suffix(']')) {
        return (n.len() <= 3 && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .then_some(false);
    }
    let inner = marker
        .strip_prefix('(')
        .and_then(|m| m.strip_suffix(')'))
        .or_else(|| marker.strip_suffix(')'))
        .or_else(|| marker.strip_suffix('.'))?;
    let number = inner.len() <= 2 && inner.bytes().all(|b| b.is_ascii_digit());
    // A letter before a full stop is an initial (`J. Smith`).
    let letter =
        inner.len() == 1 && inner.bytes().all(|b| b.is_ascii_lowercase()) && marker.ends_with(')');
    (!inner.is_empty() && (number || letter)).then_some(false)
}

fn label(lines: &[Line], block: &[usize], body: &Body, page_h: f32) -> &'static str {
    let first = &lines[block[0]];
    let text = |i: &usize| lines[*i].text.as_str();
    let chars: usize = block.iter().map(|&i| lines[i].chars).sum();
    if block.len() == 1 && is_folio(&first.text) {
        if first.b < page_h * 0.09 {
            return "page_header";
        }
        if first.t > page_h * 0.91 {
            return "page_footer";
        }
    }
    let marker = first.marker();
    let letters = block
        .iter()
        .flat_map(|i| text(i).chars())
        .filter(|c| c.is_alphabetic())
        .count();
    // CJK titles are short; a Latin one has a word.
    let word = if first.text.is_ascii() { 3 } else { 2 };
    let worded = letters >= word && letters * 2 > chars && !first.text.contains('@');
    let larger = block
        .iter()
        .all(|&i| lines[i].size >= body.size * HEADING_SCALE);
    let bold = !body.bold
        && block
            .iter()
            .all(|&i| lines[i].is_bold() && lines[i].size >= body.size * 0.95);
    // `4.1.2. Study area`, in italics: a third-level heading's usual style.
    let numbered = block.len() == 1 && first.italic > 0.9 && is_dotted_number(&first.text);
    let last = text(&block[block.len() - 1]).trim_end();
    // A bold sentence is emphasis; a heading does not end like one.
    let titled = larger || !last.ends_with(['.', ',', ';']);
    if marker != Some(true)
        && worded
        && (larger || bold || numbered)
        && !is_caption(&first.text)
        && titled
        && chars <= HEADING_CHARS
        && block.len() <= HEADING_LINES
    {
        return "section_header";
    }
    if marker.is_some() {
        "list_item"
    } else {
        "text"
    }
}

/// `2.1` and deeper in front of a title.
fn is_dotted_number(text: &str) -> bool {
    let (n, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let parts: Vec<&str> = n.trim_end_matches('.').split('.').collect();
    parts.len() > 1
        && parts
            .iter()
            .all(|p| (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        && rest.trim_start().starts_with(char::is_alphabetic)
}

/// `Table 2. …`, `Fig. 3: …`, `Abbildung 4`: bold as often as not, and not a
/// heading.
fn is_caption(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let kind = words
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_lowercase();
    matches!(
        kind.as_str(),
        "table"
            | "figure"
            | "fig"
            | "tabelle"
            | "abbildung"
            | "abb"
            | "tableau"
            | "tabla"
            | "figura"
    ) && words
        .next()
        .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit()))
}

/// A page number on its own: `7`, `- 7 -`, `7 / 12`, `Page 7 of 12`, `Seite 7`.
fn is_folio(text: &str) -> bool {
    let mut digits = false;
    let mut words = 0;
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if w.len() <= 4 && w.bytes().all(|b| b.is_ascii_digit()) {
            digits = true;
        } else {
            words += 1;
        }
    }
    digits && words <= 2 && text.chars().count() <= 20 && {
        let lower = text.trim().to_lowercase();
        words == 0 || lower.starts_with("page") || lower.starts_with("seite")
    }
}

/// Table regions: three rows and more of short entries that keep to common
/// columns. The entries are marked so that no paragraph takes them; the grid
/// itself is `assemble::reconstruct_table`'s, as without TableFormer.
fn tables(lines: &mut [Line]) -> Vec<Region> {
    // The rows of the page, each its lines left to right.
    let mut rows: Vec<Vec<usize>> = Vec::new();
    for i in 0..lines.len() {
        match rows.last_mut() {
            Some(row) if lines[row[0]].beside(&lines[i]) => row.push(i),
            _ => rows.push(vec![i]),
        }
    }
    for row in &mut rows {
        row.sort_by(|&a, &b| lines[a].l.total_cmp(&lines[b].l));
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < rows.len() {
        if rows[start].len() < 2 {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < rows.len() && rows[end].len() >= 2 && {
            let (a, b) = (&lines[rows[end - 1][0]], &lines[rows[end][0]]);
            b.t - a.b < 1.5 * (a.b - a.t)
                && same_size(a, b)
                && aligned(lines, &rows[end - 1], &rows[end])
        } {
            end += 1;
        }
        let run = &rows[start..end];
        let entries: Vec<usize> = run.iter().flatten().copied().collect();
        let mean = entries.iter().map(|&i| lines[i].chars).sum::<usize>() / entries.len();
        let wide = entries.len() as f32 / run.len() as f32;
        // Two columns of prose have rows too; their entries are long.
        let short = if wide >= 2.8 { mean < 26 } else { mean < 16 };
        let listed = run.iter().all(|row| lines[row[0]].marker() == Some(true));
        if run.len() >= 3 && short && !listed && !(mean >= 12 && is_prose(lines, &entries)) {
            out.push(region("table", entries.iter().map(|&i| &lines[i])));
            for i in entries {
                lines[i].tabled = true;
            }
        }
        start = end;
    }
    out
}

/// Whether the entries are lines of narrow columns of prose (a newspaper's):
/// most fill the width of the column they start in, or go on mid-sentence.
fn is_prose(lines: &[Line], entries: &[usize]) -> bool {
    let full = entries
        .iter()
        .filter(|&&i| {
            let x = &lines[i];
            let width = entries
                .iter()
                .map(|&j| &lines[j])
                .filter(|y| (y.l - x.l).abs() < x.size)
                .map(Line::width)
                .fold(0.0, f32::max);
            x.width() > 0.85 * width
        })
        .count();
    let on = entries
        .iter()
        .filter(|&&i| lines[i].text.starts_with(char::is_lowercase))
        .count();
    full * 2 > entries.len() || on * 5 > entries.len() * 2
}

/// Whether two rows share columns: most entries of the shorter one have an
/// entry of the other at their left edge, right edge or centre.
fn aligned(lines: &[Line], a: &[usize], b: &[usize]) -> bool {
    let (few, many) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let hits = few
        .iter()
        .filter(|&&i| {
            let x = &lines[i];
            let tol = 0.6 * x.size;
            many.iter().any(|&j| {
                let y = &lines[j];
                (x.l - y.l).abs() < tol || (x.r - y.r).abs() < tol || centred(x, y)
            })
        })
        .count();
    hits >= 2 && hits * 3 >= few.len() * 2
}

#[cfg(all(test, feature = "ocr-prep"))]
mod tests {
    use super::*;

    /// A page of `(x, baseline row top, size, bold, text)` lines, half an em
    /// a character.
    fn page(lines: &[(f32, f32, f32, bool, &str)]) -> (PdfPage, Vec<LineStyle>) {
        let cells = lines
            .iter()
            .map(|&(l, t, size, _, text)| TextCell {
                text: text.to_string(),
                l,
                t,
                r: l + text.chars().count() as f32 * size * 0.5,
                b: t + size * 1.2,
            })
            .collect();
        let styles = lines
            .iter()
            .map(|&(_, _, size, bold, _)| LineStyle {
                size,
                bold: f32::from(u8::from(bold)),
                italic: 0.0,
            })
            .collect();
        (PdfPage::from_cells(600.0, 800.0, 1.0, cells), styles)
    }

    fn labels(page: &PdfPage, styles: &[LineStyle]) -> Vec<(&'static str, f32, f32)> {
        let mut r: Vec<_> = Reader::default()
            .regions(page, styles)
            .iter()
            .map(|r| (r.label, r.t, r.b))
            .collect();
        r.sort_by(|a, b| a.1.total_cmp(&b.1));
        r
    }

    const LONG: &str = "a line of running text that is as wide as the column it is set in";

    #[test]
    fn headings_paragraphs_and_lists_come_from_size_weight_and_spacing() {
        let (page, styles) = page(&[
            (50.0, 50.0, 20.0, false, "Large title"),
            (50.0, 90.0, 10.0, true, "Bold heading"),
            (50.0, 110.0, 10.0, false, LONG),
            (50.0, 123.0, 10.0, false, LONG),
            (50.0, 136.0, 10.0, false, "and its end."),
            (50.0, 160.0, 10.0, false, LONG),
            (50.0, 180.0, 10.0, false, "\u{2022} first item"),
            (50.0, 193.0, 10.0, false, "\u{2022} second item"),
            (290.0, 770.0, 10.0, false, "7"),
        ]);
        let got = labels(&page, &styles);
        let names: Vec<_> = got.iter().map(|g| g.0).collect();
        assert_eq!(
            names,
            [
                "section_header",
                "section_header",
                "text",
                "text",
                "list_item",
                "list_item",
                "page_footer"
            ]
        );
        assert_eq!(
            (got[2].1, got[2].2),
            (110.0, 148.0),
            "three lines, one block"
        );
    }

    /// A browser paints `<ul>` bullets as circles: no character says "list".
    #[test]
    fn a_drawn_bullet_makes_a_list_item_and_the_wrapped_line_stays_in_it() {
        let (mut page, styles) = page(&[
            (50.0, 100.0, 10.0, false, LONG),
            (80.0, 120.0, 10.0, false, LONG),
            (80.0, 133.0, 10.0, false, "the item's second line"),
            (80.0, 146.0, 10.0, false, "another item"),
        ]);
        page.shapes.boxes = vec![
            [70.0, 124.0, 74.0, 128.0],
            [70.0, 150.0, 74.0, 154.0],
            // A rule and a frame are no bullets.
            [40.0, 98.0, 560.0, 98.5],
            [20.0, 20.0, 580.0, 780.0],
        ];
        let got = labels(&page, &styles);
        let names: Vec<_> = got.iter().map(|g| g.0).collect();
        assert_eq!(names, ["text", "list_item", "list_item"]);
        assert_eq!((got[1].1, got[1].2), (120.0, 145.0));
    }

    #[test]
    fn aligned_short_entries_are_a_table_and_two_columns_of_prose_are_not() {
        let mut rows = Vec::new();
        for i in 0..4 {
            let t = 100.0 + 13.0 * i as f32;
            rows.push((50.0, t, 10.0, false, "Region"));
            rows.push((200.0, t, 10.0, false, "1,250"));
            rows.push((300.0, t, 10.0, false, "12 %"));
        }
        let (p, s) = page(&rows);
        assert_eq!(
            labels(&p, &s).iter().map(|g| g.0).collect::<Vec<_>>(),
            ["table"]
        );

        let prose = "forty characters of text in one column ok";
        let rows: Vec<_> = (0..4)
            .flat_map(|i| {
                let t = 100.0 + 13.0 * i as f32;
                [
                    (50.0, t, 10.0, false, prose),
                    (320.0, t, 10.0, false, prose),
                ]
            })
            .collect();
        let (p, s) = page(&rows);
        assert_eq!(
            labels(&p, &s).iter().map(|g| g.0).collect::<Vec<_>>(),
            ["text", "text"]
        );
    }

    /// A page of small print after the body: the body's size is the
    /// document's, so the one full-size line on it is no heading.
    #[test]
    fn the_body_size_is_the_documents() {
        let body: Vec<_> = (0..20)
            .map(|i| (50.0, 50.0 + 13.0 * i as f32, 10.0, false, LONG))
            .collect();
        let mut notes: Vec<_> = (0..8)
            .map(|i| (50.0, 100.0 + 9.0 * i as f32, 7.0, false, LONG))
            .collect();
        notes.push((50.0, 50.0, 10.0, false, "the end of the last paragraph"));
        let mut reader = Reader::default();
        let (p, s) = page(&body);
        reader.regions(&p, &s);
        let (p, s) = page(&notes);
        assert!(reader.regions(&p, &s).iter().all(|r| r.label == "text"));
    }

    #[test]
    fn markers_are_bullets_numbers_and_letters() {
        for (text, want) in [
            ("\u{2022} item", Some(true)),
            ("\u{2022}item", Some(true)),
            ("- item", Some(true)),
            ("-5 degrees", None),
            ("\u{f0b7} item", Some(true)),
            ("3. item", Some(false)),
            ("(a) item", Some(false)),
            ("[12] Author", Some(false)),
            ("J. Smith", None),
            ("2026. A year", None),
            ("plain", None),
        ] {
            assert_eq!(list_marker(text), want, "{text}");
        }
    }

    #[test]
    fn captions_and_page_numbers_are_told_from_headings() {
        assert!(is_caption("Table 2. Results") && is_caption("Abbildung 4: Aufbau"));
        assert!(!is_caption("Table of contents"));
        assert!(is_folio("7") && is_folio("- 7 -") && is_folio("Page 7 of 12"));
        assert!(!is_folio("Chapter 7") && !is_folio("2026 results"));
        assert!(is_dotted_number("4.1.2. Study area") && !is_dotted_number("4.5 %"));
    }
}
