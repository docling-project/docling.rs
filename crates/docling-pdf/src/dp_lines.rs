//! Port of docling-parse's line-cell sanitizer
//! (`src/parse/page_item_sanitators/cells.h` → `create_line_cells` /
//! `contract_cells_into_lines_v1`). It merges per-glyph char cells into line
//! cells via a 3-pass contraction — left-to-right, right-to-left, then
//! left-to-right with reverse — using corner-distance adjacency and inserting at
//! most one space per merge. This reproduces docling-parse's inter-word spacing
//! (justified double spaces, the space before a `:`, and RTL ordering) that an
//! ad-hoc gap-heuristic reconstruction can't.
//!
//! Geometry uses native PDF coordinates (y increases upward); each cell carries
//! its four transformed corners r0=bottom-left, r1=bottom-right, r2=top-right,
//! r3=top-left, exactly like `page_cell.h`.

use std::collections::HashMap;

use crate::pdfium_backend::{Glyph, TextCell};

// config.h: the factors that actually bind for line cells.
const MERGE: f64 = 1.0; // line_space_width_factor_for_merge (adjacency gate)
const MERGE_WITH_SPACE: f64 = 0.33; // line_space_width_factor_for_merge_with_space

// create_word_cells: words contract under their own, tighter factors — the
// adjacency gate is word_space_width_factor_for_merge (0.33) and the space
// threshold is twice that (2.0 * 0.33), which the 0.33 gate can never exceed,
// so a word cell never contains an inserted space. Space glyphs are hard
// word-boundary barriers during the contraction (`applicable`'s
// `block_spaces`) and are erased only afterwards, as docling-parse does.
const WORD_MERGE: f64 = 0.33; // word_space_width_factor_for_merge
const WORD_MERGE_WITH_SPACE: f64 = 2.0 * WORD_MERGE;
const H_TOL: f64 = 1.0; // horizontal_cell_tolerance (ligature eps_d1 relaxation)

#[derive(Clone)]
struct Cell {
    text: String,
    rx0: f64,
    ry0: f64, // bottom-left
    rx1: f64,
    ry1: f64, // bottom-right
    rx2: f64,
    ry2: f64, // top-right
    rx3: f64,
    ry3: f64, // top-left
    ltr: bool,
    active: bool,
    lig_carry: bool, // last_merged_cell_was_ligature
    font: u64,       // hash of docling-parse's font name (for enforce_same_font)
    // Cached invariants of `text` / the quad, maintained by `build_cells` and
    // `merge_with`. The contraction is quadratic in merge attempts, and
    // recomputing these per attempt (trim/char-count/ligature scans over the
    // *growing* line text, min/max over the quad) dominated large-page
    // parsing — the caches turn every attempt into flag reads.
    blank: bool,   // text.trim().is_empty()
    lig: bool,     // is_ligature(&text)
    fb: bool,      // any char in U+FB00..=U+FB06 (the range half of is_ligature)
    nchars: usize, // text.chars().count()
    b_l: f64,      // bounds(): axis-aligned quad extremes
    b_r: f64,
    b_b: f64,
    b_t: f64,
    /// The pen's origin and the font size, `[x, y, size]` ([`Glyph::pen`]),
    /// for the word contraction's baseline test (#921).
    pen: Option<[f64; 3]>,
    /// The glyph's font is a math face ([`Glyph::math_font`]).
    math_font: bool,
    /// Letter-spaced from the glyph before it ([`Glyph::spaced`]).
    spaced: bool,
    /// The clip box in force ([`Glyph::clip`]); a contracted cell keeps it
    /// only while all its glyphs share it.
    clip: Option<[f64; 4]>,
    /// The first glyph's full-precision quad hash ([`Glyph::exact`]).
    exact: u64,
    /// The show that drew it ([`Glyph::show`]), 0 when unknown.
    show: u32,
    /// Its text rendering mode ([`Glyph::render`]), -1 when unknown.
    render: i8,
}

impl Cell {
    /// Length of the bottom edge (baseline advance) — `page_cell.h::length`.
    fn length(&self) -> f64 {
        ((self.rx1 - self.rx0).powi(2) + (self.ry1 - self.ry0).powi(2)).sqrt()
    }

    /// Running mean glyph advance over the whole accumulated cell.
    fn avg_char_width(&self) -> f64 {
        if self.nchars > 0 {
            self.length() / self.nchars as f64
        } else {
            0.0
        }
    }

    /// Distance from this cell's bottom-right corner to `other`'s bottom-left.
    fn gap(&self, other: &Cell) -> f64 {
        ((self.rx1 - other.rx0).powi(2) + (self.ry1 - other.ry0).powi(2)).sqrt()
    }

    /// `is_adjacent_to`: both the bottom-corner gap (`< eps0`) and the top-corner
    /// gap (`< eps1`) must be small. The vertical component keeps different
    /// baselines/lines from merging.
    fn adjacent(&self, other: &Cell, eps0: f64, eps1: f64) -> bool {
        let d0 = self.gap(other);
        let d1 = ((self.rx2 - other.rx3).powi(2) + (self.ry2 - other.ry3).powi(2)).sqrt();
        d0 < eps0 && d1 < eps1
    }

    /// Punctuation/space cells are bidi-neutral bridges.
    fn same_orientation(&self, other: &Cell) -> bool {
        self.ltr == other.ltr || is_punct_or_space(&self.text) || is_punct_or_space(&other.text)
    }

    /// `merge_with`: absorb `other` (which lies to this cell's right). Insert at
    /// most one separator space when the gap exceeds `delta`. RTL prepends.
    ///
    /// `euclidean` picks the gap measure: docling-parse uses the **Euclidean
    /// corner distance** `d0` (the same one `is_adjacent_to` uses). The pure-Rust
    /// parser produces clean advance boxes, so it uses `d0` to match docling
    /// byte-for-byte. pdfium's loose boxes overhang (an `f` extends left and
    /// overlaps its neighbour), which a Euclidean distance reads as a false
    /// positive gap and over-inserts spaces (`Self` → `Sel f`); that path keeps
    /// the **signed horizontal gap** instead.
    fn merge_with(&mut self, other: &Cell, delta: f64, euclidean: bool) {
        let gap = if euclidean {
            self.gap(other)
        } else {
            other.rx0 - self.rx1
        };
        let space = delta < gap;
        if !self.ltr || !other.ltr {
            if space {
                self.text.insert(0, ' ');
            }
            self.text = format!("{}{}", other.text, self.text);
            self.ltr = false;
        } else {
            if space {
                self.text.push(' ');
            }
            self.text.push_str(&other.text);
            self.ltr = true;
        }
        if clips_differ(self.clip, other.clip) {
            self.clip = None;
        }
        // Extend the right edge to `other`.
        self.rx1 = other.rx1;
        self.ry1 = other.ry1;
        self.rx2 = other.rx2;
        self.ry2 = other.ry2;
        // Cache upkeep. Blankness and the ligature char-range scan distribute
        // over concatenation (the inserted separator is whitespace and not in
        // the range); the equality patterns ("ff", "fi", …) do NOT — "fi" is a
        // ligature cell, "fiction" is not — so a short merged text recomputes
        // exactly and a longer one (which no equality pattern can match) falls
        // back to the distributed range flag alone.
        self.blank = self.blank && other.blank;
        self.nchars += other.nchars + usize::from(space);
        self.fb = self.fb || other.fb;
        self.lig = if self.text.len() <= 3 {
            is_ligature(&self.text)
        } else {
            self.fb
        };
        let (l, r, b, t) = quad_bounds(self);
        self.b_l = l;
        self.b_r = r;
        self.b_b = b;
        self.b_t = t;
    }
}

/// Axis-aligned bounds of a cell's quad, `(l, r, b, t)` in PDF points (y-up),
/// from the cache `merge_with` maintains.
fn bounds(c: &Cell) -> (f64, f64, f64, f64) {
    (c.b_l, c.b_r, c.b_b, c.b_t)
}

/// The cached bounds' source of truth: min/max over the quad corners.
fn quad_bounds(c: &Cell) -> (f64, f64, f64, f64) {
    let xs = [c.rx0, c.rx1, c.rx2, c.rx3];
    let ys = [c.ry0, c.ry1, c.ry2, c.ry3];
    let fold = |it: &[f64], f: fn(f64, f64) -> f64| it.iter().copied().reduce(f).unwrap();
    (
        fold(&xs, f64::min),
        fold(&xs, f64::max),
        fold(&ys, f64::min),
        fold(&ys, f64::max),
    )
}

/// Is another active cell painted inside the horizontal gap between `i` and
/// `j`? The contraction walks cells in **stream** order, and a generator that
/// draws a line's bold runs after its regular text leaves them as later cells
/// — the space tolerance would then stitch `C.[ ]Zur Wahrung …` straight
/// across the hole where the bold `6.` sits, and the stranded token ends up at
/// the line's end ("… wenn Sie die Mitteilung 6."). An occupied gap is not a
/// gap. Space-only cells never block (they *are* the gap), and the scan is
/// skipped entirely for glyph-adjacent merges (no room for anything).
fn gap_occupied(cells: &[Cell], i: usize, j: usize) -> bool {
    let (al, ar, ab, at) = bounds(&cells[i]);
    let (bl, br, bb, bt) = bounds(&cells[j]);
    let (gl, gr) = if ar <= bl { (ar, bl) } else { (br, al) };
    if gr - gl < 0.5 {
        return false; // touching or overlapping — nothing fits in between
    }
    let (band_b, band_t) = (ab.min(bb), at.max(bt));
    cells.iter().enumerate().any(|(k, c)| {
        if k == i || k == j || !c.active || c.blank {
            return false;
        }
        let (cl, cr, cb, ct) = bounds(c);
        // Vertically on this line: most of the candidate inside the pair's band.
        let overlap = (ct.min(band_t) - cb.max(band_b)).max(0.0);
        overlap > 0.5 * (ct - cb).max(f64::EPSILON)
            // Horizontally: real ink inside the gap interval.
            && cr.min(gr) - cl.max(gl) > 0.1
    })
}

/// `applicable_for_merge`: both active and same reading orientation. A different
/// font normally blocks the merge (keeps a bold label and its value as separate
/// line cells). On the clean-box parser path, **punctuation/space cells bridge
/// fonts** so a sentence period set in a separate punctuation font joins its word
/// instead of fragmenting (`العمل .` → `العمل.`); letters still enforce the font.
fn applicable(a: &Cell, b: &Cell, parser: bool, block_spaces: bool) -> bool {
    if !a.active || !b.active {
        return false;
    }
    // Word mode (`block_spaces`): a space glyph is a hard word-boundary barrier
    // that never merges in either direction; the space cells themselves are
    // erased after the contraction (`create_word_cells`).
    if block_spaces && (is_all_space(&a.text) || is_all_space(&b.text)) {
        return false;
    }
    // A lone punctuation glyph (not a space) set in a separate punctuation font
    // bridges fonts so it joins its word — but only next to RTL text. In LTR a
    // different-font punctuation (e.g. a bold `:`) is a real run boundary docling
    // keeps spaced (`Laboratories :`); in Arabic the sentence period sits in a
    // Latin punctuation font yet attaches (`العمل.`). Parser path only.
    let lone_punct = |s: &str| {
        let mut ch = s.chars();
        matches!(ch.next(), Some(c) if c != ' ' && is_punct_or_space(&c.to_string()))
            && ch.next().is_none()
    };
    let punct_bridge =
        parser && ((lone_punct(&a.text) && !b.ltr) || (lone_punct(&b.text) && !a.ltr));
    let font_neutral = a.lig || b.lig || punct_bridge;
    if a.font != 0 && b.font != 0 && a.font != b.font && !font_neutral {
        return false;
    }
    a.same_orientation(b)
}

/// Left-to-right pass: `i` ascending accumulates cells to its right.
fn pass_ltr(cells: &mut [Cell], allow_reverse: bool, euclidean: bool, p: Factors) {
    for i in 0..cells.len() {
        if !cells[i].active {
            continue;
        }
        let mut j = i + 1;
        while j < cells.len() {
            if !applicable(&cells[i], &cells[j], euclidean, p.block_spaces) {
                break;
            }
            let i_lig = cells[i].lig || cells[i].lig_carry;
            let j_lig = cells[j].lig || cells[j].lig_carry;
            let d0 = cells[i].avg_char_width() * p.merge;
            let d1 = cells[i].avg_char_width() * p.merge_with_space;
            let adj_d1 = d0 + if i_lig || j_lig { H_TOL } else { 0.0 };
            if cells[i].adjacent(&cells[j], d0, adj_d1) && !gap_occupied(cells, i, j) {
                let other = cells[j].clone();
                cells[i].merge_with(&other, d1, euclidean);
                cells[i].lig_carry = other.lig;
                cells[j].active = false;
                j += 1; // i keeps absorbing the next cell to its right
            } else if allow_reverse
                && cells[j].adjacent(&cells[i], d0, adj_d1)
                && !gap_occupied(cells, j, i)
            {
                let other = cells[i].clone();
                cells[j].merge_with(&other, d1, euclidean);
                cells[j].lig_carry = other.lig;
                cells[i].active = false;
                break; // i is consumed
            } else {
                break;
            }
        }
    }
}

/// Right-to-left pass: `i` descending; its immediate left neighbour `i-1`
/// absorbs it (then the outer loop continues leftward through the absorber).
fn pass_rtl(cells: &mut [Cell], euclidean: bool, p: Factors) {
    let n = cells.len();
    for k in 0..n {
        let i = n - 1 - k;
        if !cells[i].active || i == 0 {
            continue;
        }
        let j = i - 1;
        if !applicable(&cells[i], &cells[j], euclidean, p.block_spaces) {
            continue;
        }
        let i_lig = cells[i].lig || cells[i].lig_carry;
        let j_lig = cells[j].lig || cells[j].lig_carry;
        let d0 = cells[i].avg_char_width() * p.merge;
        let d1 = cells[i].avg_char_width() * p.merge_with_space;
        let adj_d1 = d0 + if i_lig || j_lig { H_TOL } else { 0.0 };
        if cells[j].adjacent(&cells[i], d0, adj_d1) && !gap_occupied(cells, j, i) {
            let other = cells[i].clone();
            cells[j].merge_with(&other, d1, euclidean);
            cells[j].lig_carry = other.lig;
            cells[i].active = false;
        }
    }
}

/// The contraction's tuning: the adjacency-gate and space-insertion factors
/// (per `sanitize_bbox`'s callers) plus the word mode's space barrier.
#[derive(Clone, Copy)]
struct Factors {
    merge: f64,
    merge_with_space: f64,
    block_spaces: bool,
}

const LINE_FACTORS: Factors = Factors {
    merge: MERGE,
    merge_with_space: MERGE_WITH_SPACE,
    block_spaces: false,
};
const WORD_FACTORS: Factors = Factors {
    merge: WORD_MERGE,
    merge_with_space: WORD_MERGE_WITH_SPACE,
    block_spaces: true,
};

/// True when the cell's text is entirely whitespace (`utils::string::is_space`).
fn is_all_space(s: &str) -> bool {
    !s.is_empty() && s.chars().all(char::is_whitespace)
}

fn contract(cells: &mut Vec<Cell>, euclidean: bool, p: Factors) {
    pass_ltr(cells, false, euclidean, p);
    cells.retain(|c| c.active);
    pass_rtl(cells, euclidean, p);
    cells.retain(|c| c.active);
    pass_ltr(cells, true, euclidean, p);
    cells.retain(|c| c.active);
}

/// Build per-glyph char cells from a page's glyph stream (shared by the line and
/// word paths): drop degenerate spaces, recompose ligatures, init word segments.
fn build_cells(glyphs: &[Glyph], euclidean: bool) -> Vec<Cell> {
    let mut cells: Vec<Cell> = Vec::new();
    for g in glyphs {
        // Use the loose box (uniform font ascent/descent + advance) so adjacent
        // glyphs share a top edge, matching docling-parse's `compute_rect`.
        if !g.ll.is_finite() {
            continue;
        }
        // The char cell's quad: the loose rectangle for upright text, the
        // glyph's own rotated quad otherwise (#528) — the contraction below
        // works on corners and edge lengths, so it reads a 90°/180°/270° line
        // in its own reading order, exactly like docling-parse.
        let q = g.quad.map(|q| q.map(f64::from)).unwrap_or_else(|| {
            let (l, b, r, t) = (g.ll as f64, g.lb as f64, g.lr as f64, g.lt as f64);
            [l, b, r, b, r, t, l, t]
        });
        // Drop *degenerate* space glyphs (zero-width loose box): pdfium's generated
        // spaces get a zero-width box at the wrong baseline that breaks the
        // corner-distance adjacency. Without them the inter-word gap drives
        // `merge_with`'s space insertion. Spaces with a real width are kept (they
        // carry justified double-space information). The width is the baseline
        // edge — a rotated glyph's x extent is its em height.
        if g.ch == ' ' && (q[2] - q[0]).hypot(q[3] - q[1]) < 0.5 {
            continue;
        }
        // Recompose a ligature: pdfium decomposes one font glyph (Latin fi/ffi,
        // Arabic lam-alef) into several chars at the *same* loose box. Append them
        // into one cell so the contraction never inserts a space inside it.
        // "Same box": both baseline corners match as points, upright or
        // rotated. A ligature's chars share one box, baseline included; glyphs
        // stacked one under another at the same x (a chart's y-axis ticks
        // `3`…`8`, each placed by its own `cm`) are separate cells — comparing
        // the x span alone glued those into one `345678` cell carrying the
        // first tick's box (#609), where docling-parse keeps six.
        if let Some(last) = cells.last_mut() {
            // The window is docling-parse's near-copy tolerance (#1151,
            // docling-parse#367): 0.5 pt, but never more than half the
            // earlier glyph's width — in 0.5 pt text a whole advance is under
            // 0.5 pt, and `Committee`'s doubled `m`/`t`/`e` were taken for
            // re-stamps of the letter before.
            let tol = DUP_EPS.min(0.5 * last.length());
            let near = |ax: f64, ay: f64, bx: f64, by: f64| {
                let d = (ax - bx).hypot(ay - by);
                d < tol || d == 0.0
            };
            if near(last.rx0, last.ry0, q[0], q[1]) && near(last.rx1, last.ry1, q[2], q[3]) {
                // Overprint duplicate: the *same* character re-stamped, offset by a
                // fraction of its width (a kashida/elongation segment re-drawn for
                // weight). docling-parse drops it; appending over-counts
                // (right_to_left_02's `قويووووة` vs `قويوووة`). Require a real offset
                // (> 0.1) so a ligature expansion — which decomposes one glyph into
                // several chars at the *identical* box (`ﬀ`→`ff`, diff ≈ 0) — is still
                // recomposed; real doubled letters sit a full advance apart (> 0.5).
                //
                // A glyph at the identical box is a ligature's further
                // character only when it comes from the *same* code
                // ([`Glyph::cont`]); a new show that repaints the previous
                // glyph where it stands — `(\(Exercise 2) Tj 44.45 0 Td
                // (2\);) Tj` — is a re-stamp too, read once
                // (docling-parse#499, #1291), not `(Exercise 22);`.
                let offset = match g.quad {
                    None => (q[0] - last.rx0).abs(),
                    Some(_) => (q[0] - last.rx0).hypot(q[1] - last.ry0),
                };
                let restamp = offset > 0.1 || (!g.cont && g.font == last.font);
                if euclidean && restamp && last.text.ends_with(g.ch) {
                    continue;
                }
                last.text.push(g.ch);
                last.ltr = !is_right_to_left(&last.text);
                last.blank = last.blank && g.ch.is_whitespace();
                last.nchars += 1;
                // Recomposed ligature cells stay tiny; recomputing is exact.
                last.fb = last.fb || (0xFB00..=0xFB06).contains(&(g.ch as u32));
                last.lig = is_ligature(&last.text);
                continue;
            }
        }
        let text = g.ch.to_string();
        let ltr = !is_right_to_left(&text);
        let blank = g.ch.is_whitespace();
        let lig = is_ligature(&text);
        let fb = (0xFB00..=0xFB06).contains(&(g.ch as u32));
        cells.push(Cell {
            text,
            rx0: q[0],
            ry0: q[1],
            rx1: q[2],
            ry1: q[3],
            rx2: q[4],
            ry2: q[5],
            rx3: q[6],
            ry3: q[7],
            ltr,
            active: true,
            lig_carry: false,
            font: g.font,
            blank,
            lig,
            fb,
            nchars: 1,
            b_l: (g.ll as f64).min(g.lr as f64),
            b_r: (g.ll as f64).max(g.lr as f64),
            b_b: (g.lb as f64).min(g.lt as f64),
            b_t: (g.lb as f64).max(g.lt as f64),
            pen: g.pen.map(|p| p.map(f64::from)),
            math_font: g.math_font,
            spaced: g.spaced,
            clip: g.clip.map(|c| c.map(f64::from)),
            exact: g.exact,
            show: g.show,
            render: g.render,
        });
    }
    cells
}

/// docling-parse's overprint tolerance, in points (the overprint passes'
/// `eps` / `distance_limit`, and `remove_overlapping_text_cells(…, 0.5)`).
const DUP_EPS: f64 = 0.5;

/// Clip boxes whose edges differ by less than this are one clip
/// (docling-parse's `CLIP_BBOX_EPS`).
const CLIP_EPS: f64 = 1e-3;

/// The fraction of a glyph's extent along the writing axis — or of its
/// nominal text height, whichever is larger — a box must hide before the
/// glyph counts as cut (docling-parse's `CLIP_HIDDEN_FRACTION`).
const CLIP_HIDDEN: f64 = 0.2;

/// `clips_differ`: no clip differs from a clip; two clips differ when an
/// edge moves by more than [`CLIP_EPS`].
fn clips_differ(a: Option<[f64; 4]>, b: Option<[f64; 4]>) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(a), Some(b)) => (0..4).any(|k| (a[k] - b[k]).abs() > CLIP_EPS),
        _ => true,
    }
}

/// `cut_by`: `bx` hides more than [`CLIP_HIDDEN`] of the glyph along its
/// writing axis. A box shorter than the nominal text height along that axis
/// never cuts — a clip drawn tight around a period's ink, or a sliver under
/// which a producer repaints a glyph, is no table cell; a glyph cut at its
/// top or bottom still sits in its word and line.
fn cut_by(c: &Cell, bx: [f64; 4]) -> bool {
    let (dx, dy) = (c.rx1 - c.rx0, c.ry1 - c.ry0);
    let n = dx.hypot(dy);
    if n <= 1e-9 {
        return false;
    }
    let (ux, uy) = (dx / n, dy / n);
    let extent = |pts: [(f64, f64); 4]| {
        pts.iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &(x, y)| {
                let u = x * ux + y * uy;
                (lo.min(u), hi.max(u))
            })
    };
    let (g_lo, g_hi) = extent([
        (c.rx0, c.ry0),
        (c.rx1, c.ry1),
        (c.rx2, c.ry2),
        (c.rx3, c.ry3),
    ]);
    let (b_lo, b_hi) = extent([
        (bx[0], bx[1]),
        (bx[2], bx[1]),
        (bx[2], bx[3]),
        (bx[0], bx[3]),
    ]);
    let nominal = c
        .pen
        .map(|p| p[2])
        .unwrap_or_else(|| (c.rx3 - c.rx0).hypot(c.ry3 - c.ry0));
    if b_hi - b_lo < nominal {
        return false;
    }
    let hidden = (b_lo - g_lo).max(0.0) + (g_hi - b_hi).max(0.0);
    hidden > CLIP_HIDDEN * (g_hi - g_lo).max(nominal).max(1e-6)
}

/// `clip_hides`: the glyph's own clip cuts it.
fn clip_hides(c: &Cell) -> bool {
    c.clip.is_some_and(|bx| cut_by(c, bx))
}

/// docling-parse 7.26's `clip_boundary` (docling-parse#443, #1150): two
/// consecutive glyphs fitted into different boxes — a producer that fits
/// text into a table cell clips it there, and the hidden end runs under the
/// next cell (`AB-1001-XYZReplacement of …` read as one line). Both clipped:
/// the clips differ and one of the glyphs is cut by its own. One clipped:
/// that glyph is cut, and the same box also cuts the other (some producers
/// clip only the overflowing glyph and draw the rest of the word
/// unclipped). Glyphs whole under their clips always may join — producers
/// wrap every run, or every glyph, in a clip that does not cut it.
fn clip_boundary(lhs: &Cell, rhs: &Cell) -> bool {
    match (lhs.clip, rhs.clip) {
        (None, None) => false,
        (Some(_), Some(_)) => {
            clips_differ(lhs.clip, rhs.clip) && (clip_hides(lhs) || clip_hides(rhs))
        }
        (Some(bx), None) => clip_hides(lhs) && cut_by(rhs, bx),
        (None, Some(bx)) => clip_hides(rhs) && cut_by(lhs, bx),
    }
}

/// How many earlier candidates one grid bucket offers a lookup in the
/// overprint passes (docling-parse 7.28's `max_candidates` /
/// `candidate_limit`): dense overprinting stays linear.
const MAX_CANDIDATES: usize = 8;

/// A multiply-rotate hasher (rustc's `FxHasher`) for the overprint passes'
/// grid indexes: they hash every glyph and probe nine buckets per glyph,
/// and SipHash made those lookups a fifth of a text-layer parse.
#[derive(Default)]
struct GridHasher(u64);

impl std::hash::Hasher for GridHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.write_u64(u64::from_le_bytes(c.try_into().expect("eight bytes")));
        }
        for &b in chunks.remainder() {
            self.write_u64(u64::from(b));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
    fn write_i64(&mut self, n: i64) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// A [`HashMap`] under [`GridHasher`].
type GridMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<GridHasher>>;

/// The largest corner distance of two cells' quads (`corner_distance`).
/// docling-parse compares doubles; our quads come from `f32` boxes, so two
/// cells whose boxes round alike but whose full-precision quads differ
/// ([`Glyph::exact`]) are a hair apart, not coincident — `newspaper-00`
/// draws a column again 1e-5 pt off, and that is no exact copy there.
fn corner_distance(a: &Cell, b: &Cell) -> f64 {
    let d = (a.rx0 - b.rx0)
        .hypot(a.ry0 - b.ry0)
        .max((a.rx1 - b.rx1).hypot(a.ry1 - b.ry1))
        .max((a.rx2 - b.rx2).hypot(a.ry2 - b.ry2))
        .max((a.rx3 - b.rx3).hypot(a.ry3 - b.ry3));
    if d == 0.0 && a.exact != 0 && b.exact != 0 && a.exact != b.exact {
        1e-6
    } else {
        d
    }
}

/// `stroke_and_fill`: one cell stroked (`Tr` 1), the other filled (`Tr` 0,
/// or unknown) — the outline and the fill of one glyph painted apart.
fn stroke_and_fill(a: &Cell, b: &Cell) -> bool {
    let fills = |m: i8| m == -1 || m == 0;
    (a.render == 1 && fills(b.render)) || (b.render == 1 && fills(a.render))
}

/// The two cells overlap: their corners are closer than half the smaller
/// advance, and than [`DUP_EPS`] (the `overlapping` of docling-parse 7.28's
/// embedded pass).
fn overprints(a: &Cell, b: &Cell, offset: f64) -> bool {
    offset < DUP_EPS.min(0.5 * a.length().min(b.length()))
}

/// The glyph's clip, not cutting it along its writing axis, hides part of
/// it across that axis — a band of a line repainted through a strip clip
/// (`clipped_across_writing_axis`).
fn clipped_across_writing_axis(c: &Cell) -> bool {
    let Some(bx) = c.clip else {
        return false;
    };
    if clip_hides(c) {
        return false;
    }
    let (dx, dy) = (c.rx1 - c.rx0, c.ry1 - c.ry0);
    let norm = dx.hypot(dy);
    if norm <= 1e-9 {
        return false;
    }
    let (ux, uy) = (dx / norm, dy / norm);
    let across = |pts: [(f64, f64); 4]| {
        pts.iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &(x, y)| {
                let v = -uy * x + ux * y;
                (lo.min(v), hi.max(v))
            })
    };
    let clip = across([
        (bx[0], bx[1]),
        (bx[0], bx[3]),
        (bx[2], bx[1]),
        (bx[2], bx[3]),
    ]);
    let extent = across([
        (c.rx0, c.ry0),
        (c.rx1, c.ry1),
        (c.rx2, c.ry2),
        (c.rx3, c.ry3),
    ]);
    let height = extent.1 - extent.0;
    let visible = clip.1.min(extent.1) - clip.0.max(extent.0);
    height > 1e-9 && visible > 0.0 && visible < 0.9 * height
}

/// A cell's overprint grid bucket — text, font and the [`DUP_EPS`] cell of
/// its first corner, shifted by `(dx, dy)` — or `None` without a finite
/// corner.
fn overprint_bucket(c: &Cell, dx: i64, dy: i64) -> Option<(&str, u64, i64, i64)> {
    let (x, y) = ((c.rx0 / DUP_EPS).floor(), (c.ry0 / DUP_EPS).floor());
    (x.is_finite() && y.is_finite())
        .then(|| (c.text.as_str(), c.font, x as i64 + dx, y as i64 + dy))
}

/// docling-parse 7.28's `remove_overprinted_runs` over the char cells,
/// before any contraction (docling-parse#490, #1291) — what replaced 7.26's
/// `remove_duplicate_cells` (#1151), which dropped any equal glyph within
/// half a point of an earlier one on its line and so read `ALPHA` with
/// `PHI` drawn over its `PH` as `ALPHAI`, and a sentence repainted through
/// a strip clip as `S ifi th t th … pecifies that the … sabled`.
///
/// The cells are read into provisional lines first ([`collect_runs`] with
/// `split_overprints`), longest first, and a line is dropped as a copy of
/// a line kept before it only with evidence:
/// - a whole line with the same text whose glyphs repeat the kept line's
///   one for one, each within `min(0.5, half its advance)`, and either
///   painted again in a way that explains it (a stroke + fill pair, or a
///   clip that hides a band of the glyph across the line), or exactly at
///   the same place, or right after it in the stream;
/// - a shorter fragment whose glyphs match the kept line's in order, and
///   painted again that way — a clipped band of a line is that line once.
///
/// Anything else stays: a copy a point away, the same line elsewhere, a
/// different word over this one (`BAT` / `PAT`). Then
/// [`remove_embedded_overprints`] reads the copies inside lines.
fn remove_overprinted_runs(cells: &mut Vec<Cell>, zero_advance_run: bool) {
    if cells.len() < 2 {
        return;
    }
    let dead = {
        let (runs, sources) = collect_runs(cells, zero_advance_run, true);
        // A run of spaces alone is no line.
        let lines: Vec<usize> = (0..runs.len())
            .filter(|&r| runs[r].iter().any(|c| !c.space))
            .collect();
        if lines.len() < 2 {
            Vec::new()
        } else {
            // A line's text is only asked of a whole-line candidate, and
            // assembling every line's words is a second contraction of the
            // page: read it on demand, once.
            let spaces = std::cell::OnceCell::new();
            let texts: Vec<std::cell::OnceCell<String>> =
                runs.iter().map(|_| std::cell::OnceCell::new()).collect();
            let text = |r: usize| -> &str {
                texts[r].get_or_init(|| {
                    let spaces = spaces.get_or_init(|| page_spaces(&runs));
                    assemble_run(&runs[r], WordGap::Adaptive, spaces)
                        .map(|(_, line)| line.text)
                        .unwrap_or_default()
                })
            };
            let ranges: Vec<(usize, usize)> = lines.iter().map(|&r| sources[r]).collect();
            overprinted_lines(cells, &ranges, |a, b| text(lines[a]) == text(lines[b]))
        }
    };
    for (b, e) in dead {
        cells[b..e].iter_mut().for_each(|c| c.active = false);
    }
    remove_embedded_overprints(cells, zero_advance_run);
    cells.retain(|c| c.active);
}

/// The source ranges of the provisional lines (`lines`, their source
/// ranges in order) that copy a line kept before them (see
/// [`remove_overprinted_runs`]); `same_text` compares two lines' texts.
fn overprinted_lines(
    cells: &[Cell],
    lines: &[(usize, usize)],
    same_text: impl Fn(usize, usize) -> bool,
) -> Vec<(usize, usize)> {
    // Each line's visible glyphs, longest line first, source order kept
    // among equals.
    let mut runs: Vec<(usize, Vec<usize>)> = lines
        .iter()
        .enumerate()
        .filter_map(|(line, &(b, e))| {
            let glyphs: Vec<usize> = (b..e)
                .filter(|&i| cells[i].active && !cells[i].text.is_empty() && !cells[i].blank)
                .collect();
            (!glyphs.is_empty()).then_some((line, glyphs))
        })
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.1.len()));

    // The glyphs of the kept lines by bucket, as (rank, offset) in
    // ascending order.
    type Postings = Vec<(usize, usize)>;
    let mut index: GridMap<(&str, u64, i64, i64), Postings> = GridMap::default();
    fn visit(
        index: &GridMap<(&str, u64, i64, i64), Postings>,
        c: &Cell,
        mut f: impl FnMut(&Postings) -> bool,
    ) -> bool {
        for dx in -1..=1 {
            for dy in -1..=1 {
                let hit = overprint_bucket(c, dx, dy).and_then(|k| index.get(&k));
                if hit.is_some_and(&mut f) {
                    return true;
                }
            }
        }
        false
    }
    // Whether `lhs` repaints `rhs`, updating whether every pair so far is
    // exact and whether any is explained by its paint.
    let paint_matches = |lhs: &Cell, rhs: &Cell, exact: &mut bool, repeated: &mut bool| {
        if lhs.ltr != rhs.ltr {
            return false;
        }
        let width = lhs.length().min(rhs.length());
        let d = corner_distance(lhs, rhs);
        if d != 0.0 && d >= DUP_EPS.min(0.5 * width) {
            return false;
        }
        let paired = stroke_and_fill(lhs, rhs);
        let different_clips = clips_differ(lhs.clip, rhs.clip);
        let clipped = different_clips
            && (clipped_across_writing_axis(lhs) || clipped_across_writing_axis(rhs));
        if different_clips && !(paired || clipped) {
            return false;
        }
        *exact = *exact && d == 0.0;
        *repeated = *repeated || paired || clipped;
        true
    };

    let mut dead = Vec::new();
    for rank in 0..runs.len() {
        let (line, ref glyphs) = runs[rank];
        let matches = |&(kept, at): &(usize, usize)| {
            let (kept_line, ref retained) = runs[kept];
            let whole = glyphs.len() == retained.len();
            if whole && (at != 0 || !same_text(line, kept_line)) {
                return false;
            }
            if retained.len() - at < glyphs.len() {
                return false;
            }
            let (mut exact, mut repeated) = (true, false);
            if !paint_matches(
                &cells[glyphs[0]],
                &cells[retained[at]],
                &mut exact,
                &mut repeated,
            ) {
                return false;
            }
            let mut next = at + 1;
            for &g in &glyphs[1..] {
                let glyph = &cells[g];
                if whole {
                    let other = &cells[retained[next]];
                    next += 1;
                    if glyph.text != other.text
                        || glyph.font != other.font
                        || !paint_matches(glyph, other, &mut exact, &mut repeated)
                    {
                        return false;
                    }
                    continue;
                }
                // The next glyph of the kept line this one repaints; the
                // postings are sorted, so a bisection finds where to look.
                let mut matched = (retained.len(), exact, repeated);
                visit(&index, glyph, |cands| {
                    let begin = cands.partition_point(|&p| p < (kept, next));
                    for &(r, o) in cands[begin..].iter().take(MAX_CANDIDATES) {
                        if r != kept || o >= matched.0 {
                            break;
                        }
                        let (mut e, mut p) = (exact, repeated);
                        if paint_matches(glyph, &cells[retained[o]], &mut e, &mut p) {
                            matched = (o, e, p);
                            break;
                        }
                    }
                    false
                });
                if matched.0 == retained.len() {
                    return false;
                }
                (exact, repeated, next) = (matched.1, matched.2, matched.0 + 1);
            }
            // A whole copy elsewhere in the stream, shifted a little, is
            // left to the word and line pass unless its paint or its place
            // right after the kept line says it is a repeat.
            repeated || (whole && (exact || line.abs_diff(kept_line) == 1))
        };
        let duplicate = visit(&index, &cells[glyphs[0]], |cands| {
            cands.iter().take(MAX_CANDIDATES).any(&matches)
        });
        if duplicate {
            dead.push(lines[line]);
            continue;
        }
        for (offset, &g) in glyphs.iter().enumerate() {
            if let Some(k) = overprint_bucket(&cells[g], 0, 0) {
                index.entry(k).or_default().push((rank, offset));
            }
        }
    }
    dead
}

/// docling-parse 7.28's `remove_embedded_overprints` (docling-parse#490,
/// #1291): the copies inside the lines the line pass kept. A glyph goes
/// only in favour of an earlier one with the same text and font that it
/// overlaps (corners within `min(0.5, half the smaller advance)`), when
/// - its whole show repeats an earlier show of the same length glyph for
///   glyph under one translation (0.07 pt of slack), the shows adjacent,
///   on one line, or a stroke + fill pair;
/// - it is the stroke to the other's fill (or back), both lone glyphs or
///   neighbours on a line;
/// - it sits exactly on the other, in the same show, both lone, or right
///   after it on its line;
/// - it follows it in the same show on its line — `[(A) 650 (ABC)] TJ`
///   reads `ABC` — or, right-to-left, continues a chain of the same glyph
///   across a show boundary (a kashida drawn in pieces);
/// - it is one corner of a faux-bold square: the glyph is painted at the
///   four corners of a small rectangle (both axial offsets at least
///   0.08 pt, and their sum, among the neighbours).
///
/// A different clip keeps a glyph unless a stroke + fill pair explains it.
fn remove_embedded_overprints(cells: &mut [Cell], zero_advance_run: bool) {
    struct At {
        source: usize,
        span: usize,
        run: usize,
    }
    let mut glyphs: Vec<At> = Vec::new();
    // Each show's glyphs as a range of `glyphs`.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut run = 0;
    let mut prev_raw: Option<usize> = None;
    let mut prev_active: Option<RunCell> = None;
    for (i, c) in cells.iter().enumerate() {
        if c.text.is_empty() || c.blank {
            continue;
        }
        let new_span = prev_raw.is_none_or(|p| {
            let p = &cells[p];
            c.pen.is_none() || p.pen.is_none() || c.show == 0 || p.show != c.show
        });
        if new_span {
            spans.push((glyphs.len(), glyphs.len()));
        }
        if c.active {
            let rc = RunCell::new(c);
            if prev_active.as_ref().is_some_and(|p| {
                clip_boundary(p.cell, c) || !continues_line(p, &rc, zero_advance_run)
            }) {
                run += 1;
            }
            prev_active = Some(rc);
        }
        glyphs.push(At {
            source: i,
            span: spans.len() - 1,
            run,
        });
        spans.last_mut().expect("a span is open").1 += 1;
        prev_raw = Some(i);
    }
    if glyphs.len() < 2 {
        return;
    }
    let mut alive: Vec<bool> = glyphs.iter().map(|g| cells[g.source].active).collect();
    {
        let cell = |k: usize| &cells[glyphs[k].source];
        let mut index: GridMap<(&str, u64, i64, i64), Vec<usize>> = GridMap::default();
        for k in 0..glyphs.len() {
            if let Some(key) = overprint_bucket(cell(k), 0, 0) {
                index.entry(key).or_default().push(k);
            }
        }
        let visit = |c: &Cell, f: &mut dyn FnMut(usize) -> bool| {
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let Some(hit) = overprint_bucket(c, dx, dy).and_then(|k| index.get(&k)) else {
                        continue;
                    };
                    if hit.iter().take(MAX_CANDIDATES).any(|&j| f(j)) {
                        return true;
                    }
                }
            }
            false
        };

        // Whole shows repeated under one translation.
        const TRANSLATION_SLACK: f64 = 0.07;
        for &(b, e) in &spans {
            let len = e - b;
            if len < 2 || !alive[b] {
                continue;
            }
            let first = cell(b);
            let duplicate = visit(first, &mut |j| {
                if j >= b {
                    return false;
                }
                let other = spans[glyphs[j].span];
                if j != other.0 || len != other.1 - other.0 || !alive[j] {
                    return false;
                }
                let (dx, dy) = (first.rx0 - cell(j).rx0, first.ry0 - cell(j).ry0);
                if dx.hypot(dy) > 0.0
                    && glyphs[b].span - glyphs[j].span > 1
                    && glyphs[b].run != glyphs[j].run
                    && !stroke_and_fill(first, cell(j))
                {
                    return false;
                }
                (0..len).all(|k| {
                    let (l, r) = (cell(b + k), cell(j + k));
                    let offset = corner_distance(l, r);
                    alive[j + k]
                        && l.text == r.text
                        && l.font == r.font
                        && l.ltr == r.ltr
                        && !clips_differ(l.clip, r.clip)
                        && (offset == 0.0 || overprints(l, r, offset))
                        && (l.rx0 - r.rx0 - dx).hypot(l.ry0 - r.ry0 - dy) <= TRANSLATION_SLACK
                })
            });
            if duplicate {
                alive[b..e].iter_mut().for_each(|a| *a = false);
            }
        }

        // A producer moves back over the glyphs it just drew on a line,
        // paints them again and goes on with new text — LaTeX around a
        // cross-reference: `[(\(Exercise)-396.4(32)]TJ 18.684 0 TD
        // [(32\)) …]TJ` (docling-parse#499, after 7.28; #1291 P2). The
        // repaint goes when it repeats every glyph from the earlier copy up
        // to itself, in order, under one translation, and that stretch lies
        // on one line, so a copy of earlier lines keeps its glyphs.
        for i in 1..glyphs.len() {
            if !alive[i] {
                continue;
            }
            let mut repainted = 0;
            visit(cell(i), &mut |j| {
                if j >= i || i + (i - j) > glyphs.len() || glyphs[j].run != glyphs[i - 1].run {
                    return false;
                }
                let length = i - j;
                let (dx, dy) = (cell(i).rx0 - cell(j).rx0, cell(i).ry0 - cell(j).ry0);
                let repeats = (0..length).all(|k| {
                    let (l, r) = (cell(i + k), cell(j + k));
                    let offset = corner_distance(l, r);
                    alive[i + k]
                        && alive[j + k]
                        && l.text == r.text
                        && l.font == r.font
                        && l.render == r.render
                        && l.ltr == r.ltr
                        && !clips_differ(l.clip, r.clip)
                        && (offset == 0.0 || overprints(l, r, offset))
                        && (l.rx0 - r.rx0 - dx).hypot(l.ry0 - r.ry0 - dy) <= TRANSLATION_SLACK
                });
                if repeats {
                    repainted = length;
                }
                repeats
            });
            alive[i..i + repainted].iter_mut().for_each(|a| *a = false);
        }

        // Faux bold at the corners of a small rectangle: `second` is one of
        // the corners around `first` when both axial offsets (at least
        // 0.08 pt) and their sum are among `first`'s overlapping neighbours.
        let offset_pattern = |first: &Cell, second: &Cell| {
            const SLACK: f64 = 0.025;
            const MINIMUM: f64 = 0.08;
            let mut offsets: Vec<(f64, f64)> = Vec::with_capacity(MAX_CANDIDATES);
            visit(first, &mut |j| {
                let other = cell(j);
                if first.ltr == other.ltr
                    && !clips_differ(first.clip, other.clip)
                    && overprints(first, other, corner_distance(first, other))
                {
                    offsets.push((other.rx0 - first.rx0, other.ry0 - first.ry0));
                }
                offsets.len() == MAX_CANDIDATES
            });
            let (dx, dy) = (second.rx0 - first.rx0, second.ry0 - first.ry0);
            let has = |x: f64, y: f64| {
                offsets
                    .iter()
                    .any(|p| (p.0 - x).abs() <= SLACK && (p.1 - y).abs() <= SLACK)
            };
            offsets.iter().any(|&(vx, ox)| {
                vx.abs() >= MINIMUM
                    && ox.abs() <= SLACK
                    && offsets.iter().any(|&(oy, vy)| {
                        vy.abs() >= MINIMUM
                            && oy.abs() <= SLACK
                            && (dx.abs() <= SLACK || (dx - vx).abs() <= SLACK)
                            && (dy.abs() <= SLACK || (dy - vy).abs() <= SLACK)
                            && has(vx, vy)
                    })
            })
        };

        // Lone glyphs painted again.
        for i in 0..glyphs.len() {
            if !alive[i] {
                continue;
            }
            let c = cell(i);
            let duplicate = visit(c, &mut |j| {
                if j >= i || !alive[j] {
                    return false;
                }
                let earlier = cell(j);
                let offset = corner_distance(c, earlier);
                if offset != 0.0 && !overprints(c, earlier, offset) {
                    return false;
                }
                let same_span = glyphs[i].span == glyphs[j].span;
                let same_run = glyphs[i].run == glyphs[j].run;
                let (span, prior) = (spans[glyphs[i].span], spans[glyphs[j].span]);
                let singleton_pair = span.1 - span.0 == 1 && prior.1 - prior.0 == 1;
                let adjacent = i == j + 1;
                let different_clips = clips_differ(c.clip, earlier.clip);
                if c.ltr != earlier.ltr {
                    return false;
                }
                if stroke_and_fill(c, earlier)
                    && (singleton_pair || (same_run && adjacent))
                    && (!different_clips
                        || (offset == 0.0 && !clip_hides(c) && !clip_hides(earlier)))
                {
                    return true;
                }
                if different_clips {
                    return false;
                }
                if offset == 0.0 && (same_span || singleton_pair || (same_run && adjacent)) {
                    return true;
                }
                if adjacent && same_run {
                    if same_span {
                        return true;
                    }
                    // A right-to-left producer may change shows in the
                    // middle of an elongation: the step from the glyph
                    // before the earlier one gives the chain's scale.
                    if !c.ltr && j > 0 && glyphs[j - 1].run == glyphs[j].run {
                        let neighbour = cell(j - 1);
                        if neighbour.text == earlier.text
                            && neighbour.font == earlier.font
                            && corner_distance(earlier, neighbour) >= 2.0 * offset
                        {
                            return true;
                        }
                    }
                }
                offset != 0.0 && offset_pattern(earlier, c)
            });
            if duplicate {
                alive[i] = false;
            }
        }
    }
    for (g, a) in glyphs.iter().zip(alive) {
        cells[g.source].active = a;
    }
}

/// A cell as [`overlapping_copies`] compares it: text, font, left-to-right,
/// the quad, the clip box.
type CopyKey<'a> = (&'a str, u64, bool, [f64; 8], Option<[f64; 4]>);

/// docling-parse 7.26's `remove_overlapping_text_cells(…, 0.5)` over the
/// contracted word cells and line cells (docling-parse#367, #1151): a cell
/// is a copy of an earlier one with the same text, font and writing
/// direction whose every corner is closer than `min(0.5, 0.1 × the smallest
/// width or height of the two)` (0 always counts) — the copy of a line drawn
/// again after other text, a rotated line stamped twice. The first copy is
/// kept, the order preserved; a partial match or an overlap alone never
/// counts. Candidates are bucketed by text, font and a 0.5 pt grid of the
/// first corner, so a copy is looked for in the 3 × 3 buckets around its
/// own. The clips must not differ either ([`clips_differ`], #1150): the
/// same token in two table cells is two tokens. docling-parse also asks
/// for the same widget state, which glyphs here do not carry. Returns the
/// keep mask.
fn overlapping_copies(cells: &[CopyKey]) -> Vec<bool> {
    let mut keep = vec![true; cells.len()];
    // (text, font, grid column, grid row) → the earlier cells there, each
    // with its width and height.
    type Bucket<'a> = (&'a str, u64, i64, i64);
    let mut buckets: HashMap<Bucket, Vec<(usize, f64, f64)>> = HashMap::new();
    for (i, &(text, font, ltr, q, clip)) in cells.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        let (col, row) = ((q[0] / DUP_EPS).floor(), (q[1] / DUP_EPS).floor());
        let w = (q[2] - q[0]).hypot(q[3] - q[1]);
        let h = (q[6] - q[0]).hypot(q[7] - q[1]);
        if !(col.is_finite() && row.is_finite() && w.is_finite() && h.is_finite()) {
            continue;
        }
        let (col, row) = (col as i64, row as i64);
        let copy = (-1..=1).any(|dx| {
            (-1..=1).any(|dy| {
                buckets
                    .get(&(text, font, col + dx, row + dy))
                    .is_some_and(|earlier| {
                        earlier.iter().any(|&(k, pw, ph)| {
                            let (_, _, pltr, p, pclip) = cells[k];
                            let tol = DUP_EPS.min(0.1 * w.min(h).min(pw).min(ph));
                            pltr == ltr
                                && !clips_differ(clip, pclip)
                                && (0..4).all(|c| {
                                    let d =
                                        (q[2 * c] - p[2 * c]).hypot(q[2 * c + 1] - p[2 * c + 1]);
                                    d < tol || d == 0.0
                                })
                        })
                    })
            })
        });
        if copy {
            keep[i] = false;
        } else {
            buckets
                .entry((text, font, col, row))
                .or_default()
                .push((i, w, h));
        }
    }
    keep
}

/// Build line cells from a page's glyph stream under the process's word-gap
/// rule (`DOCLING_RS_PDF_WORD_GAP`, #921).
pub(crate) fn line_cells(glyphs: &[Glyph], page_h: f32, euclidean: bool) -> Vec<TextCell> {
    line_and_word_cells_with(glyphs, page_h, euclidean, WordGap::from_env()).0
}

/// Build **word** cells from a page's glyph stream via docling-parse's
/// `create_word_cells`: a second contraction over the same char cells under the
/// word factors — adjacency gate 0.33 (vs the line's 1.0), so a gap wide enough
/// to become a line-internal space still merges glyphs into one spaceless word
/// when it stays under the gate (tight-set Korean: line `1군 감염병`, word
/// `1군감염병`); real space glyphs are hard barriers and are erased afterwards.
/// These are the per-word tokens TableFormer matches table-grid cells against.
pub(crate) fn word_cells(glyphs: &[Glyph], page_h: f32, euclidean: bool) -> Vec<TextCell> {
    line_and_word_cells_with(glyphs, page_h, euclidean, WordGap::from_env()).1
}

/// Build the line cells **and** the word cells from one shared glyph build
/// under docling-parse ≤ 6's contraction ([`WordGap::Legacy`]): the char
/// cells are constructed once and contracted twice, under the line factors
/// and the word factors respectively — exactly docling-parse's
/// `create_line_cells` + `create_word_cells` pair. The tests pin the legacy
/// contraction through it; production goes through the process's rule.
#[cfg(test)]
pub(crate) fn line_and_word_cells(
    glyphs: &[Glyph],
    page_h: f32,
    euclidean: bool,
) -> (Vec<TextCell>, Vec<TextCell>) {
    line_and_word_cells_with(glyphs, page_h, euclidean, WordGap::Legacy)
}

/// [`line_and_word_cells`] under the word-gap rule `gap` (#921): the legacy
/// contraction, or docling-parse ≥ 7's line runs.
pub(crate) fn line_and_word_cells_with(
    glyphs: &[Glyph],
    page_h: f32,
    euclidean: bool,
    gap: WordGap,
) -> (Vec<TextCell>, Vec<TextCell>) {
    line_and_word_cells_cut(glyphs, page_h, euclidean, gap, zero_advance_run())
}

/// `DOCLING_RS_PDF_ZERO_ADVANCE_RUN`: off. On, the glyph after a
/// zero-advance one starts a line run, as in docling-parse ≥ 7 — its
/// `facing_edge_overlap` takes the writing axis from the left cell's bottom
/// edge and returns 0 for one of no length. That cuts an Arabic word at its
/// tanween and sets the pieces apart (`أيضًا` reads `أيض ً`, its tail a clause
/// away), and docling's groundtruth has it so: the knob is for comparing
/// against docling, not for reading. Off, the mark stays in its line.
fn zero_advance_run() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| docling_core::env::flag("DOCLING_RS_PDF_ZERO_ADVANCE_RUN"))
}

/// [`line_and_word_cells_with`] with [`zero_advance_run`] as an argument.
fn line_and_word_cells_cut(
    glyphs: &[Glyph],
    page_h: f32,
    euclidean: bool,
    gap: WordGap,
    zero_advance_run: bool,
) -> (Vec<TextCell>, Vec<TextCell>) {
    let mut built = build_cells(glyphs, euclidean);
    remove_overprinted_runs(&mut built, zero_advance_run);
    if gap != WordGap::Legacy {
        return contract_runs(&built, gap, page_h, zero_advance_run);
    }
    let to_text_cell = |c: Cell| {
        let l = c.rx0.min(c.rx1).min(c.rx2).min(c.rx3) as f32;
        let r = c.rx0.max(c.rx1).max(c.rx2).max(c.rx3) as f32;
        let top = c.ry0.max(c.ry1).max(c.ry2).max(c.ry3) as f32;
        let bot = c.ry0.min(c.ry1).min(c.ry2).min(c.ry3) as f32;
        TextCell {
            text: c.text,
            l,
            t: page_h - top,
            r,
            b: page_h - bot,
        }
    };
    // Word run: docling-parse's `create_word_cells` order — copy the char
    // cells, contract (`sanitize_bbox`), *then* erase the spaces. The space
    // glyphs stay in the stream during the contraction, where `applicable`'s
    // `block_spaces` makes each one a hard word boundary; they are dropped
    // afterwards by the blank filter below. Filtering them out up front let
    // the 0.33 gate alone decide word breaks, which glues tight-set Latin
    // (`MODE` + `to`: 1.8 pt apart under a 2.0 pt gate → `MODEto`) and the
    // thin-spaced Korean docling-parse ≥ 7 keeps apart (`1군` `감염병`).
    let mut word_run: Vec<Cell> = built.clone();
    let mut cells = built;
    contract(&mut cells, euclidean, LINE_FACTORS);
    drop_overlapping_cells(&mut cells);
    let lines = to_text_cells(cells, to_text_cell);
    contract(&mut word_run, euclidean, WORD_FACTORS);
    word_run.retain(|c| !c.text.trim().is_empty());
    drop_overlapping_cells(&mut word_run);
    let words = to_text_cells(word_run, to_text_cell);
    (lines, words)
}

/// [`overlapping_copies`] over contracted [`Cell`]s.
fn drop_overlapping_cells(cells: &mut Vec<Cell>) {
    let keys: Vec<_> = cells
        .iter()
        .map(|c| {
            let q = [c.rx0, c.ry0, c.rx1, c.ry1, c.rx2, c.ry2, c.rx3, c.ry3];
            (c.text.as_str(), c.font, c.ltr, q, c.clip)
        })
        .collect();
    let keep = overlapping_copies(&keys);
    let mut it = keep.into_iter();
    cells.retain(|_| it.next().unwrap_or(true));
}

/// Map the contracted cells into a freshly allocated, exactly sized vector.
///
/// A plain `into_iter().map(..).collect()` would take std's in-place-collect
/// path and hand back the *input's* allocation: one ~150-byte [`Cell`] slot per
/// glyph of the page, reinterpreted as ~4× as many 40-byte [`TextCell`] slots,
/// while the contraction leaves a few glyphs per cell. Callers keep these
/// vectors for the whole document (the text-layer path holds every page), so
/// the dead capacity added up to ~30× the cells' real size — gigabytes on a
/// long table-heavy PDF.
fn to_text_cells(cells: Vec<Cell>, f: impl Fn(Cell) -> TextCell) -> Vec<TextCell> {
    let mut out = Vec::with_capacity(cells.len());
    out.extend(cells.into_iter().map(f));
    out
}

pub(crate) fn is_rtl_char(c: char) -> bool {
    let ch = c as u32;
    (0x0600..=0x06FF).contains(&ch)
        || (0x0750..=0x077F).contains(&ch)
        || (0x08A0..=0x08FF).contains(&ch)
        || (0xFB50..=0xFDFF).contains(&ch)
        || (0xFE70..=0xFEFF).contains(&ch)
        || (0x0590..=0x05FF).contains(&ch)
        || (0xFB1D..=0xFB4F).contains(&ch)
        || (0x0700..=0x074F).contains(&ch)
        || (0x0780..=0x07BF).contains(&ch)
        || (0x07C0..=0x07FF).contains(&ch)
}

/// All codepoints are RTL-script (matches `string.h::is_right_to_left`).
fn is_right_to_left(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_rtl_char)
}

/// A single-codepoint punctuation/space cell (matches `string.h`).
fn is_punct_or_space(s: &str) -> bool {
    let mut chars = s.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    if matches!(
        c,
        ' ' | '\t'
            | '\n'
            | '\r'
            | '\u{0c}'
            | '\u{0b}'
            | '.'
            | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '\''
            | '"'
            | '`'
            | '\u{2018}'
            | '\u{2019}'
            | '\u{201c}'
            | '\u{201d}'
            | '-'
            | '\u{2013}'
            | '\u{2014}'
            | '_'
            | '/'
            | '\\'
            | '|'
            | '@'
            | '#'
            | '%'
            | '&'
            | '*'
            | '+'
            | '='
            | '<'
            | '>'
    ) {
        return true;
    }
    let ch = c as u32;
    (0x2000..=0x206F).contains(&ch)
        || (0x3000..=0x303F).contains(&ch)
        || (0xFE50..=0xFE6F).contains(&ch)
        || (0xFF00..=0xFF0F).contains(&ch)
        || (0xFF1A..=0xFF1F).contains(&ch)
        || (0xFF3B..=0xFF5E).contains(&ch)
}

/// Ligature glyph or its ASCII spelling (matches `string.h::is_ligature`).
fn is_ligature(s: &str) -> bool {
    matches!(s, "ff" | "fi" | "fl" | "ffi" | "ffl")
        || s.chars().any(|c| (0xFB00..=0xFB06).contains(&(c as u32)))
}

// ------------------------------------------------------------ word gaps (#921)

/// How a word boundary is decided where the PDF draws no space glyph — a
/// word set apart only by moving the text cursor (#921).
///
/// [`WordGap::Adaptive`], the default, and [`WordGap::Factor`] follow
/// docling-parse ≥ 7's contractor (`cells.h::contract`, 2026-09, PR #351 —
/// what docling ≥ 2.142 runs on, `docling-parse>=7.22`): glyphs are grouped
/// into line runs by geometry alone (no font boundary), every gap between
/// two visible glyphs is normalized by the mean advance of those two
/// glyphs, and a normalized gap above the threshold starts a new word; an
/// explicit space glyph is always a boundary. Line cells are the run's
/// words joined by single spaces. Letter spacing is detected first
/// ([`tracked_gaps`]) — our addition, where docling-parse cuts letter-spaced
/// words mid-word.
///
/// [`WordGap::Legacy`] is the contraction above: the docling-parse ≤ 6 rule
/// this port started from, where a gap splits two words when it exceeds
/// 0.33 × the running mean advance of the cell accumulated so far — a cell
/// that restarts at every font change, so the threshold drifts along a line
/// (`und dem` in a second font resource read `unddem`: 1.955 pt against
/// 0.33 × 5.925 pt, the mean of `und` alone).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum WordGap {
    /// docling-parse ≤ 6's running-mean contraction.
    Legacy,
    /// A fixed normalized threshold for every line.
    Factor(f64),
    /// docling-parse ≥ 7's line-local threshold: a two-cluster k-means over
    /// the line's normalized gaps (character spacing vs word spacing), at
    /// least 0.18, capped at 0.35, 0.25 when the gaps do not separate.
    #[default]
    Adaptive,
}

impl WordGap {
    /// The accepted spellings, for error messages.
    pub const ACCEPTED: &'static str = "legacy, adaptive, or a factor in (0, 4]";

    /// `legacy` / `adaptive` / a positive factor up to 4 (case-insensitive);
    /// `Err` with the reason for anything else.
    pub fn parse(s: &str) -> Result<Self, String> {
        let t = s.trim().to_ascii_lowercase();
        match t.as_str() {
            "legacy" => Ok(WordGap::Legacy),
            "adaptive" | "auto" | "default" => Ok(WordGap::Adaptive),
            _ => match t.parse::<f64>() {
                Ok(f) if f.is_finite() && f > 0.0 && f <= 4.0 => Ok(WordGap::Factor(f)),
                _ => Err(format!(
                    "pdf_word_gap must be {}, got {s:?}",
                    WordGap::ACCEPTED
                )),
            },
        }
    }

    /// `DOCLING_RS_PDF_WORD_GAP`, or the default ([`WordGap::Adaptive`])
    /// when it is unset (an unreadable value warns once and keeps the
    /// default).
    pub fn from_env() -> Self {
        let Some(v) = docling_core::env::nonempty("DOCLING_RS_PDF_WORD_GAP") else {
            return WordGap::default();
        };
        WordGap::parse(&v).unwrap_or_else(|e| {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!("docling-pdf: DOCLING_RS_PDF_WORD_GAP: {e}; using adaptive")
            });
            WordGap::default()
        })
    }
}

/// The bottom-edge length at or under which a glyph gives no writing axis:
/// docling-parse's own bound in `facing_edge_overlap`. ([`RunCell::scale`]'s
/// 1e-6 is its `cell_space_width`'s, a different question — whether the
/// advance can normalize a gap.)
const NO_AXIS: f64 = 1e-9;

/// One glyph cell of a line run, with its writing axis precomputed.
struct RunCell<'a> {
    cell: &'a Cell,
    /// Unit vector along the bottom edge (the writing direction).
    ux: f64,
    uy: f64,
    /// Bottom-edge length: the advance the glyph's loose box spans.
    advance: f64,
    height: f64,
    space: bool,
}

impl<'a> RunCell<'a> {
    fn new(cell: &'a Cell) -> Self {
        let (dx, dy) = (cell.rx1 - cell.rx0, cell.ry1 - cell.ry0);
        let advance = dx.hypot(dy);
        let (ux, uy) = if advance > NO_AXIS {
            (dx / advance, dy / advance)
        } else {
            (1.0, 0.0)
        };
        let h0 = (cell.rx3 - cell.rx0).hypot(cell.ry3 - cell.ry0);
        let h1 = (cell.rx2 - cell.rx1).hypot(cell.ry2 - cell.ry1);
        RunCell {
            cell,
            ux,
            uy,
            advance,
            height: 0.5 * (h0 + h1),
            space: cell.blank,
        }
    }

    /// The normalization length of a gap next to this glyph: its advance,
    /// else half its height (docling-parse's `cell_space_width` fallback).
    fn scale(&self) -> f64 {
        if self.advance > 1e-6 {
            self.advance
        } else {
            (0.5 * self.height).max(1e-6)
        }
    }
}

/// Signed distance along `lhs`'s writing direction from where its pen
/// advance ends to where `rhs`'s starts (`forward_gap`, the
/// `has_text_placement` form docling-parse takes for every rendered glyph).
/// Our quads run in pen order — `r0 → r1` is the advance — so this is the
/// trailing edge of `lhs` to the leading edge of `rhs` whatever the script:
/// right-to-left text drawn in visual order still advances along `+u`, and
/// flipping the axis for it (the geometric fallback) read every Arabic or
/// Hebrew glyph pair as a step back of two advances, a new line each.
fn forward_gap(lhs: &RunCell, rhs: &RunCell) -> f64 {
    let (l, r) = (lhs.cell, rhs.cell);
    let (tx, ty) = (0.5 * (l.rx1 + l.rx2), 0.5 * (l.ry1 + l.ry2));
    let (hx, hy) = (0.5 * (r.rx0 + r.rx3), 0.5 * (r.ry0 + r.ry3));
    (hx - tx) * lhs.ux + (hy - ty) * lhs.uy
}

/// Overlap, across the writing direction, of `lhs`'s trailing edge and
/// `rhs`'s leading edge — positive for glyphs on one text line.
fn facing_edge_overlap(lhs: &RunCell, rhs: &RunCell, zero_advance_run: bool) -> f64 {
    let (l, r) = (lhs.cell, rhs.cell);
    // docling-parse takes the axis from `lhs`'s bottom edge and gives up on
    // one of no length: nothing overlaps a zero-advance glyph's trailing
    // edge, so the glyph after it starts a run. We do so only when asked
    // ([`zero_advance_run`]) and otherwise measure along the x axis.
    if zero_advance_run && lhs.advance <= NO_AXIS {
        return 0.0;
    }
    let (ux, uy) = if l.ltr {
        (lhs.ux, lhs.uy)
    } else {
        (-lhs.ux, -lhs.uy)
    };
    let (nx, ny) = (-uy, ux);
    let proj = |x: f64, y: f64| x * nx + y * ny;
    let (a0, a1) = if l.ltr {
        (proj(l.rx1, l.ry1), proj(l.rx2, l.ry2))
    } else {
        (proj(l.rx0, l.ry0), proj(l.rx3, l.ry3))
    };
    let (b0, b1) = if l.ltr {
        (proj(r.rx0, r.ry0), proj(r.rx3, r.ry3))
    } else {
        (proj(r.rx1, r.ry1), proj(r.rx2, r.ry2))
    };
    a0.max(a1).min(b0.max(b1)) - a0.min(a1).max(b0.min(b1))
}

/// A glyph of a mathematical layout by its symbols — the symbol half of
/// `has_math_positioning_semantics`; the font-name half is
/// [`Glyph::math_font`].
fn is_math_glyph(text: &str) -> bool {
    const MATH: &str = "∑∏∫√∞∈∉≠≤≥⊂⊃⊆⊇⊥∪∩⎛⎜⎝⎞⎟⎠⎡⎢⎣⎤⎥⎦";
    text.chars().any(|c| MATH.contains(c))
}

/// A sub- or superscript placed by moving the cursor next to its base in a
/// mathematical context (`is_local_positioned_attachment`).
fn is_local_attachment(lhs: &RunCell, rhs: &RunCell) -> bool {
    let scale = lhs.scale().max(rhs.scale());
    if forward_gap(lhs, rhs) > 0.10 * scale {
        return false;
    }
    let (off, (lh, rh)) = baseline_offset(lhs, rhs);
    let math = |c: &RunCell| c.cell.math_font || is_math_glyph(&c.cell.text);
    off <= 2.0 * lh.max(rh).max(1e-6) && (math(lhs) || math(rhs))
}

/// How far `rhs` sits from `lhs`'s baseline, across `lhs`'s writing axis,
/// and the two glyphs' nominal heights: the pens' origins and the font sizes
/// when the parser knows them (docling-parse's `text_origin` /
/// `nominal_text_height`), else the loose boxes' bottom corners and heights.
/// The boxes overstate a size change — a superscript's box bottom sits only
/// its own, smaller descent below a raised baseline — so `Lysak` + its ORCID
/// read as two words where docling-parse 7 keeps one.
fn baseline_offset(lhs: &RunCell, rhs: &RunCell) -> (f64, (f64, f64)) {
    let (nx, ny) = (-lhs.uy, lhs.ux);
    match (lhs.cell.pen, rhs.cell.pen) {
        (Some(a), Some(b)) => (
            ((b[0] - a[0]) * nx + (b[1] - a[1]) * ny).abs(),
            (a[2], b[2]),
        ),
        _ => (
            ((rhs.cell.rx0 - lhs.cell.rx0) * nx + (rhs.cell.ry0 - lhs.cell.ry0) * ny).abs(),
            (lhs.height, rhs.height),
        ),
    }
}

/// Whether `rhs` continues `lhs`'s text line (`continues_line`): the same
/// writing direction, facing edges that overlap across it, and a cursor
/// move between a step back and four advances forward.
fn continues_line(lhs: &RunCell, rhs: &RunCell, zero_advance_run: bool) -> bool {
    if lhs.ux * rhs.ux + lhs.uy * rhs.uy < 0.985 {
        return false;
    }
    let scale = lhs.scale().max(rhs.scale());
    let gap = forward_gap(lhs, rhs);
    if facing_edge_overlap(lhs, rhs, zero_advance_run) <= 1e-6 && !is_local_attachment(lhs, rhs) {
        return false;
    }
    -scale <= gap && gap <= 4.0 * scale
}

/// Whether two glyphs sit on one baseline (`word_baselines_compatible`): a
/// baseline shift beyond 0.35 × the smaller height starts a new word,
/// unless it is a mathematical attachment.
fn baselines_compatible(lhs: &RunCell, rhs: &RunCell) -> bool {
    let (off, (lh, rh)) = baseline_offset(lhs, rhs);
    off <= 0.35 * lh.min(rh).max(1e-6) || is_local_attachment(lhs, rhs)
}

/// The gap between two visible glyphs over their mean advance.
fn normalized_gap(lhs: &RunCell, rhs: &RunCell) -> f64 {
    forward_gap(lhs, rhs).max(0.0) / (0.5 * (lhs.scale() + rhs.scale())).max(1e-6)
}

/// What a glyph is to the letter-spacing detector.
#[derive(Clone, Copy, PartialEq)]
enum TrackClass {
    /// Letters and digits — what letter-spaced (Sperrsatz) words are set in.
    Letter,
    /// Leader dots.
    Dot,
    Other,
}

fn track_class(text: &str) -> TrackClass {
    if matches!(text, "." | "·" | "…") {
        TrackClass::Dot
    } else if !text.is_empty() && text.chars().all(char::is_alphanumeric) {
        TrackClass::Letter
    } else {
        TrackClass::Other
    }
}

/// Points two letter-spacing gaps may differ by and still be one tracking:
/// producers set a letter-spaced word with one constant cursor move (#921's
/// fixtures: within 0.17 pt), which rounding and kerning blur slightly.
fn tracking_tolerance(gap: f64) -> f64 {
    (0.08 * gap).max(0.25)
}

/// Letter spacing (Sperrsatz, tracked capitals, leader dots) in a line run
/// (#921): `true` at index `i` when the gap from the previous visible glyph
/// to `run[i]` is tracking inside one word rather than a word boundary.
///
/// docling-parse ≥ 7 judges each gap by its width over the flanking glyphs'
/// mean advance, and a letter-spaced word defeats that: its gaps are one
/// constant cursor move in points, but divided by the advances of `i`, `l`
/// or `t` beside `M` or `D` they spread over 0.25–0.75, straddling any
/// threshold, so the word is cut mid-word (`Di ens tk lasse`, `Heimarbei
/// tstari f`). Constancy in points is the signal instead: a chain of three
/// or more consecutive gaps between letters that are open (≥ 0.1 of an
/// advance), at most one advance wide (not table columns) and equal within
/// [`tracking_tolerance`] is tracking — when nothing on either side of it is
/// tighter. That last test is what tells it from justified prose, whose
/// word gaps are equal along a line too and chain up across one-letter
/// words (`Peter W J Staar`, `Abs 1 Z 3 UrlG`): there the chain is flanked
/// by abutting letters, while a letter-spaced word starts and ends at the
/// line's ends, a space glyph or a wider gap; and one character repeated
/// (`C C C C`, a figure's token row) is no word. Once a run has such a chain,
/// shorter stretches at the same tracking with the same open flanks join
/// it: the short words of the heading (`für`, `und`, `II`) and closing
/// punctuation (`:`). Four or more dots in a row, each within an advance of
/// the last, are one leader whatever their spacing.
fn tracked_gaps(run: &[RunCell]) -> Vec<bool> {
    struct Gap {
        left: usize,
        right: usize,
        pt: f64,
        n: f64,
        left_class: TrackClass,
        right_class: TrackClass,
    }
    let mut gaps: Vec<Gap> = Vec::new();
    let mut prev: Option<usize> = None;
    let mut crossed_space = false;
    for (i, c) in run.iter().enumerate() {
        if c.space {
            crossed_space = true;
            continue;
        }
        if let (Some(p), false) = (prev, crossed_space) {
            gaps.push(Gap {
                left: p,
                right: i,
                pt: forward_gap(&run[p], c),
                n: normalized_gap(&run[p], c),
                left_class: track_class(&run[p].cell.text),
                right_class: track_class(&c.cell.text),
            });
        }
        prev = Some(i);
        crossed_space = false;
    }
    // `gaps[k]` and `gaps[k + 1]` share a glyph — no space glyph between.
    let joined = |k: usize| gaps[k + 1].left == gaps[k].right;
    // The longest stretch from `k` of joined gaps that `fits`, as its end.
    let stretch = |k: usize, fits: &dyn Fn(&Gap) -> bool| {
        let mut end = k;
        while end < gaps.len() && fits(&gaps[end]) && (end == k || joined(end - 1)) {
            end += 1;
        }
        end
    };
    // No gap right before or after `k..end` tighter than `floor` points.
    let flanks_open = |k: usize, end: usize, floor: f64| {
        let before = k > 0 && joined(k - 1) && gaps[k - 1].pt < floor;
        let after = end < gaps.len() && joined(end - 1) && gaps[end].pt < floor;
        !before && !after
    };

    let mut tracked = vec![false; run.len()];
    // A gap the text parser already settled: the letters were set apart
    // with a space glyph between them, which it took out (#1139).
    for g in &gaps {
        tracked[g.right] = run[g.right].cell.spaced;
    }
    let mut leader = vec![false; run.len()];
    let mut letter_tracking: Vec<f64> = Vec::new();
    let mut k = 0;
    while k < gaps.len() {
        let dots = |g: &Gap| {
            g.left_class == TrackClass::Dot && g.right_class == TrackClass::Dot && g.n <= 1.0
        };
        let end = stretch(k, &dots);
        if end - k >= 3 {
            for g in &gaps[k..end] {
                tracked[g.right] = true;
                leader[g.left] = true;
                leader[g.right] = true;
            }
            k = end;
            continue;
        }
        let first = &gaps[k];
        let letters = |g: &Gap| {
            g.left_class == TrackClass::Letter
                && g.right_class == TrackClass::Letter
                && (0.1..=1.0).contains(&g.n)
        };
        if !letters(first) {
            k += 1;
            continue;
        }
        let (mut lo, mut hi) = (first.pt, first.pt);
        let mut end = k + 1;
        while end < gaps.len()
            && joined(end - 1)
            && letters(&gaps[end])
            && hi.max(gaps[end].pt) - lo.min(gaps[end].pt) <= tracking_tolerance(lo)
        {
            lo = lo.min(gaps[end].pt);
            hi = hi.max(gaps[end].pt);
            end += 1;
        }
        // One character repeated (`C C C C` in a figure, `x x x x`) is a row
        // of tokens, not a word.
        let one_char = gaps[k..end]
            .iter()
            .all(|g| run[g.right].cell.text == run[first.left].cell.text);
        if end - k >= 3 && !one_char && flanks_open(k, end, lo - tracking_tolerance(lo)) {
            for g in &gaps[k..end] {
                tracked[g.right] = true;
            }
            letter_tracking.push(0.5 * (lo + hi));
            k = end;
        } else {
            k += 1;
        }
    }

    for &t in &letter_tracking {
        let tol = tracking_tolerance(t);
        let same = |g: &Gap| {
            (g.left_class == TrackClass::Letter || g.right_class == TrackClass::Letter)
                && g.left_class != TrackClass::Dot
                && g.right_class != TrackClass::Dot
                && g.n <= 1.0
                && (g.pt - t).abs() <= tol
        };
        let mut k = 0;
        while k < gaps.len() {
            let end = stretch(k, &same);
            if end == k {
                k += 1;
                continue;
            }
            if flanks_open(k, end, t - tol) && !gaps[k..end].iter().any(|g| leader[g.left]) {
                for g in &gaps[k..end] {
                    tracked[g.right] = true;
                }
            }
            k = end;
        }
    }
    tracked
}

/// Where a gap enters [`infer_word_gap`]'s k-means at most. A gap this wide
/// is a word boundary under any threshold the rule can pick (it caps at
/// 0.35), so its exact width carries no information — but one wide gap
/// after a comma or before a column (0.8–5 advances) dragged the high
/// cluster's mean up until the midpoint hit the 0.35 cap, and the line's
/// real word gaps (0.31–0.33 in tight justified text) fell under it:
/// `jedochwerdenweiterlaufendeQuartierkosten`, `KhurramAzeemHashmi`.
/// **Divergence** from docling-parse 7, which glues those (#921: 68 → 7
/// glues on the EVU agreement, measured against `pdftotext`'s words).
const GAP_CLUSTER_CLIP: f64 = 0.5;

/// docling-parse ≥ 7's `infer_word_gap`: the line's normalized gaps (not
/// across an explicit space) split by an eight-step two-cluster k-means;
/// 0.25 when there are fewer than two or they do not separate, else the
/// midpoint of the two cluster means, at least 0.18. Letter-spacing gaps
/// (`tracked`, #921) stay out of the sample: they are settled already, and
/// their spread would drag the low cluster up into the word gaps. Each gap
/// enters at most [`GAP_CLUSTER_CLIP`] wide.
fn infer_word_gap(run: &[RunCell], tracked: &[bool]) -> f64 {
    let mut gaps = Vec::new();
    let mut prev: Option<&RunCell> = None;
    let mut crossed_space = false;
    for (i, c) in run.iter().enumerate() {
        if c.space {
            crossed_space = true;
            continue;
        }
        if let (Some(p), false, false) = (prev, crossed_space, tracked[i]) {
            gaps.push(normalized_gap(p, c).min(GAP_CLUSTER_CLIP));
        }
        prev = Some(c);
        crossed_space = false;
    }
    if gaps.len() < 2 {
        return 0.25;
    }
    let mut low = gaps.iter().copied().fold(f64::INFINITY, f64::min);
    let mut high = gaps.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if high < 0.18 || high - low < 0.08 {
        return 0.25;
    }
    for _ in 0..8 {
        let mid = 0.5 * (low + high);
        let (mut ls, mut ln, mut hs, mut hn) = (0.0, 0usize, 0.0, 0usize);
        for &g in &gaps {
            if g <= mid {
                ls += g;
                ln += 1;
            } else {
                hs += g;
                hn += 1;
            }
        }
        if ln == 0 || hn == 0 {
            return 0.25;
        }
        low = ls / ln as f64;
        high = hs / hn as f64;
    }
    if high < 0.18 || high - low < 0.08 {
        return 0.25;
    }
    (0.5 * (low + high)).max(0.18)
}

/// A word or line being assembled: its text and its rotation-aligned box.
struct Agg {
    text: String,
    ltr: bool,
    q: [f64; 8],
    /// A word that starts only because its first glyph sits on another
    /// baseline than the glyph before it, with no horizontal gap between
    /// them, *inside a bracket* — a raised footnote marker after `(`, the
    /// `)` after it, a citation's `]` — joins the line text without a space
    /// (#992, a deliberate divergence from docling-parse's `( 1 )`; the
    /// word cell is still its own).
    glued: bool,
    /// The first glyph's font — a contracted cell's `font_name` in
    /// docling-parse, which the duplicate pass compares.
    font: u64,
    /// The clip box all its glyphs share, else `None` (#1150).
    clip: Option<[f64; 4]>,
    /// Right-to-left pieces not yet joined into `text`, in source order,
    /// each with whether a space follows it — docling-parse's
    /// `text_prefixes`, resolved by [`Agg::finish`].
    prefixes: Vec<(String, bool)>,
}

impl Agg {
    fn of(c: &Cell, glued: bool) -> Self {
        Agg {
            text: c.text.clone(),
            ltr: c.ltr,
            q: [c.rx0, c.ry0, c.rx1, c.ry1, c.rx2, c.ry2, c.rx3, c.ry3],
            glued,
            font: c.font,
            clip: c.clip,
            prefixes: Vec::new(),
        }
    }

    /// `finish_text` (docling-parse#494): join the deferred right-to-left
    /// pieces before the text. They come in reverse visual order — the
    /// logical order of right-to-left text — but a number inside it is
    /// still written left to right, so every run of digit pieces (with a
    /// single separator between two of them) goes back to visual order:
    /// visual `۱۴۰۱ سال` reads `سال ۱۴۰۱`, not `سال ۱۰۴۱`.
    fn finish(&mut self) {
        if self.prefixes.is_empty() {
            return;
        }
        let mut parts: Vec<(String, bool)> = self.prefixes.drain(..).rev().collect();
        parts.push((std::mem::take(&mut self.text), false));
        reorder_digit_runs(&mut parts);
        let mut text =
            String::with_capacity(parts.iter().map(|(t, s)| t.len() + usize::from(*s)).sum());
        for (t, space) in parts {
            text.push_str(&t);
            if space {
                text.push(' ');
            }
        }
        self.text = text;
    }

    /// `append_cell`: the text in reading order (an RTL piece prepends), and
    /// the smallest rectangle aligned with the writing direction holding
    /// both boxes.
    fn append(&mut self, text: &str, ltr: bool, q: &[f64; 8], space: bool, clip: Option<[f64; 4]>) {
        // A word or line keeps the clip box all its glyphs share (#1150).
        if clips_differ(self.clip, clip) {
            self.clip = None;
        }
        if self.ltr && ltr {
            if space {
                self.text.push(' ');
            }
            self.text.push_str(text);
        } else {
            // Prepended — deferred to `finish`, which also keeps a
            // number's digits left to right (docling-parse#494).
            self.prefixes.push((text.to_owned(), space));
            self.ltr = false;
        }
        let (mut ux, mut uy) = (self.q[2] - self.q[0], self.q[3] - self.q[1]);
        if ux.hypot(uy) <= 1e-9 {
            (ux, uy) = (q[2] - q[0], q[3] - q[1]);
        }
        let n = ux.hypot(uy);
        if n <= 1e-9 {
            return;
        }
        let (ux, uy) = (ux / n, uy / n);
        let (nx, ny) = (-uy, ux);
        let (mut u0, mut u1, mut n0, mut n1) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        for k in 0..4 {
            for (x, y) in [(self.q[2 * k], self.q[2 * k + 1]), (q[2 * k], q[2 * k + 1])] {
                let (u, v) = (x * ux + y * uy, x * nx + y * ny);
                u0 = u0.min(u);
                u1 = u1.max(u);
                n0 = n0.min(v);
                n1 = n1.max(v);
            }
        }
        let pt = |u: f64, v: f64| (u * ux + v * nx, u * uy + v * ny);
        let (a, b, c, d) = (pt(u0, n0), pt(u1, n0), pt(u1, n1), pt(u0, n1));
        self.q = [a.0, a.1, b.0, b.1, c.0, c.1, d.0, d.1];
    }

    fn into_cell(mut self, page_h: f32) -> TextCell {
        self.finish();
        let xs = [self.q[0], self.q[2], self.q[4], self.q[6]];
        let ys = [self.q[1], self.q[3], self.q[5], self.q[7]];
        let (l, r) = (
            xs.iter().copied().fold(f64::INFINITY, f64::min),
            xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        let (b, t) = (
            ys.iter().copied().fold(f64::INFINITY, f64::min),
            ys.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        TextCell {
            text: self.text,
            l: l as f32,
            t: page_h - t as f32,
            r: r as f32,
            b: page_h - b as f32,
        }
    }
}

/// What a piece of right-to-left text is to [`reorder_digit_runs`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Other,
    Digits,
    Separator,
}

/// European, Arabic-Indic and extended Arabic-Indic (Persian, Urdu) digits:
/// a run of them is written left to right even inside right-to-left text
/// (docling-parse's `is_digit_char`).
fn is_digit_char(c: char) -> bool {
    c.is_ascii_digit()
        || ('\u{0660}'..='\u{0669}').contains(&c)
        || ('\u{06F0}'..='\u{06F9}').contains(&c)
}

/// Separators that stay inside a number between two digits — `9٬039٬000`,
/// `3.5`, `1401/05/12`, `12:30` (docling-parse's `is_number_separator_char`).
fn is_number_separator_char(c: char) -> bool {
    matches!(c, ',' | '.' | '/' | ':' | '\u{066B}' | '\u{066C}')
}

/// docling-parse#494's digit pass over a right-to-left text's pieces in
/// logical order (each with whether a space follows it): every run of two
/// or more digit pieces, unspaced, with at most single separator pieces
/// between digit ones, is reversed back to visual order; the run's
/// trailing space stays at its end.
fn reorder_digit_runs(parts: &mut [(String, bool)]) {
    let kinds: Vec<PartKind> = parts
        .iter()
        .map(|(t, _)| {
            let mut chars = t.chars();
            match (chars.next(), chars.next()) {
                (None, _) => PartKind::Other,
                (Some(c), None) if is_number_separator_char(c) => PartKind::Separator,
                _ if t.chars().all(is_digit_char) => PartKind::Digits,
                _ => PartKind::Other,
            }
        })
        .collect();
    let mut begin = 0;
    while begin < parts.len() {
        if kinds[begin] != PartKind::Digits {
            begin += 1;
            continue;
        }
        let mut end = begin + 1;
        while end < parts.len() && !parts[end - 1].1 {
            if kinds[end] == PartKind::Digits {
                end += 1;
            } else if kinds[end] == PartKind::Separator
                && end + 1 < parts.len()
                && !parts[end].1
                && kinds[end + 1] == PartKind::Digits
            {
                end += 2;
            } else {
                break;
            }
        }
        if end - begin > 1 {
            let trailing = parts[end - 1].1;
            parts[begin..end].reverse();
            for p in &mut parts[begin..end] {
                p.1 = false;
            }
            parts[end - 1].1 = trailing;
        }
        begin = end;
    }
}

/// Whether the page's producer draws its word spaces as glyphs: at least
/// half of the lines long enough to hold several words (eight glyphs or
/// more) carry a space glyph. Producers are consistent about it — a TeX or
/// Arbortext page has none, a Word or EUR-Lex page has them on every line —
/// so this tells a space-less line on a spaced page (a lone word) from the
/// cursor-move pages #921 is about.
fn page_draws_spaces(runs: &[Vec<RunCell>]) -> bool {
    let long = |r: &&Vec<RunCell>| r.iter().filter(|c| !c.space).count() >= 8;
    let lines = runs.iter().filter(long).count();
    let spaced = runs
        .iter()
        .filter(long)
        .filter(|r| r.iter().any(|c| c.space))
        .count();
    lines > 0 && 2 * spaced >= lines
}

/// Whether one of the page's space glyphs sits in a gap between two
/// consecutive glyphs of `run` (its middle inside the gap along the run's
/// writing direction, most of its height within the band of the two glyphs
/// beside it). Such a line draws its
/// word spaces, only not between its letters: LibreOffice sets an Arabic
/// line's spaces first and then its letters in visual order, so the spaces
/// fall to the run open before them and this run has none of its own.
/// `spaces` are the page's space cells by the middle of their height.
fn spaces_drawn_apart(run: &[RunCell], spaces: &[(f64, &Cell)]) -> bool {
    let mut visible = run.iter().filter(|c| !c.space);
    let Some(first) = visible.next() else {
        return false;
    };
    // The spaces inside the run's extent; most runs have none.
    let (mut l, mut r, mut b, mut t) = bounds(first.cell);
    for c in visible.clone() {
        let (cl, cr, cb, ct) = bounds(c.cell);
        (l, r, b, t) = (l.min(cl), r.max(cr), b.min(cb), t.max(ct));
    }
    let (lo, hi) = (
        spaces.partition_point(|&(y, _)| y < b),
        spaces.partition_point(|&(y, _)| y <= t),
    );
    let inside: Vec<&Cell> = spaces[lo..hi]
        .iter()
        .map(|&(_, c)| c)
        .filter(|c| (l..=r).contains(&(0.5 * (c.b_l + c.b_r))))
        .collect();
    if inside.is_empty() {
        return false;
    }
    let (ux, uy) = (first.ux, first.uy);
    let along = |x: f64, y: f64| x * ux + y * uy;
    let across = |c: &Cell| {
        let v = [
            c.rx0 * -uy + c.ry0 * ux,
            c.rx1 * -uy + c.ry1 * ux,
            c.rx2 * -uy + c.ry2 * ux,
            c.rx3 * -uy + c.ry3 * ux,
        ];
        let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        (lo, hi)
    };
    // The open gaps, as (trailing edge, leading edge, the band of the two
    // glyphs beside the gap: an Arabic mark's box can be shorter than the
    // space after it).
    let mut gaps = Vec::new();
    let mut prev = first;
    for c in visible {
        let (lhs, rhs) = (prev.cell, c.cell);
        let tail = along(0.5 * (lhs.rx1 + lhs.rx2), 0.5 * (lhs.ry1 + lhs.ry2));
        let head = along(0.5 * (rhs.rx0 + rhs.rx3), 0.5 * (rhs.ry0 + rhs.ry3));
        if head > tail {
            let ((l0, l1), (r0, r1)) = (across(lhs), across(rhs));
            gaps.push((tail, head, (l0.min(r0), l1.max(r1))));
        }
        prev = c;
    }
    inside.iter().any(|c| {
        let mid = along(0.5 * (c.rx0 + c.rx2), 0.5 * (c.ry0 + c.ry2));
        let (s0, s1) = across(c);
        gaps.iter().any(|&(tail, head, (b0, b1))| {
            tail <= mid && mid <= head && s1.min(b1) - s0.max(b0) > 0.5 * (s1 - s0)
        })
    })
}

/// The line runs of `cells` in source order (`collect_line_runs`), and
/// for each the range of `cells` it was read from. Explicit spaces belong
/// to the open run as boundary markers and take no part in the geometry
/// test; inactive and empty cells are skipped.
///
/// `split_overprints` is docling-parse 7.28's provisional reading for
/// [`remove_overprinted_runs`] (docling-parse#490, #1291): a glyph that a
/// new show paints again where the previous glyph stands starts a run of
/// its own — the copy — and a space the same show drew just before it
/// moves to the copy's range.
fn collect_runs(
    cells: &[Cell],
    zero_advance_run: bool,
    split_overprints: bool,
) -> (Vec<Vec<RunCell<'_>>>, Vec<(usize, usize)>) {
    let mut runs: Vec<Vec<RunCell>> = Vec::new();
    let mut sources: Vec<(usize, usize)> = Vec::new();
    for (i, c) in cells.iter().enumerate() {
        if !c.active || c.text.is_empty() {
            continue;
        }
        let rc = RunCell::new(c);
        if rc.space {
            match runs.last_mut() {
                Some(run) => run.push(rc),
                None => {
                    runs.push(vec![rc]);
                    sources.push((i, i));
                }
            }
            sources.last_mut().expect("a run is open").1 = i + 1;
            continue;
        }
        // A clip border that cuts a glyph separates the lines (#1150,
        // docling-parse#443's `continues_line`); with the runs cut there,
        // no two glyphs of one run straddle one, and the word and gap tests
        // below need no clip test of their own.
        let starts = match runs.last().and_then(|r| r.iter().rev().find(|c| !c.space)) {
            Some(prev) => {
                clip_boundary(prev.cell, rc.cell)
                    || !continues_line(prev, &rc, zero_advance_run)
                    || (split_overprints && restarts_at_same_glyph(prev.cell, c))
            }
            None => runs.is_empty(),
        };
        if starts {
            let mut begin = i;
            if let (true, Some(open)) = (split_overprints, sources.last_mut()) {
                while begin > open.0
                    && cells[begin - 1].show == c.show
                    && cells[begin - 1].blank
                    && !cells[begin - 1].text.is_empty()
                {
                    begin -= 1;
                }
                open.1 = begin;
            }
            runs.push(Vec::new());
            sources.push((begin, i));
        }
        runs.last_mut().expect("a run is open").push(rc);
        sources.last_mut().expect("a run is open").1 = i + 1;
    }
    (runs, sources)
}

/// `restarts_at_same_glyph`: `rhs`, from another show, repeats `lhs` — the
/// same text and font, its pen within `min(0.5, half the smaller advance)`
/// of `lhs`'s.
fn restarts_at_same_glyph(lhs: &Cell, rhs: &Cell) -> bool {
    let (Some(a), Some(b)) = (lhs.pen, rhs.pen) else {
        return false;
    };
    if lhs.show == rhs.show || lhs.text != rhs.text || lhs.font != rhs.font {
        return false;
    }
    let advance = lhs.length().min(rhs.length());
    (a[0] - b[0]).hypot(a[1] - b[1]) < DUP_EPS.min(0.5 * advance)
}

/// The page's space cells by the middle of their height when the page
/// draws its word spaces as glyphs ([`page_draws_spaces`]), else `None`.
fn page_spaces<'a>(runs: &[Vec<RunCell<'a>>]) -> Option<Vec<(f64, &'a Cell)>> {
    if !page_draws_spaces(runs) {
        return None;
    }
    let mut spaces: Vec<(f64, &Cell)> = runs
        .iter()
        .flatten()
        .filter(|c| c.space)
        .map(|c| (0.5 * (c.cell.b_b + c.cell.b_t), c.cell))
        .collect();
    spaces.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some(spaces)
}

/// One line run's words and its line (the words joined by single spaces);
/// `None` for a run of spaces alone. `spaces` is [`page_spaces`].
fn assemble_run(
    run: &[RunCell],
    gap: WordGap,
    spaces: &Option<Vec<(f64, &Cell)>>,
) -> Option<(Vec<Agg>, Agg)> {
    let page_spaced = spaces.is_some();
    let spaces = spaces.as_deref().unwrap_or(&[]);
    // A line on a page whose producer draws its word spaces as glyphs is
    // judged like a line that draws them (below), even when it has none
    // of its own: a lone word in a table cell or a heading carries no
    // space glyph, and its only open gap is kerning — EUR-Lex's
    // `Offenlegungspf|lichten` at 0.22–0.25, cut by the line-local
    // threshold of 0.18 (docling-parse 7 cuts it too; #921). Not a line
    // whose spaces were drawn apart from its letters: it is no lone word,
    // and like docling-parse we infer its gap — under the cap its word
    // gaps of a third of an advance stayed glued (`علىشراء`).
    let has_spaces =
        run.iter().any(|c| c.space) || (page_spaced && !spaces_drawn_apart(run, spaces));
    let tracked = tracked_gaps(run);
    // A line that draws its word spaces as glyphs marks its boundaries
    // itself; docling-parse 7 splits an unmarked gap there only above
    // 0.35 (`min(0.35, 1.0)`). A fixed factor keeps that floor: its job
    // is the space-less lines (#921), and below it a spaced line's
    // loosely kerned pairs fall apart — EUR-Lex's `f|l` at 0.24 read
    // `Verpf lichtungen` under 0.2.
    let threshold = match gap {
        WordGap::Factor(f) if has_spaces => f.max(0.35),
        WordGap::Factor(f) => f,
        _ => (if has_spaces {
            1.0
        } else {
            infer_word_gap(run, &tracked)
        })
        .min(0.35),
    };
    let mut words: Vec<Agg> = Vec::new();
    let mut prev: Option<&RunCell> = None;
    let mut boundary = false;
    for (i, c) in run.iter().enumerate() {
        if c.space {
            boundary = true;
            continue;
        }
        let mut starts = words.is_empty() || boundary;
        let mut glued = false;
        // A TOC leader may omit the boundary before its first dot while
        // spacing every later one: keep that dot with the leader.
        if !starts
            && c.cell.text == "."
            && i + 4 < run.len()
            && run[i + 1].space
            && run[i + 2].cell.text == "."
            && run[i + 3].space
            && run[i + 4].cell.text == "."
            && prev.is_some_and(|p| p.cell.text != ".")
        {
            starts = true;
        }
        if let (false, Some(p)) = (starts, prev) {
            let shifted = !baselines_compatible(p, c);
            let gapped = !tracked[i] && normalized_gap(p, c) > threshold;
            starts = shifted || gapped;
            // A baseline shift with the glyphs touching, inside a
            // bracket: docling-parse starts a word
            // (`word_baselines_compatible`) and its line text then reads
            // `Richtlinie 2003/71/EG ( 1 )` for a raised footnote marker
            // where the page shows `(1)` and pdftotext / pdfium read it
            // so (#992). The word stays its own cell; the line text
            // joins it as the page does. Only after an opening bracket
            // or before a closing one: elsewhere docling's space is the
            // more useful reading — `SynthTabNet 1 .`, `1 https://…`,
            // `상해 1) 나`, the `1 /4` fraction — and joining them cost
            // five groundtruth files when this rule had no bracket test.
            let opens = |s: &str| matches!(s.chars().last(), Some('(' | '[' | '{'));
            let closes = |s: &str| matches!(s.chars().next(), Some(')' | ']' | '}'));
            glued = shifted
                && !gapped
                && (words.last().is_some_and(|w| opens(&w.text)) || closes(&c.cell.text));
        }
        if starts {
            // Resolve the closed word's right-to-left pieces, as
            // docling-parse's `finish_text` does at each word start.
            if let Some(w) = words.last_mut() {
                w.finish();
            }
            words.push(Agg::of(c.cell, glued));
        } else {
            let q = [
                c.cell.rx0, c.cell.ry0, c.cell.rx1, c.cell.ry1, c.cell.rx2, c.cell.ry2, c.cell.rx3,
                c.cell.ry3,
            ];
            words.last_mut().expect("a word is open").append(
                &c.cell.text,
                c.cell.ltr,
                &q,
                false,
                c.cell.clip,
            );
        }
        prev = Some(c);
        boundary = false;
    }
    if let Some(w) = words.last_mut() {
        w.finish();
    }
    let first = words.first()?;
    let mut line = Agg {
        text: first.text.clone(),
        ltr: first.ltr,
        q: first.q,
        glued: false,
        font: first.font,
        clip: first.clip,
        prefixes: Vec::new(),
    };
    for w in &words[1..] {
        line.append(&w.text, w.ltr, &w.q, !w.glued, w.clip);
    }
    line.finish();
    Some((words, line))
}

/// docling-parse ≥ 7's contraction (`cells.h::contract`) over our char
/// cells, with the word threshold `gap` picks: the line runs, their words,
/// and the lines as the words joined by single spaces.
fn contract_runs(
    cells: &[Cell],
    gap: WordGap,
    page_h: f32,
    zero_advance_run: bool,
) -> (Vec<TextCell>, Vec<TextCell>) {
    let (runs, _) = collect_runs(cells, zero_advance_run, false);
    let spaces = page_spaces(&runs);
    let (mut words_out, mut lines_out) = (Vec::new(), Vec::new());
    for run in &runs {
        if let Some((words, line)) = assemble_run(run, gap, &spaces) {
            words_out.extend(words);
            lines_out.push(line);
        }
    }
    let cells = |aggs: Vec<Agg>| {
        let keys: Vec<_> = aggs
            .iter()
            .map(|a| (a.text.as_str(), a.font, a.ltr, a.q, a.clip))
            .collect();
        let keep = overlapping_copies(&keys);
        aggs.into_iter()
            .zip(keep)
            .filter_map(|(a, k)| k.then(|| a.into_cell(page_h)))
            .collect::<Vec<_>>()
    };
    (cells(lines_out), cells(words_out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(ch: char, l: f32, r: f32) -> Glyph {
        Glyph {
            ch,
            l,
            b: 100.0,
            r,
            t: 110.0,
            ll: l,
            lb: 98.0,
            lr: r,
            lt: 110.0,
            font: 0,
            quad: None,
            pen: None,
            math_font: false,
            invisible: false,
            spaced: false,
            clip: None,
            exact: 0,
            cont: false,
            show: 0,
            render: -1,
        }
    }

    /// #1291 P2 (docling-parse#499): characters at one box recompose into a
    /// ligature only when they come from one code ([`Glyph::cont`]); the
    /// same character from a new show at that box is a re-stamp, read once.
    #[test]
    fn only_one_codes_characters_recompose() {
        let texts = |gs: &[Glyph]| -> Vec<String> {
            build_cells(gs, true).into_iter().map(|c| c.text).collect()
        };
        let ff = [
            glyph('f', 10.0, 16.0),
            Glyph {
                cont: true,
                ..glyph('f', 10.0, 16.0)
            },
        ];
        assert_eq!(texts(&ff), ["ff"]);
        let repaint = [glyph('2', 10.0, 16.0), glyph('2', 10.0, 16.0)];
        assert_eq!(texts(&repaint), ["2"]);
        // Another face at the box is not a re-stamp of this one.
        let other_font = [
            glyph('2', 10.0, 16.0),
            Glyph {
                font: 7,
                ..glyph('2', 10.0, 16.0)
            },
        ];
        assert_eq!(texts(&other_font), ["22"]);
    }

    /// The overprint passes compare quads at full precision (#1151, #1291):
    /// two glyphs whose `f32` boxes are equal but whose `f64` quads differ
    /// (`newspaper-00`'s column drawn again 1e-5 pt off, other lines
    /// between the copies) are two glyphs, as in docling-parse; a
    /// bit-identical redraw is one.
    #[test]
    fn exact_overprints_compare_at_full_precision() {
        let at = |ch: char, y: f32, exact: u64| Glyph {
            b: y + 2.0,
            lb: y,
            t: y + 12.0,
            lt: y + 12.0,
            exact,
            ..glyph(ch, 100.0, 106.0)
        };
        let n = |e: u64| {
            let mut cells = build_cells(
                &[at('e', 100.0, 1), at('x', 80.0, 9), at('e', 100.0, e)],
                true,
            );
            remove_overprinted_runs(&mut cells, false);
            cells.iter().filter(|c| c.text == "e").count()
        };
        assert_eq!(n(2), 2);
        assert_eq!(n(1), 1);
    }

    /// Tight-set Latin (a table cell in a born-digital manual): the gap between
    /// `MODE` and `to` (1.84 pt) is under the 0.33 × average-width word gate (2.0 pt), so
    /// only the space glyph between them keeps the words apart. docling-parse
    /// erases spaces after the word contraction, not before.
    #[test]
    fn space_glyph_separates_tight_words() {
        let glyphs = [
            glyph('M', 137.66, 143.74),
            glyph('O', 143.74, 149.82),
            glyph('D', 149.82, 155.90),
            glyph('E', 155.90, 161.98),
            glyph(' ', 161.84, 164.09),
            glyph('t', 163.82, 166.60),
            glyph('o', 166.60, 171.60),
        ];
        let (lines, words) = line_and_word_cells(&glyphs, 792.0, true);
        let words: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(words, ["MODE", "to"]);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "MODE to");
    }

    /// #609: a chart's y-axis ticks set one under another at the same x (each
    /// tick placed by its own `cm`, same `Tm`) are six line cells with their
    /// own boxes, as in docling-parse — not one `345678` cell with the first
    /// tick's box. A ligature decomposed at one box still recomposes.
    #[test]
    fn stacked_glyphs_at_one_x_stay_separate_cells() {
        let at = |ch: char, b: f32| Glyph {
            lb: b,
            lt: b + 10.0,
            b,
            t: b + 10.0,
            ..glyph(ch, 98.0, 103.0)
        };
        let ticks: Vec<Glyph> = "345678"
            .chars()
            .enumerate()
            .map(|(k, ch)| at(ch, 316.0 + 25.92 * k as f32))
            .collect();
        let lines = line_cells(&ticks, 792.0, true);
        let texts: Vec<&str> = lines.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["3", "4", "5", "6", "7", "8"]);
        assert!(lines.windows(2).all(|w| w[0].t > w[1].t));

        let lig = [glyph('f', 10.0, 16.0), glyph('i', 10.0, 16.0)];
        let lines = line_cells(&lig, 792.0, true);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "fi");
    }

    /// The returned vectors own no more than their cells. Collecting straight
    /// from the per-glyph `Cell` buffer reused its allocation (std's in-place
    /// collect), so a page kept ~4 slots per *glyph* — on a dense table page,
    /// 30× the cells' size, for every page the text-layer path held.
    #[test]
    fn cells_do_not_keep_the_glyph_buffer() {
        // Ten rows of `777 777 …`: abutting glyphs, words split by space glyphs.
        let glyphs: Vec<Glyph> = (0..400)
            .map(|i| {
                let x = (i % 40) as f32 * 6.0;
                let ch = if i % 4 == 3 { ' ' } else { '7' };
                let mut g = glyph(ch, x, x + 6.0);
                let row = (i / 40) as f32 * 14.0;
                (g.b, g.t, g.lb, g.lt) = (100.0 + row, 110.0 + row, 98.0 + row, 110.0 + row);
                g
            })
            .collect();
        let (lines, words) = line_and_word_cells(&glyphs, 792.0, true);
        assert_eq!((lines.len(), words.len()), (10, 100));
        assert_eq!(lines.capacity(), lines.len());
        assert_eq!(words.capacity(), words.len());
    }

    /// #921, page 8 of the reporter's collective agreement: `und dem` sits in
    /// a second font resource between runs of the body font, word gaps are
    /// cursor moves (no space glyph). Glyph boxes as the parser reads them.
    fn und_dem_line() -> Vec<Glyph> {
        let at = |ch: char, l: f32, r: f32, font: u64| Glyph {
            ch,
            l,
            b: 682.056,
            r,
            t: 691.05,
            ll: l,
            lb: 682.056,
            lr: r,
            lt: 691.05,
            font,
            quad: None,
            pen: None,
            math_font: false,
            invisible: false,
            spaced: false,
            clip: None,
            exact: 0,
            cont: false,
            show: 0,
            render: -1,
        };
        let mut g = Vec::new();
        let mut run = |text: &str, edges: &[f32], font: u64| {
            for (i, ch) in text.chars().enumerate() {
                g.push(at(ch, edges[i], edges[i + 1], font));
            }
        };
        run(
            "schaft",
            &[
                328.976, 333.216, 338.572, 344.325, 350.486, 353.920, 357.248,
            ],
            1,
        );
        run("und", &[359.261, 365.121, 370.875, 377.035], 2);
        run("dem", &[378.990, 385.151, 390.701, 399.287], 2);
        run("Öst", &[401.214, 409.092, 413.332, 416.660], 1);
        g
    }

    #[test]
    fn legacy_rule_keeps_the_borderline_und_dem_glued() {
        // The baselines' rule: the cell restarts at the font change, so the
        // threshold is 0.33 × the mean advance of `und` alone (1.9553 pt)
        // and the 1.9550 pt gap stays inside the word.
        let (lines, words) = line_and_word_cells(&und_dem_line(), 792.0, true);
        assert!(lines.iter().any(|c| c.text == "unddem"), "{lines:?}");
        assert!(words.iter().any(|c| c.text == "unddem"), "{words:?}");
    }

    #[test]
    fn line_local_word_gaps_split_und_dem() {
        for gap in [WordGap::Adaptive, WordGap::Factor(0.2)] {
            let (lines, words) = line_and_word_cells_with(&und_dem_line(), 792.0, true, gap);
            let texts: Vec<&str> = lines.iter().map(|c| c.text.as_str()).collect();
            assert_eq!(texts, ["schaft und dem Öst"], "{gap:?}");
            let texts: Vec<&str> = words.iter().map(|c| c.text.as_str()).collect();
            assert_eq!(texts, ["schaft", "und", "dem", "Öst"], "{gap:?}");
            // The word boxes are the glyphs' own extent.
            assert!((words[1].l - 359.261).abs() < 1e-3 && (words[1].r - 377.035).abs() < 1e-3);
        }
        // A factor above the normalized gaps (0.234 … 0.438) keeps them all.
        let (lines, _) =
            line_and_word_cells_with(&und_dem_line(), 792.0, true, WordGap::Factor(0.5));
        assert_eq!(lines[0].text, "schaftunddemÖst");
    }

    #[test]
    fn a_superscript_attaches_by_pen_origin_and_math_face() {
        // `Lysak` at 10 pt, then `[0000` at 7 pt raised `rise` pt with no gap.
        // The baseline test reads the pens' origins and font sizes, as
        // docling-parse 7 does (`pen: None` falls back to the loose boxes).
        let at = |ch: char, l: f32, y: f32, size: f32, math: bool, pen: bool| Glyph {
            lb: y - 0.2 * size,
            lt: y + 0.8 * size,
            b: y - 0.2 * size,
            t: y + 0.8 * size,
            pen: pen.then_some([l, y, size]),
            math_font: math,
            ..glyph(ch, l, l + 0.5 * size)
        };
        let line = |rise: f32, math: bool, pen: bool| {
            let mut g: Vec<Glyph> = "Lysak"
                .chars()
                .enumerate()
                .map(|(k, ch)| at(ch, 100.0 + 5.0 * k as f32, 600.0, 10.0, math, pen))
                .collect();
            g.extend(
                "[0000"
                    .chars()
                    .enumerate()
                    .map(|(k, ch)| at(ch, 125.0 + 3.5 * k as f32, 600.0 + rise, 7.0, math, pen)),
            );
            let (lines, words) = line_and_word_cells_with(&g, 792.0, true, WordGap::Adaptive);
            (
                lines[0].text.clone(),
                words.iter().map(|w| w.text.clone()).collect::<Vec<_>>(),
            )
        };
        let one = |s: &str| (s.to_string(), vec![s.to_string()]);
        let two = |s: &str| {
            (
                s.to_string(),
                vec!["Lysak".to_string(), "[0000".to_string()],
            )
        };
        // 2305.03393v1's ORCID: 3.6 pt up is more than 0.35 × 7 pt, a new word
        // unless it is a local attachment, which a TeX face (`cmr`) makes it.
        // Not a math face: two words, spaced — the raised run *opens* a
        // bracket, which is not the #992 join (that is for a run after an
        // opening bracket or before a closing one).
        assert_eq!(line(3.6, true, true), one("Lysak[0000"));
        assert_eq!(line(3.6, false, true), two("Lysak [0000"));
        // 2 pt up: on the pens 2.0 ≤ 0.35 × 7, one word; the boxes' bottoms
        // differ by the descents too (2.6 pt), which read it as two.
        assert_eq!(line(2.0, false, true), one("Lysak[0000"));
        assert_eq!(line(2.0, false, false), two("Lysak [0000"));
    }

    /// #992: a raised footnote marker between parentheses — `(`, a 6.8 pt
    /// `1` 3.5 pt up, `)` — is three word cells (the baseline rule) but the
    /// line reads `(1)` as the page does; with a real gap before the marker
    /// (`EG (1)`) the space is the gap's, as before. The same raised `1`
    /// right after a letter keeps docling's space (`EG 1`): only a bracket
    /// joins.
    #[test]
    fn a_touching_superscript_joins_the_line_text_inside_brackets_only() {
        let at = |ch: char, l: f32, w: f32, y: f32, size: f32| Glyph {
            lb: y - 0.2 * size,
            lt: y + 0.8 * size,
            b: y - 0.2 * size,
            t: y + 0.8 * size,
            pen: Some([l, y, size]),
            ..glyph(ch, l, l + w)
        };
        let g = [
            at('E', 100.0, 6.0, 600.0, 10.5),
            at('G', 106.0, 6.9, 600.0, 10.5),
            at('(', 115.3, 3.2, 600.0, 10.5),
            at('1', 118.5, 3.1, 603.5, 6.8),
            at(')', 121.6, 3.2, 600.0, 10.5),
            at('e', 127.2, 5.0, 600.0, 10.5),
        ];
        let (lines, words) = line_and_word_cells_with(&g, 792.0, true, WordGap::Adaptive);
        assert_eq!(lines[0].text, "EG (1) e");
        let words: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(words, ["EG", "(", "1", ")", "e"]);
        // `EG` then the raised `1` touching the `G`: docling's `EG 1`.
        let g = [
            at('E', 100.0, 6.0, 600.0, 10.5),
            at('G', 106.0, 6.9, 600.0, 10.5),
            at('1', 112.9, 3.1, 603.5, 6.8),
        ];
        let (lines, _) = line_and_word_cells_with(&g, 792.0, true, WordGap::Adaptive);
        assert_eq!(lines[0].text, "EG 1");
    }

    #[test]
    fn a_factor_keeps_docling_parse_s_floor_on_lines_with_space_glyphs() {
        // `Verpf` + `lichtungen` 0.6 pt apart (0.24 of the flanking advances)
        // on a line whose word spaces are glyphs: below the 0.35 floor
        // docling-parse 7 keeps for such lines, so it is not a boundary even
        // under a factor of 0.2. The same gap on a space-less line splits.
        let mut g = Vec::new();
        let mut x = 100.0f32;
        let put = |g: &mut Vec<Glyph>, s: &str, x: &mut f32| {
            for ch in s.chars() {
                g.push(glyph(ch, *x, *x + 2.5));
                *x += 2.5;
            }
        };
        put(&mut g, "Die", &mut x);
        g.push(glyph(' ', x, x + 2.5));
        x += 2.5;
        put(&mut g, "Verpf", &mut x);
        x += 0.6;
        put(&mut g, "lichtungen", &mut x);
        let (lines, _) = line_and_word_cells_with(&g, 792.0, true, WordGap::Factor(0.2));
        assert_eq!(lines[0].text, "Die Verpflichtungen");
        let spaceless: Vec<Glyph> = g.into_iter().filter(|c| c.ch != ' ').collect();
        let (lines, _) = line_and_word_cells_with(&spaceless, 792.0, true, WordGap::Factor(0.2));
        assert_eq!(lines[0].text, "Die Verpf lichtungen");
    }

    #[test]
    fn right_to_left_glyphs_in_visual_order_stay_one_line() {
        // Arabic drawn in visual order (the pen moves left to right, as most
        // producers store it): the gap runs along the pen, not against the
        // script — reversed, every glyph pair read as a step back of two
        // advances and each glyph became a line of its own.
        let mut g = Vec::new();
        let mut x = 100.0f32;
        for (k, word) in [
            "\u{0631}\u{0627}\u{0632}\u{0627}\u{0628}",
            "\u{0631}\u{062f}",
        ]
        .iter()
        .enumerate()
        {
            if k > 0 {
                x += 3.0;
            }
            for ch in word.chars() {
                g.push(glyph(ch, x, x + 5.0));
                x += 5.0;
            }
        }
        for gap in [WordGap::Adaptive, WordGap::Factor(0.2)] {
            let (lines, words) = line_and_word_cells_with(&g, 792.0, true, gap);
            assert_eq!(
                lines.len(),
                1,
                "{gap:?}: {:?}",
                lines.iter().map(|c| &c.text).collect::<Vec<_>>()
            );
            assert_eq!(words.len(), 2, "{gap:?}");
        }
    }

    /// docling-parse#494's `test_unit_rtl_digits`: glyphs painted in
    /// visual order, leftmost first; a number inside right-to-left text
    /// keeps its left-to-right digit order in the words and the line.
    #[test]
    fn digits_in_rtl_text_keep_left_to_right_order() {
        // Upstream's code → Unicode table: `0`–`9` Persian digits, `a`–`d`
        // Arabic-Indic ones, `k` the Arabic thousands separator, `,` the
        // Arabic comma, `s A l` = seen, alef, lam.
        let map = |c: char| match c {
            '0'..='9' => char::from_u32(0x06F0 + (c as u32 - '0' as u32)).unwrap(),
            'a' => '\u{0660}',
            'b' => '\u{0661}',
            'c' => '\u{0662}',
            'd' => '\u{0668}',
            'k' => '\u{066C}',
            ',' => '\u{060C}',
            's' => '\u{0633}',
            'A' => '\u{0627}',
            'l' => '\u{0644}',
            other => other,
        };
        let text = |codes: &str| codes.chars().map(map).collect::<String>();
        for (visual, words, line) in [
            ("1401 lAs", &["1401", "sAl"][..], "sAl 1401"),
            ("9k039k000", &["9k039k000"][..], "9k039k000"),
            (",1165", &["1165,"][..], "1165,"),
            ("cabd", &["cabd"][..], "cabd"),
            ("]7[]6[", &["[6][7]"][..], "[6][7]"),
        ] {
            let mut x = 40.0f32;
            let glyphs: Vec<Glyph> = visual
                .chars()
                .map(|c| {
                    let w = match c {
                        ' ' => 3.36,
                        'k' | ',' => 3.0,
                        '[' | ']' | 'A' => 3.6,
                        's' => 7.2,
                        'l' => 4.8,
                        _ => 6.0,
                    };
                    let g = glyph(map(c), x, x + w);
                    x += w;
                    g
                })
                .collect();
            let (lines, got) = line_and_word_cells_with(&glyphs, 792.0, true, WordGap::Adaptive);
            let want: Vec<String> = words.iter().map(|w| text(w)).collect();
            assert_eq!(
                got.iter().map(|c| c.text.clone()).collect::<Vec<_>>(),
                want,
                "{visual}"
            );
            assert_eq!(
                lines.iter().map(|c| c.text.clone()).collect::<Vec<_>>(),
                vec![text(line)],
                "{visual}"
            );
        }
    }

    #[test]
    fn digit_runs_reorder_only_between_digits() {
        let run = |parts: &[(&str, bool)]| {
            let mut v: Vec<(String, bool)> =
                parts.iter().map(|(t, s)| (t.to_string(), *s)).collect();
            reorder_digit_runs(&mut v);
            v.iter()
                .map(|(t, s)| format!("{t}{}", if *s { " " } else { "" }))
                .collect::<String>()
        };
        // A spaced pair is two numbers, not one.
        assert_eq!(run(&[("1", true), ("2", false)]), "1 2");
        // A trailing separator is no part of the number.
        assert_eq!(run(&[("2", false), ("1", false), (".", false)]), "12.");
        // Two separators in a row end the run.
        assert_eq!(
            run(&[("2", false), (".", false), (".", false), ("1", false)]),
            "2..1"
        );
        // The run's trailing space stays at its end.
        assert_eq!(
            run(&[("x", true), ("2", false), ("1", true), ("y", false)]),
            "x 12 y"
        );
    }

    /// The line cells of `glyphs` under the adaptive rule, with
    /// `DOCLING_RS_PDF_ZERO_ADVANCE_RUN` as given.
    fn line_texts(glyphs: &[Glyph], zero_advance_run: bool) -> Vec<String> {
        line_and_word_cells_cut(glyphs, 792.0, true, WordGap::Adaptive, zero_advance_run)
            .0
            .into_iter()
            .map(|c| c.text)
            .collect()
    }

    /// Glyphs set one after the other from x = 100, each with its advance.
    fn set(chars: &[(char, f32)]) -> Vec<Glyph> {
        let mut x = 100.0f32;
        chars
            .iter()
            .map(|&(ch, w)| {
                let g = glyph(ch, x, x + w);
                x += w;
                g
            })
            .collect()
    }

    #[test]
    fn a_zero_advance_glyph_cuts_the_line_only_when_asked() {
        // An Arabic mark drawn before its base, as LibreOffice writes a
        // cluster: the mark has no advance, so docling-parse finds no
        // trailing edge for the base to face and starts a run there — a
        // word in two cells, which its line sort then sets apart. We keep
        // the line, and cut it as docling-parse does under the knob.
        let line = |mark_advance: f32| {
            set(&[
                ('\u{0627}', 3.0),
                ('\u{064b}', mark_advance),
                ('\u{0645}', 6.0),
                ('\u{0626}', 3.0),
                ('\u{0627}', 3.0),
                ('\u{062f}', 5.0),
            ])
        };
        let whole = "\u{062f}\u{0627}\u{0626}\u{0645}\u{064b}\u{0627}";
        assert_eq!(line_texts(&line(0.0), false), [whole]);
        assert_eq!(
            line_texts(&line(0.0), true),
            ["\u{064b}\u{0627}", "\u{062f}\u{0627}\u{0626}\u{0645}"]
        );
        // With any advance at all the mark is no cut for either.
        assert_eq!(line_texts(&line(0.5), true), [whole]);
    }

    #[test]
    fn zero_advance_glyphs_of_other_scripts_stay_in_their_line() {
        // A decomposed Latin accent (`e` + U+0301, the mark with no advance):
        // one line by default; under the knob the line breaks after the
        // accent, as in docling-parse.
        let accent = set(&[
            ('c', 5.0),
            ('a', 5.0),
            ('f', 3.0),
            ('e', 5.0),
            ('\u{0301}', 0.0),
            ('s', 4.0),
        ]);
        assert_eq!(line_texts(&accent, false), ["cafe\u{0301}s"]);
        assert_eq!(line_texts(&accent, true), ["cafe\u{0301}", "s"]);
        // A font whose `/Widths` are all zero, every glyph on the one spot:
        // `build_cells` already joins them into one cell (glyphs sharing a
        // box are a decomposed ligature), so the line runs never see a
        // zero-advance pair and the knob changes nothing.
        let one_spot = set(&[('a', 0.0), ('b', 0.0), ('c', 0.0)]);
        assert_eq!(line_texts(&one_spot, false), ["abc"]);
        assert_eq!(line_texts(&one_spot, true), ["abc"]);
        // The same widths with the glyphs set apart by `TJ` kerning: each
        // a cell of no advance, so here the line runs do see the pairs. By
        // default the x-axis fallback keeps one line (three words: with no
        // advance, a 3 pt gap is measured against half the glyph height);
        // under the knob every glyph starts a run, as docling-parse has it —
        // which is why the knob stays off.
        let set_apart = vec![
            glyph('a', 100.0, 100.0),
            glyph('b', 103.0, 103.0),
            glyph('c', 106.0, 106.0),
        ];
        assert_eq!(line_texts(&set_apart, false), ["a b c"]);
        assert_eq!(line_texts(&set_apart, true), ["a", "b", "c"]);
    }

    #[test]
    fn letter_spacing_stays_one_word_under_the_adaptive_rule() {
        // Sperrsatz: every letter 1.5 pt apart, the words 6 pt apart. The
        // line's gaps form two clusters, so the letters stay together.
        let mut g = Vec::new();
        let mut x = 100.0f32;
        for (k, word) in ["Allgemeine", "Bestimmungen"].iter().enumerate() {
            if k > 0 {
                x += 6.0;
            }
            for ch in word.chars() {
                g.push(glyph(ch, x, x + 5.0));
                x += 5.0 + 1.5;
            }
            x -= 1.5;
        }
        let (lines, _) = line_and_word_cells_with(&g, 792.0, true, WordGap::Adaptive);
        assert_eq!(lines[0].text, "Allgemeine Bestimmungen");
    }

    /// Glyphs 2.5 pt wide on a line at `y`, each `(text, gap before)` piece
    /// set after the previous one; `' '` pieces are space glyphs.
    fn set_line(pieces: &[(&str, f32)], y: f32) -> Vec<Glyph> {
        let mut g = Vec::new();
        let mut x = 100.0f32;
        for (text, gap) in pieces {
            x += gap;
            for ch in text.chars() {
                g.push(Glyph {
                    b: y,
                    t: y + 10.0,
                    lb: y - 2.0,
                    lt: y + 10.0,
                    ..glyph(ch, x, x + 2.5)
                });
                x += 2.5;
            }
        }
        g
    }

    #[test]
    fn one_wide_gap_does_not_raise_the_line_s_word_gap() {
        // #921, EVU p. 3: word gaps of 0.32 advances in tight justified text
        // and one gap of 3.2 before a tab stop. Unclipped, the wide gap is
        // the high cluster alone, the midpoint caps at 0.35 and the line
        // reads `jedochwerdenweiterlaufende`.
        let g = set_line(
            &[
                ("jedoch", 0.0),
                ("werden", 0.8),
                ("weiterlaufende", 0.8),
                ("Quartierkosten", 8.0),
            ],
            600.0,
        );
        let (_, words) = line_and_word_cells_with(&g, 792.0, true, WordGap::Adaptive);
        let texts: Vec<&str> = words.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            ["jedoch", "werden", "weiterlaufende", "Quartierkosten"]
        );
    }

    #[test]
    fn a_lone_word_on_a_page_that_draws_spaces_keeps_its_kerning() {
        // #921, EUR-Lex: `Offenlegungspf` + `lichten` 0.8 pt apart (0.32
        // advances) in a one-word table cell. On a page whose lines carry
        // space glyphs the gap is kerning, not a word boundary; on a
        // space-less page (TeX, Arbortext) the same line splits.
        let lone = || set_line(&[("Offenlegungspf", 0.0), ("lichten", 0.8)], 500.0);
        let spaced = |y| {
            set_line(
                &[
                    ("Die", 0.0),
                    (" ", 0.0),
                    ("Taxonomie", 0.0),
                    (" ", 0.0),
                    ("gilt", 0.0),
                ],
                y,
            )
        };
        let mut page = lone();
        page.extend(spaced(600.0));
        page.extend(spaced(620.0));
        let texts = |g: &[Glyph]| {
            let (lines, _) = line_and_word_cells_with(g, 792.0, true, WordGap::Adaptive);
            lines.into_iter().map(|c| c.text).collect::<Vec<_>>()
        };
        assert!(texts(&page).contains(&"Offenlegungspflichten".to_string()));
        assert_eq!(texts(&lone()), ["Offenlegungspf lichten"]);
    }

    #[test]
    fn a_line_whose_spaces_are_drawn_before_its_letters_infers_its_gap() {
        // LibreOffice's Arabic: the line's space glyphs first, then its
        // letters in visual order, the words 1.7 pt apart (0.34 advances).
        // The spaces fall to the run before, so the Arabic run has none of
        // its own; judged as a lone word on a spaced page, the 0.35 cap
        // glued every word, where docling-parse infers the line's gap.
        let mut page = set_line(&[("The", 0.0), (" ", 0.0), ("manual", 0.0)], 600.0);
        page.extend(set_line(
            &[("For", 0.0), (" ", 0.0), ("safety", 0.0)],
            620.0,
        ));
        let words = ["نشكرك", "على", "شراء"];
        let (mut spaces, mut letters) = (Vec::new(), Vec::new());
        let mut x = 100.0f32;
        for (k, word) in words.iter().rev().enumerate() {
            if k > 0 {
                spaces.push(glyph(' ', x, x + 1.7));
                x += 1.7;
            }
            for ch in word.chars().rev() {
                letters.push(glyph(ch, x, x + 5.0));
                x += 5.0;
            }
        }
        page.extend(spaces);
        page.extend(letters);
        let (lines, _) = line_and_word_cells_with(&page, 792.0, true, WordGap::Adaptive);
        let texts: Vec<&str> = lines.iter().map(|c| c.text.as_str()).collect();
        assert!(texts.contains(&"نشكرك على شراء"), "{texts:?}");
    }

    #[test]
    fn a_lone_word_beside_another_line_s_space_keeps_its_kerning() {
        // #921's one-word cell on a spaced page, with a space glyph of
        // another line drawn near it but in none of its gaps: after the
        // word's end on its own height, or under its kerning gap with half
        // its height below the line. The word stays whole. The same glyph in
        // the gap, on the line, makes the line one whose spaces were drawn
        // apart, and its gap is inferred as docling-parse infers it.
        let spaced = |y| {
            set_line(
                &[
                    ("Die", 0.0),
                    (" ", 0.0),
                    ("Taxonomie", 0.0),
                    (" ", 0.0),
                    ("gilt", 0.0),
                ],
                y,
            )
        };
        // `Offenlegungspf` ends at 135, `lichten` starts at 135.8.
        let lone = || set_line(&[("Offenlegungspf", 0.0), ("lichten", 0.8)], 500.0);
        let space = |l: f32, r: f32, y: f32| Glyph {
            b: y,
            t: y + 10.0,
            lb: y - 2.0,
            lt: y + 10.0,
            ..glyph(' ', l, r)
        };
        let line_with = |stray: Glyph| {
            let mut page = spaced(600.0);
            page.extend(spaced(620.0));
            page.push(stray);
            page.extend(lone());
            let (lines, _) = line_and_word_cells_with(&page, 792.0, true, WordGap::Adaptive);
            lines
                .into_iter()
                .map(|c| c.text)
                .find(|t| t.starts_with("Offen"))
                .expect("the lone word's line")
        };
        assert_eq!(
            line_with(space(154.0, 155.7, 500.0)),
            "Offenlegungspflichten"
        );
        assert_eq!(
            line_with(space(135.0, 135.8, 494.0)),
            "Offenlegungspflichten"
        );
        assert_eq!(
            line_with(space(135.0, 135.8, 500.0)),
            "Offenlegungspf lichten"
        );
    }

    #[test]
    fn a_space_drawn_apart_is_judged_on_both_glyphs_beside_it() {
        // A raised mark's box (104–110) is half the height of the space
        // after it (98–110): on the mark's band alone the space was not on
        // the line; with the letter after the gap it is.
        let mark = Glyph {
            lb: 104.0,
            ..glyph('\u{064b}', 100.0, 103.0)
        };
        let cells = build_cells(
            &[
                mark,
                glyph('\u{0644}', 105.0, 110.0),
                glyph(' ', 103.2, 104.8),
            ],
            true,
        );
        let run: Vec<RunCell> = cells[..2].iter().map(RunCell::new).collect();
        let spaces = [(0.5 * (cells[2].b_b + cells[2].b_t), &cells[2])];
        assert!(spaces_drawn_apart(&run, &spaces));
    }

    #[test]
    fn word_gap_spellings() {
        assert_eq!(WordGap::parse("adaptive"), Ok(WordGap::Adaptive));
        assert_eq!(WordGap::parse(" Legacy "), Ok(WordGap::Legacy));
        assert_eq!(WordGap::parse("0.2"), Ok(WordGap::Factor(0.2)));
        for bad in ["0", "-1", "5", "nan", "wide"] {
            assert!(WordGap::parse(bad).is_err(), "{bad}");
        }
    }
}
